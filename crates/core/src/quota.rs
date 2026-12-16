//! The usage limits that providers report for their keys. The gateway skips a provider
//! whose limit for a model is used up, and the dashboard shows the limits, with the pace
//! of each plan. They are fetched again once they are a minute old, and after a provider
//! refused a request. Where a plan publishes no allowance, such as MiniMax's and Codex's,
//! slopfarm sizes its windows from the plan's price, and reads them before and after its
//! own requests, to compare the points that the requests used with those that the models'
//! shares of the plan expect. Where slopfarm knows no shares, as of Codex, it learns one
//! from these points, also across restarts. Where a provider reports what each search
//! costs but not what is left of its credit, such as Exa, slopfarm counts what it spent
//! this month, also across restarts.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use slopfarm_downstream::{Limit, seconds};
use slopfarm_types::Model;
use slopfarm_upstream::{Dialect, Window};

use crate::cache::{Cache, Fetch, WAIT};
use crate::cooldown::{Cooldown, Cooldowns};
use crate::cost;
use crate::gateway::Provider;
use crate::journal::{Store, all};
use crate::lists::Lists;
use crate::lock;

/// How long fetched limits count as current.
const CURRENT: Duration = Duration::from_secs(60);
/// How long after a request its provider's windows show it: MiniMax took 0.2 s (seen
/// live on 2026-12-09).
const BOOKED: Duration = Duration::from_millis(500);
/// What a learned share counts as used before slopfarm saw any use, in months of the plan,
/// at the share that the dialect estimates, else at API prices: so the share begins there
/// and moves to what the windows show as they show more.
const PRIOR: f64 = 0.01;

/// The providers, the latest limits of each, by name, the model lists that state the
/// models' shares of a plan, and the plans whose windows slopfarm sizes, watched.
#[derive(Debug)]
pub(crate) struct Quotas {
    providers: Vec<Arc<Provider>>,
    limits: HashMap<Arc<str>, Arc<Cache<Windows>>>,
    models: Arc<Lists<Vec<Model>>>,
    watched: HashMap<Arc<str>, Arc<Watched>>,
    /// What slopfarm spent with each provider this month, for the credits that it counts.
    spent: HashMap<Arc<str>, Spent>,
    store: Store,
}

/// What slopfarm spent with a provider in the month of its credit, by the costs that its
/// searches reported, for the credit that the provider grants each month where it reports
/// none.
#[derive(Debug)]
struct Spent {
    dialect: Dialect,
    /// When the month began, and what was spent since.
    month: Mutex<(SystemTime, f64)>,
}

impl Spent {
    fn add(&self, at: SystemTime, usd: f64) {
        let Some(start) = self.start(at) else {
            return;
        };
        let mut month = lock(&self.month);
        if month.0 != start {
            *month = (start, 0.0);
        }
        month.1 += usd;
    }

    /// The window of the provider's credit, with what was spent of it this month.
    fn credit(&self, now: SystemTime) -> Option<Window> {
        let (month, usd) = *lock(&self.month);
        let spent = if Some(month) == self.start(now) { usd } else { 0.0 };
        self.dialect.credit(spent, now)
    }

    /// When the month of the credit began that `at` falls in.
    fn start(&self, at: SystemTime) -> Option<SystemTime> {
        self.dialect.credit(0.0, at)?.starts_at
    }
}

/// The limits of a provider; `None` where it reports none.
type Windows = Option<Vec<Window>>;

/// What a provider reports about the usage limits of its key.
#[derive(Debug, Clone)]
pub struct ProviderQuota {
    pub provider: String,
    /// The limits as the provider reported them last, and when; `None` before a fetch
    /// succeeded.
    pub windows: Option<(SystemTime, Vec<Window>)>,
    /// What the limits leave of each model, by model, where slopfarm knows the models'
    /// shares of the plan and what the windows hold.
    pub models: Vec<ModelLeft>,
    /// The points of the windows that slopfarm's requests used, by window and model, where
    /// slopfarm sizes the windows.
    pub points: Vec<PlanPoints>,
    /// Where slopfarm learns what a USD at API price uses of the plan: that share, in USD of
    /// the plan, and what it learned it from.
    pub learned: Option<(f64, Learned)>,
    /// The pace of the provider's plan, which routing counts the plan's prices times, to a
    /// power that grows with each model's price; `None` off a plan and before a fetch
    /// succeeded.
    pub pace: Option<f64>,
    /// Why the latest fetch failed, if it did.
    pub error: Option<String>,
}

