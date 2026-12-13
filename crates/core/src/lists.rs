//! The lists that providers publish for their keys: their models and, for some, their
//! prices; and the lists that a source publishes for everyone, such as models.dev's,
//! mirrored. A list is fetched at start unless the store kept it, and again in the
//! background once it is due and read: a provider's once it is 10 minutes old. A failed
//! fetch keeps the list from before and is tried again after a minute. The store keeps
//! each list as fetched last.

use std::collections::HashMap;
use std::future::Future;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use ruzstd::decoding::StreamingDecoder;
use serde::Serialize;
use serde::de::DeserializeOwned;
use slopfarm_types::Model;
use slopfarm_upstream::{Client, Offer, Web};

use turso::Row;

use crate::cache::{Cache, Fetch, Latest, RETRY, WAIT};
use crate::gateway::Provider;
use crate::journal::{Store, all, millis, time};

/// How long a provider's list counts as current.
const CURRENT: Duration = Duration::from_secs(600);
/// The table of the mirrored lists, by source.
const DIRECTORIES: &str = "directories";
const TIMEOUT: Duration = Duration::from_secs(60);
/// The most bytes of a mirrored list, packed and unpacked: models.dev's took 7 MB in
/// December 2026.
const LIMIT: usize = 64 << 20;

/// How a list is fetched with a provider's client.
pub(crate) type Fetcher<T> = fn(Arc<Client>) -> BoxFuture<'static, Result<T, slopfarm_upstream::Error>>;

/// One list of each provider, kept in a table of the store.
#[derive(Debug)]
pub(crate) struct Lists<T> {
    /// `model_lists` or `price_lists`.
    table: &'static str,
    fetch: Fetcher<T>,
    store: Store,
    lists: HashMap<Arc<str>, Arc<Cache<Arc<T>>>>,
}

impl<T: Serialize + DeserializeOwned + Send + Sync + 'static> Lists<T> {
    /// The lists of `providers`, as `table` keeps them, fetched with `fetch`.
    pub(crate) async fn new<'a>(
        table: &'static str,
        fetch: Fetcher<T>,
        providers: impl Iterator<Item = &'a Arc<Provider>>,
        store: Store,
    ) -> Self {
        let mut stored = store.lists(table, |_| true).await;
        let lists = providers
            .map(|provider| (provider.name.clone(), cache(stored.remove(&*provider.name), CURRENT)))
            .collect();
        Self {
            table,
            fetch,
            store,
            lists,
        }
    }

    /// The provider's list as fetched last. Fetches it in the background when it is due.
    pub(crate) fn get(&self, provider: &Provider) -> Latest<Arc<T>> {
        let Some(list) = self.lists.get(&provider.name) else {
            return Latest::default();
        };
        list.get(|| self.fetch(provider))
    }

    /// Like [`get`](Self::get), but waits up to 10 seconds for the list while there is none.
    pub(crate) async fn wait(&self, provider: &Provider) -> Latest<Arc<T>> {
        let Some(list) = self.lists.get(&provider.name) else {
            return Latest::default();
        };
        list.wait(|| self.fetch(provider), WAIT).await
    }

    /// Fetches the provider's list and stores it.
    fn fetch(&self, provider: &Provider) -> impl Future<Output = Fetch<Arc<T>>> + Send + 'static {
        let fetching = (self.fetch)(provider.client.get());
        let (table, store, name) = (self.table, self.store.clone(), provider.name.clone());
        async move { keep(&store, table, &name, fetching.await.map_err(|e| e.to_string()), CURRENT).await }
    }

    /// The provider's list as fetched last, without fetching.
    pub(crate) fn latest(&self, provider: &str) -> Latest<Arc<T>> {
        self.lists.get(provider).map(|list| list.latest()).unwrap_or_default()
    }

    /// Each provider's list as fetched last, by provider.
    pub(crate) fn all(&self) -> impl Iterator<Item = (&Arc<str>, Latest<Arc<T>>)> {
        self.lists.iter().map(|(provider, list)| (provider, list.latest()))
    }

    /// The cache of a provider's list.
    #[cfg(test)]
    pub(crate) fn cache(&self, provider: &str) -> &Arc<Cache<Arc<T>>> {
        &self.lists[provider]
    }
}

