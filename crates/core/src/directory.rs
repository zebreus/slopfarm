//! Every provider's models and their prices, as [models.dev](https://models.dev/) lists
//! them: a mirror for later use, such as to tell which providers serve a model and at what
//! list price. Nothing routes by it yet. The list is fetched, packed with zstd, when it is
//! read, at most every 10 minutes.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::journal::Store;
use crate::lists::Mirror;

/// Where models.dev publishes the list.
const URL: &str = "https://models.dev/api.json";
/// How long the list counts as current.
const CURRENT: Duration = Duration::from_secs(10 * 60);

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
pub struct Directory(Arc<Mirror<Providers>>);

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

impl Directory {
    /// The list that the database keeps, fetched from `url`, else from models.dev, when it
    /// is due.
    pub(crate) async fn new(url: Option<&str>, store: Store) -> Self {
        Self(Mirror::new("models.dev", url.unwrap_or(URL), CURRENT, store).await)
    }

    /// The list as it stands; fetches it in the background when it is due, and waits up to
    /// 10 seconds for it while none is known.
    pub async fn status(&self) -> DirectoryStatus {
        let latest = self.0.latest().await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_list_counts_providers_models_and_prices() {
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
        let router = axum::Router::new().route("/api.json", axum::routing::get(|| async move { list.to_string() }));
        let url = format!("{}/api.json", crate::serve(router).await);
        let dir = crate::temp_dir();
        let directory = Directory::new(Some(&url), Store::open(&dir.join("db")).await.unwrap()).await;
        let status = directory.status().await;
        assert_eq!((status.providers, status.models, status.priced), (2, 2, 1));
        assert_eq!(status.error, None);
        let list = directory.0.latest().await.value.unwrap().1;
        let flash = &list["deepseek"].models["deepseek-v4.1-flash"];
        let cost = Cost {
            input: 0.15,
            output: 0.6,
            cache_read: Some(0.003),
        };
        assert_eq!((flash.cost, flash.limit.context), (Some(cost), 1_048_576));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
