//! Every provider's models and their prices, as [models.dev](https://models.dev/) lists
//! them: a mirror for later use, such as to tell which providers serve a model and at what
//! list price. Nothing routes by it yet. The list is fetched packed with zstd when it is
//! read, at most every 10 minutes as the benchmarks; a failed fetch keeps the list from
//! before. The database keeps it as fetched last.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ruzstd::decoding::StreamingDecoder;
use serde::{Deserialize, Serialize};
use slopfarm_upstream::Web;

use crate::cache::{Cache, Fetch};
use crate::journal::Store;

/// Where models.dev publishes the list.
const URL: &str = "https://models.dev/api.json";
/// How long the list counts as current: the least time between two fetches of the
/// benchmarks.
const CURRENT: Duration = Duration::from_secs(10 * 60);
/// How long the dashboard waits for the first list.
const WAIT: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(60);
/// The most bytes of the list, packed and unpacked: it took 7 MB in December 2026.
const LIMIT: usize = 64 << 20;
/// The table that keeps the list, and its name there.
const TABLE: &str = "directories";
const SOURCE: &str = "models.dev";

/// The providers that models.dev lists, by its IDs of them.
type Providers = BTreeMap<String, Listed>;

/// A provider as models.dev lists it.
#[derive(Debug, Serialize, Deserialize)]
struct Listed {
    name: String,
    /// The base URL of its API, where models.dev names one.
    api: Option<String>,
    /// Its models by its names of them.
    models: BTreeMap<String, Sold>,
}

/// A provider's model as models.dev lists it.
#[derive(Debug, Serialize, Deserialize)]
struct Sold {
    name: String,
    /// The model's ID wherever it is served, such as `deepseek/deepseek-v4.1-flash`.
    canonical_model_id: Option<String>,
    cost: Option<Cost>,
    limit: Limit,
}

/// What a model costs, in USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Cost {
    input: f64,
    output: f64,
    /// Input tokens from the provider's cache.
    cache_read: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Limit {
    /// How many tokens the model takes.
    context: u64,
}

/// models.dev's list of every provider's models and prices, as fetched last.
#[derive(Debug, Clone)]
pub struct Directory(Arc<Source>);

/// models.dev's list as it stands, for the dashboard.
#[derive(Debug, Clone)]
pub struct DirectoryStatus {
    /// How many providers and models it lists, and how many of the models have a price.
    pub providers: usize,
    pub models: usize,
    pub priced: usize,
    /// When the list was fetched last.
    pub fetched: Option<SystemTime>,
    /// Why the latest fetch failed.
    pub error: Option<String>,
}

#[derive(Debug)]
struct Source {
    url: String,
    web: Web,
    store: Store,
    list: Arc<Cache<Arc<Providers>>>,
}

impl Directory {
    /// The list that the database keeps, fetched from `url`, else from models.dev, when it
    /// is due.
    pub(crate) async fn new(url: Option<&str>, store: Store) -> Self {
        let mut kept = store.lists::<Providers>(TABLE).await.unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read the kept directory");
            Default::default()
        });
        let list = kept.remove(SOURCE).map(|(at, list)| (at, Arc::new(list)));
        let due = list.as_ref().map_or(UNIX_EPOCH, |(at, _)| *at + CURRENT);
        Self(Arc::new(Source {
            url: url.unwrap_or(URL).to_owned(),
            web: Web::default(),
            store,
            list: Cache::new(list, due),
        }))
    }

    /// The list as it stands; fetches it in the background when it is due, and waits up to
    /// 10 seconds for it while none is known.
    pub async fn status(&self) -> DirectoryStatus {
        let source = &self.0;
        let latest = (source.list).wait(|_| Arc::clone(source).refresh(), WAIT).await;
        let (fetched, providers) = latest.value.unzip();
        let providers = providers.unwrap_or_default();
        let models = || providers.values().flat_map(|provider| provider.models.values());
        DirectoryStatus {
            providers: providers.len(),
            models: models().count(),
            priced: models().filter(|model| model.cost.is_some()).count(),
            fetched,
            error: latest.error,
        }
    }
}

