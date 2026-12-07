//! Benchmarks from [Artificial Analysis](https://artificialanalysis.ai/), which asks for
//! attribution wherever they are shown: each model's Intelligence Index, and the cost and
//! time of one task of the index (time only with a Pro key).
//!
//! The list is fetched when someone asks for it, at most every 10 minutes and no more
//! often than the daily quota allows with a fifth to spare. The database keeps every model
//! ever listed and each value from the time it changed. Models drop out of the list, and
//! Artificial Analysis rescales its index now and then. So that values stay comparable,
//! each change is measured on the models listed before and after it, as the median ratio
//! of new to old values, and a model that dropped out keeps its last value times the
//! ratios of the changes since. A model benchmarked again on its own leaves the median
//! alone; a rescale, which moves every model, does not.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http_body_util::{BodyExt, Empty, Limited};
use hyper::Request;
use hyper::header::USER_AGENT;
use serde::Deserialize;
use slopfarm_upstream::Price;
use tokio::sync::{OnceCell, watch};

use crate::images::{Web, web};
use crate::journal::{Store, millis, time};
use crate::lock;

/// The API; below it, the list of language models has time per task for Pro keys, and
/// below `/free` without it for all keys.
const API: &str = "https://artificialanalysis.ai/api/v2";
/// The shortest time between two fetches.
const OFTEN: Duration = Duration::from_secs(10 * 60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const TIMEOUT: Duration = Duration::from_secs(30);
/// The most pages and bytes a fetch reads.
const PAGES: u32 = 50;
const PAGE_BYTES: usize = 32 << 20;

const INTELLIGENCE: &str = "intelligence";
const COST_PER_TASK: &str = "cost_per_task";
const TIME_PER_TASK: &str = "time_per_task";
const INPUT_PRICE: &str = "input_price";
const OUTPUT_PRICE: &str = "output_price";
const CACHED_PRICE: &str = "cached_input_price";

/// A model that Artificial Analysis lists or listed, with its values in the scale of the
/// latest list.
#[derive(Debug, Clone, PartialEq)]
pub struct Benchmark {
    /// Artificial Analysis's ID, which stays the same while names and slugs may change.
    pub id: String,
    pub name: String,
    pub slug: String,
    pub creator: String,
    /// Whether the latest list has the model.
    pub current: bool,
    /// When a list had the model last.
    pub listed: SystemTime,
    /// The Artificial Analysis Intelligence Index.
    pub intelligence: Option<f64>,
    /// What one task of the index costs, in USD.
    pub cost_per_task: Option<f64>,
    /// How long one task of the index takes, in seconds.
    pub time_per_task: Option<f64>,
    /// The price that Artificial Analysis assumes, as it lists it last.
    pub price: Option<Price>,
}

/// The benchmarks as they stand.
#[derive(Debug, Clone, Default)]
pub struct BenchmarkStatus {
    /// Every model ever listed, the most intelligent first.
    pub models: Vec<Benchmark>,
    /// When the list was fetched last.
    pub fetched: Option<SystemTime>,
    /// The version of the Intelligence Index in the latest list, such as 5 for v5.0.
    pub version: Option<f64>,
    /// Why the latest fetch failed.
    pub error: Option<String>,
}

/// The benchmarks of Artificial Analysis, for the dashboard and for routing.
#[derive(Debug, Clone)]
pub struct Benchmarks(Arc<Source>);

impl Benchmarks {
    pub(crate) fn new(api: Option<&str>, key_file: PathBuf, store: Store) -> Self {
        let models = format!("{}/language/models", api.unwrap_or(API).trim_end_matches('/'));
        Self(Arc::new(Source::new(models, key_file, store)))
    }

    /// The benchmarks as they stand; fetches the list in the background when it is due,
    /// and waits for it while none is known.
    pub async fn status(&self) -> BenchmarkStatus {
        self.0.status().await
    }
}

#[derive(Debug)]
struct Source {
    api: String,
    key_file: PathBuf,
    store: Store,
    web: Web,
    /// Set once the benchmarks in the database are read.
    loaded: OnceCell<()>,
    state: Mutex<State>,
    /// Tells those that wait for a fetch that it ended.
    fetched: watch::Sender<()>,
}

#[derive(Debug, Default)]
struct State {
    status: BenchmarkStatus,
    /// The latest value of each model's metrics, by ID and metric.
    latest: HashMap<(String, String), f64>,
    /// When the next fetch may start.
    next: Option<SystemTime>,
    fetching: bool,
    /// Whether the key covers only the free list.
    free: bool,
}

impl Source {
    fn new(api: String, key_file: PathBuf, store: Store) -> Self {
        Self {
            api,
            key_file,
            store,
            web: web(),
            loaded: OnceCell::new(),
            state: Mutex::default(),
            fetched: watch::Sender::new(()),
        }
    }

    async fn status(self: &Arc<Self>) -> BenchmarkStatus {
        self.loaded
            .get_or_init(|| async {
                match load(&self.store).await {
                    Ok(history) => lock(&self.state).apply(&history),
                    Err(e) => lock(&self.state).status.error = Some(format!("cannot read the benchmarks: {e}")),
                }
            })
            .await;
        // Subscribed before the state is read, so that the end of a fetch is not missed.
        let mut fetched = self.fetched.subscribe();
        let (due, wait) = {
            let mut state = lock(&self.state);
            let due = !state.fetching && state.next.is_none_or(|next| SystemTime::now() >= next);
            state.fetching |= due;
            (due, state.fetching && state.status.models.is_empty())
        };
        // The fetch runs on its own, so that a caller that gives up does not stop it.
        if due {
            let source = Arc::clone(self);
            tokio::spawn(async move { source.refresh().await });
        }
        if wait {
            let _ = fetched.changed().await;
        }
        lock(&self.state).status.clone()
    }

    /// Fetches the list, keeps what changed, and works out the values again.
    async fn refresh(&self) {
        let free = lock(&self.state).free;
        let fetched = self.fetch(free).await;
        let now = SystemTime::now();
        let saved = match &fetched {
            Ok(fetched) => {
                let changed = changes(&lock(&self.state).latest, &fetched.models);
                save(&self.store, now, &fetched.models, &changed)
                    .await
                    .map_err(|e| format!("cannot store the benchmarks: {e}"))
            }
            Err(failure) => Err(failure.message.clone()),
        };
        let history = match saved {
            Ok(()) => load(&self.store)
                .await
                .map_err(|e| format!("cannot read the benchmarks: {e}")),
            Err(error) => Err(error),
        };
        let mut state = lock(&self.state);
        state.fetching = false;
        match fetched {
            Ok(fetched) => {
                state.next = Some(next_fetch(now, fetched.pages, fetched.quota.as_ref()));
                state.free = fetched.free;
                state.status.version = fetched.version;
                state.status.fetched = Some(now);
            }
            Err(failure) => state.next = Some(now + failure.wait.unwrap_or(OFTEN).max(OFTEN)),
        }
        match history {
            Ok(history) => {
                state.apply(&history);
                state.status.error = None;
            }
            Err(error) => {
                tracing::warn!(%error, "cannot refresh the benchmarks");
                state.status.error = Some(error);
            }
        }
        drop(state);
        self.fetched.send_replace(());
    }

    /// Every page of the list: the Pro one, else the free one.
    async fn fetch(&self, mut free: bool) -> Result<Fetched, Failure> {
        let key = std::fs::read_to_string(&self.key_file)
            .map_err(|e| Failure::from(format!("cannot read {}: {e}", self.key_file.display())))?;
        let mut fetched = Fetched::default();
        let mut page = 1;
        while page <= PAGES {
            let url = format!("{}{}?page={page}", self.api, if free { "/free" } else { "" });
            let request = Request::get(url)
                .header("x-api-key", key.trim())
                .header(USER_AGENT, "slopfarm")
                .body(Empty::new())
                .map_err(|e| Failure::from(e.to_string()))?;
            let response = tokio::time::timeout(TIMEOUT, self.web.request(request))
                .await
                .map_err(|_| Failure::from("Artificial Analysis did not answer in time".to_owned()))?
                .map_err(|e| Failure::from(format!("cannot reach Artificial Analysis: {e}")))?;
            let header = |name: &str| {
                let value = response.headers().get(name)?.to_str().ok()?;
                value.parse::<u64>().ok()
            };
            fetched.quota = match (header("x-ratelimit-limit"), header("x-ratelimit-remaining")) {
                (Some(limit), Some(remaining)) => Some(Quota {
                    limit,
                    remaining,
                    reset: header("x-ratelimit-reset").map(|s| UNIX_EPOCH + Duration::from_secs(s)),
                }),
                _ => fetched.quota,
            };
            let status = response.status().as_u16();
            if status == 403 && !free {
                // A free key; the free list has the rest.
                (free, page) = (true, 1);
                fetched.models.clear();
                continue;
            }
            let wait = header("retry-after").map(Duration::from_secs);
            let body = Limited::new(response.into_body(), PAGE_BYTES)
                .collect()
                .await
                .map_err(|e| Failure::from(format!("cannot read the list: {e}")))?
                .to_bytes();
            if status != 200 {
                let message = String::from_utf8_lossy(&body[..body.len().min(300)]);
                return Err(Failure {
                    message: format!("Artificial Analysis answered {status}: {message}"),
                    wait,
                });
            }
            let page_of: Page =
                serde_json::from_slice(&body).map_err(|e| Failure::from(format!("cannot read the list: {e}")))?;
            fetched.models.extend(page_of.data);
            fetched.version = page_of.intelligence_index_version;
            fetched.pages += 1;
            if !page_of.pagination.has_more {
                break;
            }
            page += 1;
        }
        fetched.free = free;
        Ok(fetched)
    }
}

impl State {
    fn apply(&mut self, history: &History) {
        self.latest = latest(&history.values);
        self.status.models = benchmarks(history, &self.latest);
    }
}

/// What a fetch got.
#[derive(Debug, Default)]
struct Fetched {
    models: Vec<Listed>,
    version: Option<f64>,
    free: bool,
    pages: u32,
    quota: Option<Quota>,
}

/// Why a fetch failed, and how long Artificial Analysis asked to wait.
#[derive(Debug)]
struct Failure {
    message: String,
    wait: Option<Duration>,
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self { message, wait: None }
    }
}