/// The points of a window that slopfarm's requests to a model used since slopfarm started,
/// and those that the model's share of the plan expects.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanPoints {
    pub window: String,
    pub model: String,
    /// The points that the window went down by while the requests ran, shared among the
    /// models that it limits of requests that ran at once, by what each was expected to use.
    pub seen: f64,
    /// What the requests cost at the model's share of the plan, as budgets count it, in
    /// points of the window.
    pub expected: f64,
}

/// What slopfarm's requests used of a plan whose share it learns, as the plan's windows
/// went down while they ran, and what they cost at API prices.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Learned {
    /// In months of the plan.
    pub months: f64,
    /// In USD.
    pub usd: f64,
}

impl Learned {
    /// What a USD at API price uses of a plan that costs `price` a month, in USD of it,
    /// where it was estimated to use `estimate`.
    pub(crate) fn share(&self, price: f64, estimate: f64) -> f64 {
        (self.months + PRIOR) * price / (self.usd + PRIOR * price / estimate)
    }
}

/// What the limits of a key leave of a model.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelLeft {
    pub model: String,
    /// What can still be used of the model, at its API price in USD.
    pub usd: f64,
    /// The window that leaves the least.
    pub window: String,
}

impl Quotas {
    pub(crate) fn new(providers: Vec<Arc<Provider>>, models: Arc<Lists<Vec<Model>>>, store: Store) -> Self {
        let (mut limits, mut watched, mut spent) = (HashMap::new(), HashMap::new(), HashMap::new());
        for provider in &providers {
            limits.insert(provider.name.clone(), Cache::new(None, UNIX_EPOCH));
            let month = Mutex::new((UNIX_EPOCH, 0.0));
            spent.insert(
                provider.name.clone(),
                Spent {
                    dialect: provider.dialect,
                    month,
                },
            );
            if provider.plan_price.is_some() {
                let watch = Mutex::default();
                watched.insert(
                    provider.name.clone(),
                    Arc::new(Watched {
                        provider: provider.clone(),
                        watch,
                        store: store.clone(),
                    }),
                );
            }
        }
        Self {
            providers,
            limits,
            models,
            watched,
            spent,
            store,
        }
    }

    /// Counts what the providers' searches cost this month, as the journal holds it, and
    /// takes what the plans whose shares slopfarm learns were used.
    pub(crate) async fn load(&self) -> Result<(), turso::Error> {
        let now = SystemTime::now();
        for (provider, spent) in &self.spent {
            if let Some(since) = spent.start(now) {
                spent.add(now, self.store.search_cost(provider, since).await?);
            }
        }
        let used = self.store.plan_use().await?;
        for provider in &self.providers {
            *lock(&provider.learned) = used.get(&*provider.name).copied().unwrap_or_default();
        }
        Ok(())
    }

    /// Counts what a search with the provider at `at` cost, as the provider reported it.
    pub(crate) fn spend(&self, provider: &str, at: SystemTime, usd: f64) {
        if let Some(spent) = self.spent.get(provider) {
            spent.add(at, usd);
        }
    }

    /// The provider's limits as last fetched; where it reports none, the window of the
    /// credit that slopfarm counts, if the provider grants one.
    fn current(&self, provider: &str, windows: Windows) -> Windows {
        windows.or_else(|| Some(vec![self.spent.get(provider)?.credit(SystemTime::now())?]))
    }

    /// Fetches the provider's limits if they are not current, and waits up to 10 seconds
    /// for them while there are none.
    pub(crate) async fn ready(&self, provider: &Arc<Provider>) {
        if let Some(limits) = self.limits.get(&provider.name) {
            limits.wait(|| fetch(provider.clone()), WAIT).await;
        }
    }