impl Lists<Vec<Model>> {
    /// What the provider's model list says of a model, as fetched last, with what the
    /// configuration says of it; fetches the list in the background when it is due.
    pub(crate) fn offer(&self, provider: &Provider, model: &str) -> Offer {
        let latest = self.get(provider).value;
        let listed = latest
            .as_ref()
            .and_then(|(_, list)| list.iter().find(|m| m.id == model));
        provider.offer(listed.unwrap_or(&Model::new(model, "")))
    }
}

/// The cache of a list that the store kept, if it did, due once the list is `current` old.
fn cache<T: Send + Sync + 'static>(kept: Option<(SystemTime, T)>, current: Duration) -> Arc<Cache<Arc<T>>> {
    let list = kept.map(|(at, list)| (at, Arc::new(list)));
    let due = list.as_ref().map_or(UNIX_EPOCH, |(at, _)| *at + current);
    Cache::new(list, due)
}

/// A list that a source publishes at a URL for everyone, mirrored: fetched when it is read
/// and due, and kept in `directories` under the source's name.
#[derive(Debug)]
pub(crate) struct Mirror<T> {
    /// The source's name, such as `models.dev`.
    source: &'static str,
    url: String,
    /// How long the list counts as current.
    current: Duration,
    web: Web,
    store: Store,
    list: Arc<Cache<Arc<T>>>,
}

impl<T: Serialize + DeserializeOwned + Send + Sync + 'static> Mirror<T> {
    /// The source's list as the store kept it, fetched from `url` once it is `current` old.
    pub(crate) async fn new(source: &'static str, url: &str, current: Duration, store: Store) -> Arc<Self> {
        let kept = store.lists(DIRECTORIES, |name| name == source).await.remove(source);
        Arc::new(Self {
            source,
            url: url.to_owned(),
            current,
            web: Web::default(),
            store,
            list: cache(kept, current),
        })
    }

    /// The list as it stands; fetches it in the background when it is due, and waits up to
    /// 10 seconds for it while none is known.
    pub(crate) async fn latest(self: &Arc<Self>) -> Latest<Arc<T>> {
        self.list.wait(|| Arc::clone(self).refresh(), WAIT).await
    }

    /// Fetches the list and keeps it.
    async fn refresh(self: Arc<Self>) -> Fetch<Arc<T>> {
        let fetched = self.fetch().await;
        keep(&self.store, DIRECTORIES, self.source, fetched, self.current).await
    }

    /// The list, which a source may pack with zstd when asked, as models.dev does.
    async fn fetch(&self) -> Result<T, String> {
        let source = self.source;
        let response = (self
            .web
            .get(&self.url, &[("accept-encoding", "zstd")], LIMIT, TIMEOUT)
            .await)
            .map_err(|e| format!("cannot fetch from {source}: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("{source} answered {}", response.status()));
        }
        let body = match response.headers().get("content-encoding") {
            Some(coding) if coding == "zstd" => {
                unpack(response.body()).map_err(|e| format!("cannot unpack the list: {e}"))?
            }
            _ => response.body().to_vec(),
        };
        serde_json::from_slice(&body).map_err(|e| format!("cannot read the list: {e}"))
    }
}

/// A frame of zstd, unpacked to at most `LIMIT` bytes.
fn unpack(packed: &[u8]) -> Result<Vec<u8>, String> {
    let decoder = StreamingDecoder::new(packed).map_err(|e| e.to_string())?;
    let mut unpacked = Vec::new();
    (decoder.take(LIMIT as u64).read_to_end(&mut unpacked)).map_err(|e| e.to_string())?;
    Ok(unpacked)
}

/// Stores a fetched list in `table` as `name`'s, in place of the one before, and when it
/// is due again: once it is `current` old, or after a minute if the fetch failed. Warns
/// where the fetch or the store failed.
async fn keep<T: Serialize>(
    store: &Store,
    table: &str,
    name: &str,
    fetched: Result<T, String>,
    current: Duration,
) -> Fetch<Arc<T>> {
    let list = match fetched {
        Ok(list) => list,
        Err(error) => {
            tracing::warn!(%error, table, list = name, "cannot fetch the list");
            return Fetch {
                value: Err(error),
                next: RETRY,
            };
        }
    };
    let stored = async {
        let list = serde_json::to_string(&list).map_err(|e| turso::Error::Error(e.to_string()))?;
        let sql = format!("INSERT OR REPLACE INTO {table} VALUES (?1, ?2, ?3)");
        store
            .connect()?
            .execute(&sql, (name, millis(SystemTime::now()), list))
            .await
    };
    if let Err(error) = stored.await {
        tracing::warn!(%error, table, list = name, "cannot store the list");
    }
    Fetch {
        value: Ok(Arc::new(list)),
        next: current,
    }
}