/// The daily quota of the key, as the last answer reported it.
#[derive(Debug)]
struct Quota {
    limit: u64,
    remaining: u64,
    reset: Option<SystemTime>,
}

/// When the next fetch may start: at least 10 minutes on, no sooner than the daily quota
/// allows with a fifth to spare, and only after the quota resets if what is left would
/// not do.
fn next_fetch(now: SystemTime, pages: u32, quota: Option<&Quota>) -> SystemTime {
    let Some(quota) = quota else {
        return now + OFTEN;
    };
    let share = DAY.mul_f64(f64::from(pages.max(1)) / (quota.limit as f64 * 0.8).max(1.0));
    let next = now + share.max(OFTEN);
    match quota.reset {
        Some(reset) if quota.remaining < u64::from(pages) => next.max(reset),
        _ => next,
    }
}

#[derive(Debug, Deserialize)]
struct Page {
    intelligence_index_version: Option<f64>,
    pagination: Pagination,
    data: Vec<Listed>,
}

#[derive(Debug, Deserialize)]
struct Pagination {
    has_more: bool,
}

/// A model in the list, with what slopfarm keeps of it.
#[derive(Debug, Deserialize)]
struct Listed {
    id: String,
    name: String,
    slug: String,
    model_creator: Creator,
    #[serde(default)]
    evaluations: Evaluations,
    artificial_analysis_intelligence_index_cost: Option<IndexCost>,
    performance_v3: Option<PerformanceV3>,
    pricing: Option<Pricing>,
}