    /// The provider's limits for the model that have not reset since they were last
    /// fetched. Fetches them in the background when they are not current. A window that
    /// holds part of what a plan costs is spent at the models' list prices, so it does not
    /// limit a model that the provider's list prices at nothing: OpenCode Go serves its
    /// free models past its limits.
    pub(crate) fn windows(&self, provider: &Arc<Provider>, model: &str) -> Vec<Window> {
        let latest = (self.limits.get(&provider.name)).and_then(|limits| limits.get(|| fetch(provider.clone())).value);
        let windows = self.current(&provider.name, latest.and_then(|(_, windows)| windows));
        let windows = windows.unwrap_or_default();
        let free = windows.iter().any(|window| window.holds.is_some()) && self.free(provider, model);
        let now = SystemTime::now();
        (windows.into_iter())
            .filter(|window| window.limits(model) && !(free && window.holds.is_some()))
            .filter(|window| window.resets_at.is_none_or(|at| at > now))
            .collect()
    }

    /// Whether the provider's model list prices the model at nothing.
    fn free(&self, provider: &Provider, model: &str) -> bool {
        let price = self.models.offer(provider, model).price;
        price.is_some_and(|price| price.free())
    }

    /// The provider's limit for the model that is used up, as last known: of several, the
    /// one that resets last, when the model answers again.
    pub(crate) fn used_up(&self, provider: &Arc<Provider>, model: &str) -> Option<Window> {
        (self.windows(provider, model).into_iter())
            .filter(|window| window.exhausted)
            .max_by_key(|window| (window.resets_at.is_none(), window.resets_at))
    }

    /// The provider's limits for the model, as consumers of the model see them.
    pub(crate) fn limits(&self, provider: &Arc<Provider>, model: &str) -> Vec<Limit> {
        let now = SystemTime::now();
        (self.windows(provider, model).into_iter())
            .map(|window| {
                let length =
                    (window.starts_at.zip(window.resets_at)).and_then(|(start, end)| end.duration_since(start).ok());
                let resets = window.resets_at.and_then(|at| at.duration_since(now).ok());
                Limit {
                    seconds: length.map(|length| length.as_secs()),
                    used: window.used,
                    used_up: window.exhausted,
                    resets_in: resets.map(seconds),
                    limit_usd: None,
                    left_usd: None,
                    chars_per_second: None,
                    window: window.name,
                }
            })
            .collect()
    }

    /// Notes that the provider refused a request: for want of credit or for too many
    /// requests, a limit may be used up, so the limits are fetched again at the next look.
    pub(crate) fn refused(&self, provider: &str, error: &slopfarm_downstream::Error) {
        if let (402 | 429, Some(limits)) = (error.status.as_u16(), self.limits.get(provider)) {
            limits.outdate();
        }
    }

    /// The limits of each provider that reports them, as last fetched, or whose credit
    /// slopfarm counts.
    pub(crate) fn latest(&self) -> impl Iterator<Item = (&Arc<Provider>, Vec<Window>)> {
        (self.providers.iter()).filter_map(|provider| {
            let limits = self.limits.get(&provider.name)?;
            let windows = limits.latest().value.and_then(|(_, windows)| windows);
            Some((provider, self.current(&provider.name, windows)?))
        })
    }

    /// The pace of each plan, as its windows were last fetched.
    pub(crate) fn paces(&self) -> impl Iterator<Item = (&Arc<str>, f64)> {
        let now = SystemTime::now();
        (self.latest()).filter_map(move |(provider, windows)| Some((&provider.name, pace(provider, &windows, now)?)))
    }

    /// The points of the windows that slopfarm's requests used, of each plan whose windows
    /// slopfarm sizes.
    pub(crate) fn points(&self) -> impl Iterator<Item = (&Arc<str>, Vec<PlanPoints>)> {
        (self.watched.iter()).map(|(provider, watched)| (provider, watched.points()))
    }

