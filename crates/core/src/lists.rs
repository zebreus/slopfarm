//! The lists that providers publish for their keys: their models and, for some, their
//! prices. A list is fetched at start unless the store kept it, and again in the
//! background once it is 10 minutes old and read; a failed fetch keeps the list from
//! before and is tried again after a minute. The store keeps each list as fetched last.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use slopfarm_types::Model;
use slopfarm_upstream::{Client, Offer};

use turso::Row;

use crate::cache::{Cache, Fetch, Latest};
use crate::gateway::Provider;
use crate::journal::{Store, all, millis, time};

/// How long a list counts as current.
const CURRENT: Duration = Duration::from_secs(600);
/// How long after a failed fetch the list is fetched again.
const RETRY: Duration = Duration::from_secs(60);
/// How long a caller waits for a list that has not come yet.
const WAIT: Duration = Duration::from_secs(10);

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
        let mut stored = store.lists::<T>(table).await;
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
        list.get(|_| self.fetch(provider))
    }

    /// Like [`get`](Self::get), but waits up to 10 seconds for the list while there is none.
    pub(crate) async fn wait(&self, provider: &Provider) -> Latest<Arc<T>> {
        let Some(list) = self.lists.get(&provider.name) else {
            return Latest::default();
        };
        list.wait(|_| self.fetch(provider), WAIT).await
    }

    /// Fetches the provider's list and stores it.
    fn fetch(&self, provider: &Provider) -> impl Future<Output = Fetch<Arc<T>>> + Send + 'static {
        let fetching = (self.fetch)(provider.client.get());
        let (table, store, name) = (self.table, self.store.clone(), provider.name.clone());
        async move {
            let fetched = fetching.await.map_err(|e| e.to_string());
            keep(&store, table, &name, &fetched).await;
            Fetch {
                next: if fetched.is_ok() { CURRENT } else { RETRY },
                value: fetched.map(Arc::new),
            }
        }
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
pub(crate) fn cache<T: Send + Sync + 'static>(kept: Option<(SystemTime, T)>, current: Duration) -> Arc<Cache<Arc<T>>> {
    let list = kept.map(|(at, list)| (at, Arc::new(list)));
    let due = list.as_ref().map_or(UNIX_EPOCH, |(at, _)| *at + current);
    Cache::new(list, due)
}

/// Stores a fetched list in `table` as `name`'s, in place of the one before; warns where
/// the fetch or the store failed.
pub(crate) async fn keep<T: Serialize>(store: &Store, table: &str, name: &str, fetched: &Result<T, String>) {
    let stored = match fetched {
        Ok(list) => store.save_list(table, name, SystemTime::now(), list).await,
        Err(error) => return tracing::warn!(%error, table, list = name, "cannot fetch the list"),
    };
    if let Err(error) = stored {
        tracing::warn!(%error, table, list = name, "cannot store the list");
    }
}

/// The tables of the lists: `model_lists` and `price_lists` by provider, `directories` by
/// source.
impl Store {
    /// The lists in `table` by provider or source, as stored last, with when each was
    /// fetched; none if they cannot be read.
    pub(crate) async fn lists<T: DeserializeOwned>(&self, table: &str) -> HashMap<String, (SystemTime, T)> {
        let list = |row: &Row| {
            let list = serde_json::from_str(&row.get::<String>(2)?)
                .map_err(|e| turso::Error::Error(format!("a list stored in {table} is not valid: {e}")))?;
            Ok((row.get(0)?, (time(row.get(1)?), list)))
        };
        let sql = format!("SELECT * FROM {table}");
        let lists = async { all(&self.connect()?, &sql, (), list).await };
        lists.await.map(HashMap::from_iter).unwrap_or_else(|error| {
            tracing::warn!(%error, table, "cannot read the stored lists");
            HashMap::new()
        })
    }

    /// Stores the list of a provider or source in `table`, fetched at `fetched`, in place of
    /// the one before.
    pub(crate) async fn save_list(
        &self,
        table: &str,
        name: &str,
        fetched: SystemTime,
        list: &impl Serialize,
    ) -> Result<(), turso::Error> {
        let list = serde_json::to_string(list).map_err(|e| turso::Error::Error(e.to_string()))?;
        (self.connect()?)
            .execute(
                &format!("INSERT OR REPLACE INTO {table} VALUES (?1, ?2, ?3)"),
                (name, millis(fetched), list),
            )
            .await?;
        Ok(())
    }
}
