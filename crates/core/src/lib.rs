//! The gateway: it routes consumer requests to upstream providers and records them.
//!
//! A request names a model by an alias, as a routing model or as
//! `internal/<provider>/<model>`. The gateway adapts
//! the request to the provider, emulates what the provider lacks, hides secrets, searches
//! the web for the model where a provider searches, keeps models within their budgets
//! and the limits that providers report, skips targets that failed recently, and passes
//! the answer back. Each request leaves a log
//! line, a [`Record`] in the turso database, metrics and a trace.

mod benchmarks;
mod blobs;
mod bodies;
mod budget;
mod cache;
mod config;
mod cooldown;
mod cost;
mod decisionbench;
mod directory;
mod donations;
mod emulate;
mod gateway;
mod hiding;
mod images;
mod journal;
mod judge;
mod lists;
mod meter;
mod metrics;
mod prefixes;
mod quota;
mod recommend;
mod search;
mod secret;
mod signin;
mod tokens;
mod trace;
mod turn;

pub use benchmarks::{Benchmark, BenchmarkStatus, Benchmarks};
pub use bodies::{BodyCount, BodyUsage, Place};
pub use budget::{BudgetStatus, BudgetWindow, Spending};
pub use config::{
    ArtificialAnalysis, BUILTIN, Budget, Budgets, Client, Config, ConfigError, CostMultiplier, Database, DecisionBench,
    Judge, ModelsDev, Provider, Source, Targets, standard_paths,
};
pub use cooldown::Cooldown;
pub use cost::{FetchedPrices, ListedPrice, Pricing, ProviderPrices, Quote, Tier};
pub use directory::{Directory, DirectoryStatus};
pub use donations::Donation;
pub use gateway::{Caller, Gateway, StartError};
pub use hiding::HiddenSecret;
pub use journal::{Attempt, Journal, ModelTotals, Record, Retention, Store, Totals, Verdicts};
pub use judge::{Judgment, Verdict};
pub use quota::{Learned, Limits, ModelLeft, PlanPoints, ProviderQuota};
pub use recommend::{
    Candidate, CandidateStatus, Pool, RecommendedStatus, Recommender, Route, RoutingModel, Scoring, Usability,
};
pub use secret::Password;
pub use signin::{SignInStatus, SignIns};
pub use slopfarm_upstream::Price;
/// Why the database failed.
pub use turso::Error as DatabaseError;

/// Locks a mutex, also after a thread panicked while it held the lock.
fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// How much of the end of a streamed text could be the start of one of the strings, which
/// the stream holds back until it knows.
fn held_back<'a>(text: &str, strings: impl IntoIterator<Item = &'a str>) -> usize {
    (strings.into_iter())
        .flat_map(|s| (1..s.len()).filter(move |&n| s.is_char_boundary(n) && text.ends_with(&s[..n])))
        .max()
        .unwrap_or(0)
}

/// A new, empty directory for a test.
#[cfg(test)]
fn temp_dir() -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("slopfarm-unit-{}-{next}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Serves `router` on a free local port; its address, such as `http://127.0.0.1:1234`.
#[cfg(test)]
async fn serve(router: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{addr}")
}

/// A streamed chunk with one choice.
#[cfg(test)]
fn chunk(choice: serde_json::Value) -> slopfarm_types::ChatCompletionChunk {
    serde_json::from_value(
        serde_json::json!({"id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [choice]}),
    )
    .unwrap()
}