    /// Watches a request to a provider whose windows slopfarm sizes while the returned
    /// guard lives, which notes what the request cost. A USD at API price uses `share` of
    /// the plan.
    pub(crate) fn watch(&self, provider: &str, model: &str, share: f64) -> Option<Watching> {
        let watched = self.watched.get(provider)?.clone();
        watched.begin();
        Some(Watching {
            watched,
            model: model.to_owned(),
            share,
            usd: 0.0,
        })
    }

    /// The limits of every provider that reports them, waiting for those that have
    /// none yet.
    async fn all(&self) -> Vec<ProviderQuota> {
        let latest = join_all(self.providers.iter().filter_map(|provider| {
            let limits = self.limits.get(&provider.name)?;
            let fetch = || fetch(provider.clone());
            Some(async move { (provider, limits.wait(fetch, WAIT).await) })
        }))
        .await;
        let mut all = Vec::new();
        for (provider, latest) in latest {
            let value = latest
                .value
                .map(|(at, windows)| (at, self.current(&provider.name, windows)));
            let windows = match value {
                Some((_, None)) => continue,
                Some((at, Some(windows))) => Some((at, windows)),
                None if latest.error.is_none() => continue,
                None => None,
            };
            // Windows that say what they hold leave each model what its share of the plan
            // allows.
            let listed = || {
                self.models
                    .get(provider)
                    .value
                    .map(|(_, models)| models)
                    .unwrap_or_default()
            };
            let models = (windows.as_ref()).map_or_else(Vec::new, |(_, windows)| left(provider, windows, &listed()));
            all.push(ProviderQuota {
                provider: provider.name.to_string(),
                pace: (windows.as_ref()).and_then(|(_, windows)| pace(provider, windows, SystemTime::now())),
                windows,
                models,
                points: (self.watched.get(&provider.name)).map_or_else(Vec::new, |watched| watched.points()),
                learned: (provider.learned_share()).map(|share| (share, *lock(&provider.learned))),
                error: latest.error,
            });
        }
        all.sort_by(|a, b| a.provider.cmp(&b.provider));
        all
    }
}

/// Fetches the provider's limits.
async fn fetch(provider: Arc<Provider>) -> Fetch<Windows> {
    let value = read(&provider).await.map_err(|e| e.to_string());
    if let Err(error) = &value {
        tracing::warn!(%error, provider = &*provider.name, "cannot fetch the limits");
    }
    Fetch { value, next: CURRENT }
}

/// The provider's limits, with what each window holds of the plan's price.
async fn read(provider: &Provider) -> Result<Windows, slopfarm_upstream::Error> {
    provider.client.get().quota(provider.plan_price).await
}

/// The pace of the provider's plan as its windows stand `now`; `None` off a plan. A provider
/// is on a plan with `plan = true` or a `plan_price`, or where its windows hold part of a
/// plan's price, as OpenCode Go's do.
fn pace(provider: &Provider, windows: &[Window], now: SystemTime) -> Option<f64> {
    let plan = provider.plan || windows.iter().any(|window| window.holds.is_some());
    plan.then(|| cost::pace(windows, now))
}

/// What a provider's windows leave of each model whose share of the plan the model list
/// states, the dialect knows or slopfarm learns, at its API price: of the windows that
/// limit the model and say what they hold, the one that leaves the least.
fn left(provider: &Provider, windows: &[Window], models: &[Model]) -> Vec<ModelLeft> {
    let listed =
        (models.iter().map(|model| provider.dialect.offer(model))).map(|offer| (offer.model, offer.plan_share));
    let known = (provider.dialect.plan_shares().iter()).map(|(model, _)| ((*model).to_owned(), None));
    let mut left: Vec<_> = (listed.chain(known))
        .filter_map(|(model, listed)| {
            let share = provider.plan_share(&model, listed)?;
            let (usd, window) = (windows.iter())
                .filter(|window| window.limits(&model))
                .filter_map(|window| {
                    let unused = (1.0 - window.used).max(0.0);
                    Some((unused * window.holds? / share, &window.name))
                })
                .min_by(|(a, _), (b, _)| a.total_cmp(b))?;
            Some(ModelLeft {
                model,
                usd,
                window: window.clone(),
            })
        })
        .collect();
    left.sort_by(|a, b| a.model.cmp(&b.model));
    left.dedup_by(|a, b| a.model == b.model);
    left
}