#[derive(Debug, Deserialize)]
struct Pricing {
    price_1m_input_tokens: Option<f64>,
    price_1m_output_tokens: Option<f64>,
    price_1m_cache_hit_tokens: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct Creator {
    name: String,
}

#[derive(Debug, Default, Deserialize)]
struct Evaluations {
    artificial_analysis_intelligence_index: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct IndexCost {
    cost_per_task: Option<Total>,
}

#[derive(Debug, Deserialize)]
struct Total {
    total_cost: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct PerformanceV3 {
    time_per_task_seconds: Option<f64>,
}

impl Listed {
    fn values(&self) -> [(&'static str, Option<f64>); 6] {
        let cost = self.artificial_analysis_intelligence_index_cost.as_ref();
        let pricing = self.pricing.as_ref();
        [
            (INTELLIGENCE, self.evaluations.artificial_analysis_intelligence_index),
            (COST_PER_TASK, cost.and_then(|c| c.cost_per_task.as_ref()?.total_cost)),
            (
                TIME_PER_TASK,
                self.performance_v3.as_ref().and_then(|p| p.time_per_task_seconds),
            ),
            (INPUT_PRICE, pricing.and_then(|p| p.price_1m_input_tokens)),
            (OUTPUT_PRICE, pricing.and_then(|p| p.price_1m_output_tokens)),
            (CACHED_PRICE, pricing.and_then(|p| p.price_1m_cache_hit_tokens)),
        ]
    }
}

/// The models and values in the database.
#[derive(Debug, Default)]
struct History {
    models: Vec<Known>,
    values: Vec<Value>,
}

#[derive(Debug)]
struct Known {
    id: String,
    name: String,
    slug: String,
    creator: String,
    first_seen: i64,
    last_seen: i64,
}

/// A value of a model's metric from the time it was listed with it.
#[derive(Debug)]
struct Value {
    model: String,
    metric: String,
    since: i64,
    value: f64,
}

async fn load(store: &Store) -> Result<History, turso::Error> {
    let conn = store.connect()?;
    let mut history = History::default();
    let mut rows = conn
        .query(
            "SELECT id, name, slug, creator, first_seen, last_seen FROM benchmark_models",
            (),
        )
        .await?;
    while let Some(row) = rows.next().await? {
        history.models.push(Known {
            id: row.get(0)?,
            name: row.get(1)?,
            slug: row.get(2)?,
            creator: row.get(3)?,
            first_seen: row.get(4)?,
            last_seen: row.get(5)?,
        });
    }
    let mut rows = conn
        .query("SELECT model, metric, since, value FROM benchmark_values", ())
        .await?;
    while let Some(row) = rows.next().await? {
        history.values.push(Value {
            model: row.get(0)?,
            metric: row.get(1)?,
            since: row.get(2)?,
            value: row.get(3)?,
        });
    }
    Ok(history)
}

/// Notes that the list at `at` had the models, with the values that changed.
async fn save(store: &Store, at: SystemTime, listed: &[Listed], changed: &[Value]) -> Result<(), turso::Error> {
    let conn = store.connect()?;
    let tx = conn.unchecked_transaction().await?;
    let at = millis(at);
    let mut known = tx
        .prepare(
            "INSERT OR IGNORE INTO benchmark_models (id, name, slug, creator, first_seen, last_seen) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        )
        .await?;
    let mut seen = tx
        .prepare("UPDATE benchmark_models SET name = ?2, slug = ?3, creator = ?4, last_seen = ?5 WHERE id = ?1")
        .await?;
    for model in listed {
        let row = (
            model.id.as_str(),
            model.name.as_str(),
            model.slug.as_str(),
            model.model_creator.name.as_str(),
            at,
        );
        known.execute(row).await?;
        seen.execute(row).await?;
    }
    let mut value = tx
        .prepare("INSERT OR REPLACE INTO benchmark_values (model, metric, since, value) VALUES (?1, ?2, ?3, ?4)")
        .await?;
    for v in changed {
        value
            .execute((v.model.as_str(), v.metric.as_str(), at, v.value))
            .await?;
    }
    tx.commit().await
}

/// The latest value of each model's metrics.
fn latest(values: &[Value]) -> HashMap<(String, String), f64> {
    let mut latest: HashMap<(String, String), (i64, f64)> = HashMap::new();
    for v in values {
        let entry = latest
            .entry((v.model.clone(), v.metric.clone()))
            .or_insert((v.since, v.value));
        if v.since >= entry.0 {
            *entry = (v.since, v.value);
        }
    }
    latest.into_iter().map(|(key, (_, value))| (key, value)).collect()
}

/// The values in the list that differ from the latest ones; `since` is left at 0.
fn changes(latest: &HashMap<(String, String), f64>, listed: &[Listed]) -> Vec<Value> {
    let mut changed = Vec::new();
    for model in listed {
        for (metric, value) in model.values() {
            let key = (model.id.clone(), metric.to_owned());
            if let Some(value) = value.filter(|v| latest.get(&key) != Some(v)) {
                let (model, metric) = key;
                changed.push(Value {
                    model,
                    metric,
                    since: 0,
                    value,
                });
            }
        }
    }
    changed
}

/// Every model in the database with its values in the scale of the latest list, the most
/// intelligent first. Prices are what they were last, since they are in USD, not in a
/// scale of Artificial Analysis.
fn benchmarks(history: &History, prices: &HashMap<(String, String), f64>) -> Vec<Benchmark> {
    let price = |id: &str, metric: &str| prices.get(&(id.to_owned(), metric.to_owned())).copied();
    let latest = history.models.iter().map(|m| m.last_seen).max().unwrap_or_default();
    let models: HashMap<&str, &Known> = history.models.iter().map(|m| (m.id.as_str(), m)).collect();
    let [intelligence, cost, time_per_task] =
        [INTELLIGENCE, COST_PER_TASK, TIME_PER_TASK].map(|metric| carry(metric, &models, &history.values));
    let mut list: Vec<_> = history
        .models
        .iter()
        .map(|m| Benchmark {
            id: m.id.clone(),
            name: m.name.clone(),
            slug: m.slug.clone(),
            creator: m.creator.clone(),
            current: m.last_seen == latest,
            listed: time(m.last_seen),
            intelligence: intelligence.get(m.id.as_str()).copied(),
            cost_per_task: cost.get(m.id.as_str()).copied(),
            time_per_task: time_per_task.get(m.id.as_str()).copied(),
            price: (price(&m.id, INPUT_PRICE).zip(price(&m.id, OUTPUT_PRICE))).map(|(input, output)| Price {
                input,
                output,
                cached_input: price(&m.id, CACHED_PRICE),
            }),
        })
        .collect();
    let rank = |b: &Benchmark| b.intelligence.unwrap_or(f64::NEG_INFINITY);
    list.sort_by(|a, b| rank(b).total_cmp(&rank(a)).then_with(|| a.name.cmp(&b.name)));
    list
}

/// Each model's latest value of a metric, carried through every change of scale since a
/// list had it last. A change is the median ratio of new to old values of the models
/// listed before and after it, unchanged ones counting as 1.
fn carry<'a>(metric: &str, models: &HashMap<&'a str, &Known>, values: &'a [Value]) -> HashMap<&'a str, f64> {
    let mut rows: Vec<&Value> = values.iter().filter(|v| v.metric == metric).collect();
    rows.sort_by_key(|v| v.since);
    let mut current: HashMap<&str, f64> = HashMap::new();
    // When each change happened, and how it scaled the listed models.
    let mut changes: Vec<(i64, f64)> = Vec::new();
    for group in rows.chunk_by(|a, b| a.since == b.since) {
        let at = group[0].since;
        let new: HashMap<&str, f64> = group.iter().map(|v| (v.model.as_str(), v.value)).collect();
        let listed = |model: &str| (models.get(model)).is_some_and(|m| m.first_seen <= at && at <= m.last_seen);
        let mut ratios: Vec<f64> = (current.iter())
            .filter(|(model, old)| listed(model) && **old > 0.0)
            .map(|(model, old)| new.get(model).map_or(1.0, |new| new / old))
            .collect();
        changes.push((at, median(&mut ratios).unwrap_or(1.0)));
        current.extend(new);
    }
    current
        .into_iter()
        .map(|(model, value)| {
            let last = models.get(model).map_or(i64::MAX, |m| m.last_seen);
            let since: f64 = (changes.iter()).filter(|(at, _)| *at > last).map(|(_, f)| f).product();
            (model, value * since)
        })
        .collect()
}

fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    match values.len() {
        0 => None,
        n if n % 2 == 1 => Some(values[middle]),
        _ => Some((values[middle - 1] + values[middle]) / 2.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known(id: &str, first_seen: i64, last_seen: i64) -> Known {
        Known {
            id: id.into(),
            name: id.into(),
            slug: id.into(),
            creator: "c".into(),
            first_seen,
            last_seen,
        }
    }

    fn value(model: &str, since: i64, value: f64) -> Value {
        Value {
            model: model.into(),
            metric: INTELLIGENCE.into(),
            since,
            value,
        }
    }

    #[test]
    fn values_of_dropped_models_follow_every_rescale() {
        // At 1 five models are listed. `old` drops out after 1, `mid` after 2. At 2 the
        // index is rescaled to half, at 3 `a` alone is benchmarked again, at 4 the index
        // is rescaled to three times, and `new` comes.
        let history = History {
            models: vec![
                known("a", 1, 4),
                known("b", 1, 4),
                known("c", 1, 4),
                known("old", 1, 1),
                known("mid", 1, 2),
                known("new", 4, 4),
            ],
            values: vec![
                value("a", 1, 60.0),
                value("b", 1, 50.0),
                value("c", 1, 40.0),
                value("old", 1, 30.0),
                value("mid", 1, 20.0),
                value("a", 2, 30.0),
                value("b", 2, 25.0),
                value("c", 2, 20.0),
                value("mid", 2, 10.0),
                value("a", 3, 33.0),
                value("a", 4, 99.0),
                value("b", 4, 75.0),
                value("c", 4, 60.0),
                value("new", 4, 70.0),
            ],
        };
        let models: HashMap<&str, &Known> = history.models.iter().map(|m| (m.id.as_str(), m)).collect();
        let carried = carry(INTELLIGENCE, &models, &history.values);
        let near = |model: &str, expected: f64| {
            let got = carried[model];
            assert!((got - expected).abs() < 1e-9, "{model}: {got} instead of {expected}");
        };
        near("a", 99.0);
        near("new", 70.0);
        near("old", 30.0 * 0.5 * 3.0);
        near("mid", 10.0 * 3.0);

        let list = benchmarks(&history, &latest(&history.values));
        let order: Vec<_> = list.iter().map(|b| (b.id.as_str(), b.current)).collect();
        assert_eq!(
            order,
            [
                ("a", true),
                ("b", true),
                ("new", true),
                ("c", true),
                ("old", false),
                ("mid", false)
            ]
        );
    }

    #[test]
    fn fetches_stay_within_the_quota() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let quota = |limit, remaining| Quota {
            limit,
            remaining,
            reset: Some(now + Duration::from_secs(5 * 3600)),
        };
        let after = |pages, quota: Option<&Quota>| next_fetch(now, pages, quota).duration_since(now).unwrap();
        assert_eq!(after(2, None), OFTEN);
        assert_eq!(
            after(2, Some(&quota(100, 50))),
            Duration::from_secs(36 * 60),
            "free: 100 a day"
        );
        assert_eq!(after(2, Some(&quota(500, 50))), OFTEN, "pro: 500 a day");
        assert_eq!(
            after(2, Some(&quota(100, 1))),
            Duration::from_secs(5 * 3600),
            "until the reset"
        );
    }

    /// A mock of Artificial Analysis for a free key: the Pro list refuses it, and the free
    /// list comes in two pages. `scale` scales every value.
    fn api(scale: f64, models: &'static [&'static str]) -> axum::Router {
        use axum::http::{HeaderMap, StatusCode, Uri};
        use axum::routing::get;
        let pro = || async {
            (
                StatusCode::FORBIDDEN,
                axum::Json(serde_json::json!({"error": "Pro only"})),
            )
        };
        let free = move |headers: HeaderMap, uri: Uri| async move {
            assert_eq!(headers["x-api-key"], "aa-key");
            let page: usize = uri.query().and_then(|q| q.strip_prefix("page=")?.parse().ok()).unwrap();
            let data: Vec<_> = (models.iter().enumerate())
                .filter(|(i, _)| i % 2 + 1 == page)
                .map(|(i, id)| {
                    serde_json::json!({
                        "id": id, "name": id.to_uppercase(), "slug": id, "model_creator": {"id": "x", "name": "Lab"},
                        "evaluations": {"artificial_analysis_intelligence_index": (60 - 10 * i) as f64 * scale},
                        "artificial_analysis_intelligence_index_cost": {"total_cost": 100.0, "cost_per_task": {"total_cost": 2.0 * scale}},
                        "pricing": {"price_1m_input_tokens": 1.0, "price_1m_output_tokens": 4.0 * scale,
                            "price_1m_cache_hit_tokens": 0.1}
                    })
                })
                .collect();
            let body = serde_json::json!({"tier": "free", "intelligence_index_version": 5,
                "pagination": {"page": page, "page_size": 200, "total_pages": 2, "has_more": page == 1}, "data": data});
            let mut headers = HeaderMap::new();
            headers.insert("x-ratelimit-limit", "100".parse().unwrap());
            headers.insert("x-ratelimit-remaining", "90".parse().unwrap());
            (headers, axum::Json(body))
        };
        axum::Router::new()
            .route("/models", get(pro))
            .route("/models/free", get(free))
    }

    #[tokio::test]
    async fn lists_are_kept_and_scaled() {
        let dir = crate::temp_dir();
        std::fs::write(dir.join("aa.key"), "aa-key\n").unwrap();
        let store = Store::open(&dir.join("db")).await.unwrap();
        let serve = |router: axum::Router| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            format!("http://{addr}/models")
        };

        let first = serve(api(1.0, &["a", "b", "c", "gone"])).await;
        let source = Source::new(first, dir.join("aa.key"), store.clone());
        source.refresh().await;
        let status = lock(&source.state).status.clone();
        assert_eq!(status.error, None);
        assert_eq!((status.models.len(), status.version), (4, Some(5.0)));
        assert_eq!(status.models[0].intelligence, Some(60.0));
        assert_eq!(status.models[0].cost_per_task, Some(2.0));
        assert_eq!(status.models[0].time_per_task, None, "free keys get no time per task");
        let price = Price {
            input: 1.0,
            output: 4.0,
            cached_input: Some(0.1),
        };
        assert_eq!(status.models[0].price, Some(price));
        assert!(lock(&source.state).free, "the Pro list refused the key");
        let next = lock(&source.state)
            .next
            .unwrap()
            .duration_since(status.fetched.unwrap())
            .unwrap();
        assert_eq!(next, Duration::from_secs(36 * 60), "two pages of a quota of 100 a day");

        // Later the index is rescaled to half, and `gone` is no longer listed.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let second = serve(api(0.5, &["a", "b", "c"])).await;
        let source = Source::new(second, dir.join("aa.key"), store);
        let history = load(&source.store).await.unwrap();
        lock(&source.state).apply(&history);
        source.refresh().await;
        let status = lock(&source.state).status.clone();
        let values: Vec<_> = (status.models.iter())
            .map(|b| (b.id.as_str(), b.current, b.intelligence, b.cost_per_task))
            .collect();
        assert_eq!(
            values,
            [
                ("a", true, Some(30.0), Some(1.0)),
                ("b", true, Some(25.0), Some(1.0)),
                ("c", true, Some(20.0), Some(1.0)),
                ("gone", false, Some(15.0), Some(1.0)),
            ],
            "the model that dropped out is scaled like the others"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_first_fetch_outlasts_a_caller_that_gives_up() {
        let dir = crate::temp_dir();
        std::fs::write(dir.join("aa.key"), "aa-key\n").unwrap();
        let store = Store::open(&dir.join("db")).await.unwrap();
        let slow = api(1.0, &["a", "b"]).layer(axum::middleware::from_fn(
            |request, next: axum::middleware::Next| async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                next.run(request).await
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, slow).await.unwrap() });
        let source = Arc::new(Source::new(format!("http://{addr}/models"), dir.join("aa.key"), store));

        let gave_up = tokio::time::timeout(Duration::from_millis(10), source.status()).await;
        assert!(gave_up.is_err());
        let status = source.status().await;
        assert_eq!(status.models.len(), 2, "the next caller waits for the fetch under way");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
