//! Scores of decision models from [DecisionBench](https://www.decisionbench.lol/), whose
//! data is under CC BY 4.0: each model's overall score from 0 to 100, the mean of seven
//! benchmarks that every decision model of OpenRouter takes, on each of which the best
//! model scores 100 and the worst 0. DecisionBench updates them about daily, so the list
//! is fetched when it is read, at most every hour; a failed fetch keeps the list from
//! before and is tried again after a minute. The database keeps it as fetched last.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use slopfarm_upstream::Web;

use crate::cache::{Cache, Fetch};
use crate::journal::Store;
use crate::lists::{cache, keep};

/// Where DecisionBench publishes its leaderboard.
const URL: &str = "https://www.decisionbench.lol/leaderboard.json";
/// How long the list counts as current.
const CURRENT: Duration = Duration::from_secs(60 * 60);
/// How long after a failed fetch the list is fetched again.
const RETRY: Duration = Duration::from_secs(60);
/// How long a caller waits for the first list.
const WAIT: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(30);
/// The most bytes of the list: it took 50 KB in December 2026.
const LIMIT: usize = 8 << 20;
/// The table that keeps the list, and its name there.
const TABLE: &str = "directories";
const SOURCE: &str = "decisionbench";

/// DecisionBench's leaderboard, with what slopfarm keeps of it.
#[derive(Debug, Serialize, Deserialize)]
struct Board {
    models: Vec<Listed>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listed {
    slug: String,
    label: String,
    score: Option<f64>,
    /// Its rank among every version of every model; none while results are missing, when
    /// its score is that of some benchmarks only.
    rank_all_versions: Option<u32>,
}

/// A decision model as DecisionBench scores it.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionScore {
    /// OpenRouter's ID of the model, such as `perplexity/pplx-decider-v1.3`.
    pub slug: String,
    /// Its name, such as `Decider V1.3`.
    pub label: String,
    /// Its overall score, from 0 to 100.
    pub score: f64,
}

/// DecisionBench's scores as they stand.
#[derive(Debug, Clone)]
pub struct DecisionBenchStatus {
    /// The models with results on every benchmark, the best first.
    pub models: Vec<DecisionScore>,
    /// When the list was fetched last.
    pub fetched: Option<SystemTime>,
    /// Why the latest fetch failed.
    pub error: Option<String>,
}

/// DecisionBench's scores of decision models, as fetched last.
#[derive(Debug, Clone)]
pub struct DecisionBench(Arc<Source>);

#[derive(Debug)]
struct Source {
    url: String,
    web: Web,
    store: Store,
    list: Arc<Cache<Arc<Board>>>,
}

impl DecisionBench {
    /// The list that the database keeps, fetched from `url`, else from DecisionBench, when
    /// it is due.
    pub(crate) async fn new(url: Option<&str>, store: Store) -> Self {
        let list = cache(store.lists(TABLE, |name| name == SOURCE).await.remove(SOURCE), CURRENT);
        Self(Arc::new(Source {
            url: url.unwrap_or(URL).to_owned(),
            web: Web::default(),
            store,
            list,
        }))
    }

    /// The scores as they stand; fetches them in the background when they are due, and
    /// waits up to 10 seconds for them while none are known.
    pub async fn status(&self) -> DecisionBenchStatus {
        let source = &self.0;
        let latest = (source.list).wait(|| Arc::clone(source).refresh(), WAIT).await;
        let (fetched, board) = latest.value.unzip();
        let mut models: Vec<_> = (board.iter().flat_map(|board| &board.models))
            .filter_map(|m| {
                Some(DecisionScore {
                    score: m.score.filter(|_| m.rank_all_versions.is_some())?,
                    slug: m.slug.clone(),
                    label: m.label.clone(),
                })
            })
            .collect();
        models.sort_by(|a, b| b.score.total_cmp(&a.score));
        DecisionBenchStatus {
            models,
            fetched,
            error: latest.error,
        }
    }
}

impl Source {
    /// Fetches the list and keeps it.
    async fn refresh(self: Arc<Self>) -> Fetch<Arc<Board>> {
        let fetched = self.fetch().await;
        keep(&self.store, TABLE, SOURCE, &fetched).await;
        Fetch {
            next: if fetched.is_ok() { CURRENT } else { RETRY },
            value: fetched.map(Arc::new),
        }
    }

    async fn fetch(&self) -> Result<Board, String> {
        let response = (self.web.get(&self.url, &[], LIMIT, TIMEOUT).await)
            .map_err(|e| format!("cannot fetch from DecisionBench: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("DecisionBench answered {}", response.status()));
        }
        serde_json::from_slice(response.body()).map_err(|e| format!("cannot read the list: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use axum::http::StatusCode;
    use serde_json::json;

    use super::*;

    /// DecisionBench with three models, one of them without every result; it fails with
    /// 503 after the first fetch. Counts the fetches.
    async fn decision_bench(fetches: Arc<AtomicU32>) -> String {
        let model = |slug: &str, label: &str, score: f64, rank: Option<u32>| {
            json!({"slug": slug, "label": label, "vendor": "Lab", "score": score, "rankAllVersions": rank,
                "newestVersion": null, "retired": false, "benchmarks": {"sudoku": {"score": 0.9, "rank": 1}}})
        };
        let board = json!({"name": "DecisionBench leaderboard", "updatedAt": "2026-12-11T23:48:10.386Z",
        "models": [
            model("perplexity/pplx-decider-v1.3", "Decider V1.3", 79.6, Some(5)),
            model("liquid/d1.3-ultra", "d1.3-ultra", 87.6, Some(2)),
            model("inception/mercury-decide", "Mercury Decide", 58.9, None),
        ]});
        let api = move || async move {
            if fetches.fetch_add(1, Ordering::Relaxed) > 0 {
                return (StatusCode::SERVICE_UNAVAILABLE, String::new());
            }
            (StatusCode::OK, board.to_string())
        };
        let router = axum::Router::new().route("/leaderboard.json", axum::routing::get(api));
        format!("{}/leaderboard.json", crate::serve(router).await)
    }

    #[tokio::test]
    async fn the_scores_are_mirrored() {
        let dir = crate::temp_dir();
        let store = Store::open(&dir.join("db")).await.unwrap();
        let fetches = Arc::new(AtomicU32::new(0));
        let url = decision_bench(fetches.clone()).await;
        let bench = DecisionBench::new(Some(&url), store.clone()).await;
        let status = bench.status().await;
        // The best first; a model without every result has no score.
        let scores: Vec<_> = status.models.iter().map(|m| (m.slug.as_str(), m.score)).collect();
        assert_eq!(
            scores,
            [("liquid/d1.3-ultra", 87.6), ("perplexity/pplx-decider-v1.3", 79.6)]
        );
        assert_eq!(status.error, None);

        // After a restart, the list kept counts beside models.dev's, which the same table
        // keeps, and is not fetched before it is due.
        let models_dev = json!({"deepseek": {"name": "DeepSeek", "models": {}}});
        keep(&store, TABLE, "models.dev", &Ok::<_, String>(models_dev)).await;
        let restarted = DecisionBench::new(Some(&url), store).await;
        assert_eq!(restarted.status().await.models.len(), 2);
        restarted.0.list.settled().await;
        assert_eq!(fetches.load(Ordering::Relaxed), 1);

        // A failed fetch keeps the list.
        restarted.0.list.outdate();
        restarted.status().await;
        restarted.0.list.settled().await;
        let status = restarted.status().await;
        assert_eq!(status.models.len(), 2);
        assert_eq!(
            status.error.as_deref(),
            Some("DecisionBench answered 503 Service Unavailable")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