/// A plan whose windows slopfarm sizes, watched around slopfarm's own requests: a period
/// in which requests run begins with a read of the windows and ends with another, and
/// their difference is compared with what the requests were expected to use, and learned
/// from where slopfarm learns the plan's share. Requests elsewhere with the same key
/// count only while slopfarm's requests run.
#[derive(Debug)]
struct Watched {
    provider: Arc<Provider>,
    watch: Mutex<Watch>,
    store: Store,
}

#[derive(Debug, Default)]
struct Watch {
    /// The requests under way.
    busy: usize,
    /// Goes up when a request ends, and when one begins while none runs, so that a read
    /// or a close that was due before no longer counts.
    version: u64,
    /// Whether a period is open: it closes [`BOOKED`] after its last request ended, unless
    /// another began.
    open: bool,
    /// The windows when the period began; `None` while unread, if the read failed, and if it
    /// came after a request had ended.
    before: Option<Vec<Window>>,
    /// What the period's requests used of the plan, in USD of the plan, and what they cost
    /// at API prices, by model.
    spent: BTreeMap<String, (f64, f64)>,
    /// The points seen and expected since slopfarm started, by window and model.
    points: BTreeMap<(String, String), (f64, f64)>,
}

/// A request under way to a provider whose windows slopfarm sizes.
#[derive(Debug)]
pub(crate) struct Watching {
    watched: Arc<Watched>,
    model: String,
    /// What a USD at API price uses of the plan.
    share: f64,
    /// What the request cost at API prices, in USD.
    pub(crate) usd: f64,
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.watched.end(&self.model, (self.usd * self.share, self.usd));
    }
}

impl Watched {
    fn begin(self: &Arc<Self>) {
        let mut watch = lock(&self.watch);
        watch.busy += 1;
        if watch.busy > 1 {
            return;
        }
        watch.version += 1;
        if watch.open {
            return;
        }
        watch.open = true;
        watch.before = None;
        watch.spent.clear();
        let (version, watched) = (watch.version, self.clone());
        spawn(async move {
            let before = read(&watched.provider).await.ok().flatten();
            let mut watch = lock(&watched.watch);
            if watch.version == version {
                watch.before = before;
            }
        });
    }

    fn end(self: &Arc<Self>, model: &str, (plan, usd): (f64, f64)) {
        let mut watch = lock(&self.watch);
        let spent = watch.spent.entry(model.to_owned()).or_default();
        *spent = (spent.0 + plan, spent.1 + usd);
        watch.busy -= 1;
        watch.version += 1;
        if watch.busy > 0 {
            return;
        }
        let (version, watched) = (watch.version, self.clone());
        spawn(async move {
            tokio::time::sleep(BOOKED).await;
            let (before, spent) = {
                let mut watch = lock(&watched.watch);
                if watch.version != version {
                    return;
                }
                watch.open = false;
                (watch.before.take(), std::mem::take(&mut watch.spent))
            };
            let Some(before) = before else { return };
            let Ok(Some(after)) = read(&watched.provider).await else {
                return;
            };
            let (points, (plan, usd)) = compare(&before, &after, &spent);
            {
                let mut watch = lock(&watched.watch);
                for (key, (seen, expected)) in points {
                    let total = watch.points.entry(key).or_default();
                    *total = (total.0 + seen, total.1 + expected);
                }
            }
            let provider = &watched.provider;
            if let Some(price) = provider.learning().filter(|_| usd > 0.0) {
                let learned = {
                    let mut learned = lock(&provider.learned);
                    (learned.months, learned.usd) = (learned.months + plan / price, learned.usd + usd);
                    *learned
                };
                if let Err(error) = watched.store.use_plan(&provider.name, learned).await {
                    tracing::warn!(%error, provider = &*provider.name, "cannot keep what the plan was used");
                }
            }
        });
    }

