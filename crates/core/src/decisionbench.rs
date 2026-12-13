//! Scores of decision models from [DecisionBench](https://www.decisionbench.lol/), whose
//! data is under CC BY 4.0: each model's overall score from 0 to 100, the mean of seven
//! benchmarks that every decision model of OpenRouter takes, on each of which the best
//! model scores 100 and the worst 0. DecisionBench updates them about daily, so the list
//! is mirrored, fetched when it is read, at most every hour.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::cache::Latest;
use crate::journal::Store;
use crate::lists::Mirror;

/// Where DecisionBench publishes its leaderboard.
const URL: &str = "https://www.decisionbench.lol/leaderboard.json";
/// How long the list counts as current.
const CURRENT: Duration = Duration::from_secs(60 * 60);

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
pub(crate) struct DecisionScore {
    /// OpenRouter's ID of the model, such as `perplexity/pplx-decider-v1.3`.
    pub(crate) slug: String,
    /// Its name, such as `Decider V1.3`.
    pub(crate) label: String,
    /// Its overall score, from 0 to 100.
    pub(crate) score: f64,
}

/// DecisionBench's scores of decision models, as fetched last.
#[derive(Debug, Clone)]
pub(crate) struct DecisionBench(Arc<Mirror<Board>>);

impl DecisionBench {
    /// The list that the database keeps, fetched from `url`, else from DecisionBench, when
    /// it is due.
    pub(crate) async fn new(url: Option<&str>, store: Store) -> Self {
        Self(Mirror::new("DecisionBench", url.unwrap_or(URL), CURRENT, store).await)
    }

    /// The scores of the models with results on every benchmark, as they stand; fetches
    /// them in the background when they are due, and waits up to 10 seconds for them while
    /// none are known.
    pub(crate) async fn scores(&self) -> Latest<Vec<DecisionScore>> {
        let Latest { value, error } = self.0.latest().await;
        let scores = |board: Arc<Board>| {
            (board.models.iter())
                .filter_map(|m| {
                    Some(DecisionScore {
                        score: m.score.filter(|_| m.rank_all_versions.is_some())?,
                        slug: m.slug.clone(),
                        label: m.label.clone(),
                    })
                })
                .collect()
        };
        Latest {
            value: value.map(|(at, board)| (at, scores(board))),
            error,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A model without every result has no score.
    #[tokio::test]
    async fn the_models_with_every_result_are_scored() {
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
        let router = axum::Router::new().route(
            "/leaderboard.json",
            axum::routing::get(|| async move { board.to_string() }),
        );
        let url = format!("{}/leaderboard.json", crate::serve(router).await);
        let dir = crate::temp_dir();
        let bench = DecisionBench::new(Some(&url), Store::open(&dir.join("db")).await.unwrap()).await;
        let latest = bench.scores().await;
        let scores = latest.value.unwrap().1;
        let scores: Vec<_> = scores
            .iter()
            .map(|m| (m.slug.as_str(), m.label.as_str(), m.score))
            .collect();
        assert_eq!(
            scores,
            [
                ("perplexity/pplx-decider-v1.3", "Decider V1.3", 79.6),
                ("liquid/d1.3-ultra", "d1.3-ultra", 87.6)
            ]
        );
        assert_eq!(latest.error, None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