/// The tables of the lists: `model_lists` and `price_lists` by provider, `directories` by
/// source, each source's list of a kind of its own.
impl Store {
    /// The lists in `table` of the providers or sources that `wanted` names, as stored
    /// last, with when each was fetched; none if they cannot be read.
    pub(crate) async fn lists<T: DeserializeOwned>(
        &self,
        table: &str,
        wanted: impl Fn(&str) -> bool,
    ) -> HashMap<String, (SystemTime, T)> {
        let list = |row: &Row| {
            let name: String = row.get(0)?;
            if !wanted(&name) {
                return Ok(None);
            }
            let list = serde_json::from_str(&row.get::<String>(2)?)
                .map_err(|e| turso::Error::Error(format!("a list stored in {table} is not valid: {e}")))?;
            Ok(Some((name, (time(row.get(1)?), list))))
        };
        let sql = format!("SELECT * FROM {table}");
        let lists = async { all(&self.connect()?, &sql, (), list).await };
        lists
            .await
            .map(|lists| lists.into_iter().flatten().collect())
            .unwrap_or_else(|error| {
                tracing::warn!(%error, table, "cannot read the stored lists");
                HashMap::new()
            })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use axum::http::{HeaderMap, StatusCode};
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};
    use serde_json::{Value, json};

    use super::*;

    /// A source whose list it packs with zstd; it fails with 503 after the first fetch.
    /// Counts the fetches.
    async fn source(fetches: Arc<AtomicU32>) -> String {
        let packed = compress_to_vec(json!({"models": 2}).to_string().as_bytes(), CompressionLevel::Fastest);
        let api = move |headers: HeaderMap| async move {
            if fetches.fetch_add(1, Ordering::Relaxed) > 0 {
                return (StatusCode::SERVICE_UNAVAILABLE, HeaderMap::new(), Vec::new());
            }
            assert_eq!(headers["accept-encoding"], "zstd");
            let mut packing = HeaderMap::new();
            packing.insert("content-encoding", "zstd".parse().unwrap());
            (StatusCode::OK, packing, packed)
        };
        let router = axum::Router::new().route("/list.json", axum::routing::get(api));
        format!("{}/list.json", crate::serve(router).await)
    }

    #[tokio::test]
    async fn a_mirrored_list_is_kept() {
        let dir = crate::temp_dir();
        let store = Store::open(&dir.join("db")).await.unwrap();
        let fetches = Arc::new(AtomicU32::new(0));
        let url = source(fetches.clone()).await;
        let mirror = Mirror::<Value>::new("Source", &url, CURRENT, store.clone()).await;
        let latest = mirror.latest().await;
        assert_eq!(
            (latest.value.unwrap().1["models"].clone(), latest.error),
            (json!(2), None)
        );

        // After a restart, the list kept counts beside another source's, which the same
        // table keeps, and is not fetched before it is due.
        let other = Mirror::<Value>::new("Other", &url, CURRENT, store.clone()).await;
        keep(&store, DIRECTORIES, other.source, Ok(json!({"models": 9})), CURRENT).await;
        let restarted = Mirror::<Value>::new("Source", &url, CURRENT, store).await;
        assert_eq!(restarted.latest().await.value.unwrap().1["models"], 2);
        restarted.list.settled().await;
        assert_eq!(fetches.load(Ordering::Relaxed), 1);

        // A failed fetch keeps the list.
        restarted.list.outdate();
        restarted.latest().await;
        restarted.list.settled().await;
        let latest = restarted.latest().await;
        assert_eq!(latest.value.unwrap().1["models"], 2);
        assert_eq!(latest.error.as_deref(), Some("Source answered 503 Service Unavailable"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