    fn points(&self) -> Vec<PlanPoints> {
        let watch = lock(&self.watch);
        (watch.points.iter())
            .filter(|(_, (seen, expected))| *seen > 0.0 || *expected > 0.0)
            .map(|((window, model), (seen, expected))| PlanPoints {
                window: window.clone(),
                model: model.clone(),
                seen: *seen,
                expected: *expected,
            })
            .collect()
    }
}

/// The points seen and expected, by window and model.
type Points = Vec<((String, String), (f64, f64))>;

/// The points that each window went down by between two reads, and those that the
/// requests that ran in between were expected to use: what they used of the plan as
/// budgets estimate it, by window and model. A window's points go to the models that it
/// limits, by what each was expected to use. A window that began anew in between, or that
/// none of them was expected to use, counts nothing. With them, what the windows went down
/// by in USD of the plan, and what the requests that they limit cost at API prices.
fn compare(before: &[Window], after: &[Window], spent: &BTreeMap<String, (f64, f64)>) -> (Points, (f64, f64)) {
    let (mut points, mut used) = (Vec::new(), (0.0, 0.0));
    for window in after {
        let earlier = before
            .iter()
            .find(|w| w.name == window.name && w.starts_at == window.starts_at);
        let (Some(earlier), Some(holds)) = (earlier, window.holds) else {
            continue;
        };
        let seen = ((window.used - earlier.used) * 100.0).round().max(0.0);
        let limited = || spent.iter().filter(|(model, _)| window.limits(model));
        let expected: Vec<_> = limited()
            .map(|(model, (plan, _))| (model, plan / holds * 100.0))
            .collect();
        let total: f64 = expected.iter().map(|(_, points)| points).sum();
        if total == 0.0 {
            continue;
        }
        used = (
            used.0 + seen / 100.0 * holds,
            used.1 + limited().map(|(_, (_, usd))| usd).sum::<f64>(),
        );
        for (model, expected) in expected {
            points.push((
                (window.name.clone(), model.clone()),
                (seen * (expected / total), expected),
            ));
        }
    }
    (points, used)
}

impl Store {
    /// Keeps what a plan whose share slopfarm learns was used, in place of what it kept before.
    async fn use_plan(&self, provider: &str, used: Learned) -> Result<(), turso::Error> {
        let sql = "INSERT OR REPLACE INTO plan_use (provider, months, usd) VALUES (?1, ?2, ?3)";
        self.connect()?.execute(sql, (provider, used.months, used.usd)).await?;
        Ok(())
    }

    /// What the plans whose shares slopfarm learns were used, by provider.
    async fn plan_use(&self) -> Result<HashMap<String, Learned>, turso::Error> {
        let used = |row: &turso::Row| {
            let (months, usd) = (row.get(1)?, row.get(2)?);
            Ok((row.get(0)?, Learned { months, usd }))
        };
        let sql = "SELECT provider, months, usd FROM plan_use";
        Ok(all(&self.connect()?, sql, (), used).await?.into_iter().collect())
    }
}

/// Runs a task in the background, if a runtime runs.
fn spawn(task: impl Future<Output = ()> + Send + 'static) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(task);
    }
}

/// The usage limits that the providers report, and the targets that failed
/// recently, for the dashboard.
#[derive(Debug, Clone)]
pub struct Limits {
    quotas: Arc<Quotas>,
    cooldowns: Arc<Cooldowns>,
}

impl Limits {
    pub(crate) fn new(quotas: Arc<Quotas>, cooldowns: Arc<Cooldowns>) -> Self {
        Self { quotas, cooldowns }
    }

    /// The targets that cool down after failing.
    pub fn cooldowns(&self) -> Vec<Cooldown> {
        self.cooldowns.current(SystemTime::now())
    }

    /// The limits of every provider that reports them, or whose credit slopfarm counts,
    /// waiting up to 10 seconds for those that have none yet; fetches them again in the
    /// background where they are older than a minute.
    pub async fn status(&self) -> Vec<ProviderQuota> {
        self.quotas.all().await
    }
}