impl Source {
    /// Fetches the list and keeps it.
    async fn refresh(self: Arc<Self>) -> Fetch<Arc<Providers>> {
        let fetched = self.fetch().await;
        match &fetched {
            Ok(providers) => {
                if let Err(error) = self.store.save_list(TABLE, SOURCE, SystemTime::now(), providers).await {
                    tracing::warn!(%error, "cannot keep the directory");
                }
            }
            Err(error) => tracing::warn!(%error, "cannot fetch the directory"),
        }
        Fetch {
            value: fetched.map(Arc::new),
            next: CURRENT,
        }
    }

    /// The list, which models.dev packs with zstd when asked.
    async fn fetch(&self) -> Result<Providers, String> {
        let response = (self
            .web
            .get(&self.url, &[("accept-encoding", "zstd")], LIMIT, TIMEOUT)
            .await)
            .map_err(|e| format!("cannot fetch from models.dev: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("models.dev answered {}", response.status()));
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use axum::http::{HeaderMap, StatusCode};
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};

    use super::*;

    /// models.dev with two providers, packed with zstd; it fails with 503 after the first
    /// fetch. Counts the fetches.
    async fn models_dev(fetches: Arc<AtomicU32>) -> String {
        let list = serde_json::json!({
            "deepseek": {"id": "deepseek", "name": "DeepSeek", "api": "https://api.deepseek.com",
                "env": ["DEEPSEEK_API_KEY"], "models": {"deepseek-v4.1-flash": {
                    "id": "deepseek-v4.1-flash", "name": "DeepSeek V4.1 Flash", "reasoning": true,
                    "canonical_model_id": "deepseek/deepseek-v4.1-flash",
                    "cost": {"input": 0.15, "output": 0.6, "cache_read": 0.003},
                    "limit": {"context": 1_048_576, "output": 393_216}}}},
            "local": {"id": "local", "name": "Local", "models": {"tiny": {
                "id": "tiny", "name": "Tiny", "limit": {"context": 8192, "output": 4096}}}},
        });
        let packed = compress_to_vec(list.to_string().as_bytes(), CompressionLevel::Fastest);
        let api = move |headers: HeaderMap| async move {
            if fetches.fetch_add(1, Ordering::Relaxed) > 0 {
                return (StatusCode::SERVICE_UNAVAILABLE, HeaderMap::new(), Vec::new());
            }
            assert_eq!(headers["accept-encoding"], "zstd");
            let mut packing = HeaderMap::new();
            packing.insert("content-encoding", "zstd".parse().unwrap());
            (StatusCode::OK, packing, packed)
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api.json", listener.local_addr().unwrap());
        let router = axum::Router::new().route("/api.json", axum::routing::get(api));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn the_list_is_mirrored() {
        let dir = crate::temp_dir();
        let store = Store::open(&dir.join("db")).await.unwrap();
        let fetches = Arc::new(AtomicU32::new(0));
        let url = models_dev(fetches.clone()).await;
        let directory = Directory::new(Some(&url), store.clone()).await;
        let status = directory.status().await;
        assert_eq!((status.providers, status.models, status.priced), (2, 2, 1));
        assert_eq!(status.error, None);
        let list = directory.0.list.latest().value.unwrap().1;
        let flash = &list["deepseek"].models["deepseek-v4.1-flash"];
        let cost = Cost {
            input: 0.15,
            output: 0.6,
            cache_read: Some(0.003),
        };
        assert_eq!((flash.cost, flash.limit.context), (Some(cost), 1_048_576));

        // After a restart, the list kept counts, and is not fetched before it is due.
        let restarted = Directory::new(Some(&url), store).await;
        assert_eq!(restarted.status().await.models, 2);
        restarted.0.list.settled().await;
        assert_eq!(fetches.load(Ordering::Relaxed), 1);

        // A failed fetch keeps the list.
        restarted.0.list.outdate();
        restarted.status().await;
        restarted.0.list.settled().await;
        let status = restarted.status().await;
        assert_eq!(status.models, 2);
        assert_eq!(
            status.error.as_deref(),
            Some("models.dev answered 503 Service Unavailable")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
