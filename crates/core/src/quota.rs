//! The usage limits that providers report for their keys. The gateway skips a provider
//! whose limit for a model is used up, and the dashboard shows the limits. They are
//! fetched again once they are a minute old, and after a provider refused a request.
//! Where a plan publishes no allowance, such as MiniMax's, slopfarm sizes its windows from
//! the plan's price, and reads them before and after its own requests, to compare the
//! points that the requests used with those that the models' shares of the plan expect.
//! Where a provider reports what each search costs but not what is left of its credit,
//! such as Exa, slopfarm counts what it spent this month, also across restarts.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use slopfarm_downstream::Limit;
use slopfarm_types::Model;
use slopfarm_upstream::{Dialect, Window};

use crate::cache::{Cache, Fetch};
use crate::cooldown::{Cooldown, Cooldowns};
use crate::gateway::Provider;
use crate::journal::Store;
use crate::lists::Lists;
use crate::lock;
use crate::pricing::plan_share;

/// How long fetched limits count as current.
const CURRENT: Duration = Duration::from_secs(60);
/// How long the start and the dashboard wait for the first limits of a provider.
const WAIT: Duration = Duration::from_secs(10);
/// How long after a request its provider's windows show it: MiniMax took 0.2 s (seen
/// live on 2026-12-09).
const BOOKED: Duration = Duration::from_millis(500);

/// The latest limits of each provider, by name, the model lists that state the models'
/// shares of a plan, and the plans whose windows slopfarm sizes, watched.
#[derive(Debug)]
pub(crate) struct Quotas {
    limits: HashMap<Arc<str>, Arc<Cache<Windows>>>,
    models: Arc<Lists<Vec<Model>>>,
    watched: HashMap<Arc<str>, Arc<Watched>>,
    /// What slopfarm spent with each provider this month, for the credits that it counts.
    spent: HashMap<Arc<str>, Spent>,
}

/// What slopfarm spent with a provider in a calendar month, by the costs that its searches
/// reported, for the credit that the provider grants each month where it reports none.
#[derive(Debug)]
struct Spent {
    dialect: Dialect,
    /// When the month began, and what was spent since.
    month: Mutex<(SystemTime, f64)>,
}

impl Spent {
    fn add(&self, at: SystemTime, usd: f64) {
        let mut month = lock(&self.month);
        if month.0 != start_of_month(at) {
            *month = (start_of_month(at), 0.0);
        }
        month.1 += usd;
    }

    /// The window of the provider's credit, with what was spent of it this month.
    fn credit(&self, now: SystemTime) -> Option<Window> {
        let (month, usd) = *lock(&self.month);
        let spent = if month == start_of_month(now) { usd } else { 0.0 };
        self.dialect.credit(spent, now)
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
    pub(crate) fn new<'a>(providers: impl Iterator<Item = &'a Arc<Provider>>, models: Arc<Lists<Vec<Model>>>) -> Self {
        let (mut limits, mut watched, mut spent) = (HashMap::new(), HashMap::new(), HashMap::new());
        for provider in providers {
            limits.insert(provider.name.clone(), Cache::new(None, UNIX_EPOCH));
            let month = Mutex::new((UNIX_EPOCH, 0.0));
            spent.insert(
                provider.name.clone(),
                Spent {
                    dialect: provider.dialect,
                    month,
                },
            );
            if provider.plan_price.is_some() && !provider.dialect.plan_shares().is_empty() {
                let watch = Mutex::default();
                watched.insert(
                    provider.name.clone(),
                    Arc::new(Watched {
                        provider: provider.clone(),
                        watch,
                    }),
                );
            }
        }
        Self {
            limits,
            models,
            watched,
            spent,
        }
    }

    /// Counts what the providers' searches cost this month, as the journal holds it.
    pub(crate) async fn load(&self, store: &Store) -> Result<(), turso::Error> {
        let now = SystemTime::now();
        for (provider, usd) in store.search_costs(start_of_month(now)).await? {
            self.spend(&provider, now, usd);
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
            limits.wait(|_| fetch(provider.clone()), WAIT).await;
        }
    }

    /// The provider's limits for the model that have not reset since they were last
    /// fetched. Fetches them in the background when they are not current. A window that
    /// holds part of what a plan costs is spent at the models' list prices, so it does not
    /// limit a model that the provider's list prices at nothing: OpenCode Go serves its
    /// free models past its limits.
    fn windows(&self, provider: &Arc<Provider>, model: &str) -> Vec<Window> {
        let latest = (self.limits.get(&provider.name)).and_then(|limits| limits.get(|_| fetch(provider.clone())).value);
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
        let listed = self.models.get(provider).value;
        (listed.iter().flat_map(|(_, models)| models.iter()))
            .find(|listed| listed.id == model)
            .and_then(|listed| provider.dialect.offer(listed).price)
            .is_some_and(|price| price.input == 0.0 && price.output == 0.0)
    }

    /// The provider's limit for the model that is used up, as last known: of several, the
    /// one that resets last, when the model answers again.
    pub(crate) fn used_up(&self, provider: &Arc<Provider>, model: &str) -> Option<Window> {
        (self.windows(provider, model).into_iter())
            .filter(|window| window.exhausted)
            .max_by_key(|window| (window.resets_at.is_none(), window.resets_at))
    }

    /// When the first of the provider's limits for the model resets, as last known.
    pub(crate) fn resets(&self, provider: &Arc<Provider>, model: &str) -> Option<SystemTime> {
        (self.windows(provider, model).iter())
            .filter_map(|window| window.resets_at)
            .min()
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
                    resets_in: resets.map(|wait| wait.as_secs_f64().ceil() as u64),
                    limit_usd: None,
                    left_usd: None,
                    chars_per_second: None,
                    window: window.name,
                }
            })
            .collect()
    }

    /// Fetches the provider's limits again at the next look, such as after it refused
    /// a request.
    pub(crate) fn outdate(&self, provider: &str) {
        if let Some(limits) = self.limits.get(provider) {
            limits.outdate();
        }
    }

    /// The limits of each provider that reports them, as last fetched, or whose credit
    /// slopfarm counts.
    pub(crate) fn latest(&self) -> impl Iterator<Item = (&Arc<str>, Vec<Window>)> {
        (self.limits.iter()).filter_map(|(provider, limits)| {
            let windows = limits.latest().value.and_then(|(_, windows)| windows);
            Some((provider, self.current(provider, windows)?))
        })
    }

    /// The points of the windows that slopfarm's requests used, of each plan whose windows
    /// slopfarm sizes.
    pub(crate) fn points(&self) -> impl Iterator<Item = (&Arc<str>, Vec<PlanPoints>)> {
        (self.watched.iter()).map(|(provider, watched)| (provider, watched.points()))
    }

    /// Watches a request to a provider whose windows slopfarm sizes while the returned
    /// guard lives, which notes what the request cost.
    pub(crate) fn watch(&self, provider: &str, model: &str) -> Option<Watching> {
        let watched = self.watched.get(provider)?.clone();
        watched.begin();
        Some(Watching {
            watched,
            model: model.to_owned(),
            usd: 0.0,
        })
    }

    /// The limits of every provider that reports them, waiting for those that have
    /// none yet.
    async fn all(&self, providers: &[Arc<Provider>]) -> Vec<ProviderQuota> {
        let latest = join_all(providers.iter().filter_map(|provider| {
            let limits = self.limits.get(&provider.name)?;
            let fetch = |_| fetch(provider.clone());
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
            // Windows that say what they hold leave each model what its share of the plan,
            // as the model list states it, allows.
            let mut models = Vec::new();
            if let Some((_, windows)) = &windows {
                let stated = windows.iter().any(|window| window.holds.is_some());
                let listed = match stated {
                    true => self.models.get(provider).value.map(|(_, models)| models),
                    false => None,
                };
                models = left(provider, windows, &listed.unwrap_or_default());
            }
            all.push(ProviderQuota {
                provider: provider.name.to_string(),
                windows,
                models,
                points: (self.watched.get(&provider.name)).map_or_else(Vec::new, |watched| watched.points()),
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

/// When the calendar month of `at` began, in UTC, when a credit of each month is whole again.
fn start_of_month(at: SystemTime) -> SystemTime {
    use chrono::Datelike;
    let day = chrono::DateTime::<chrono::Utc>::from(at).date_naive();
    let first = day.with_day(1).and_then(|first| first.and_hms_opt(0, 0, 0));
    first.map_or(UNIX_EPOCH, |first| first.and_utc().into())
}

/// What a provider's windows leave of each model whose share of the plan the model list
/// states or the dialect knows, at its API price: of the windows that limit the model and
/// say what they hold, the one that leaves the least.
fn left(provider: &Provider, windows: &[Window], models: &[Model]) -> Vec<ModelLeft> {
    let listed = models.iter().filter_map(|model| {
        let offer = provider.dialect.offer(model);
        Some((offer.model, offer.plan_share?))
    });
    let known = (provider.dialect.plan_shares().iter()).map(|(model, share)| ((*model).to_owned(), *share));
    let mut left: Vec<_> = (listed.chain(known))
        .filter_map(|(model, share)| {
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
    left
}

/// A plan whose windows slopfarm sizes, watched around slopfarm's own requests: a period
/// in which requests run begins with a read of the windows and ends with another, and
/// their difference is compared with what the requests were expected to use. Requests
/// elsewhere with the same key count only while slopfarm's requests run.
#[derive(Debug)]
struct Watched {
    provider: Arc<Provider>,
    watch: Mutex<Watch>,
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
    /// What the period's requests cost at API prices, by model.
    spent: BTreeMap<String, f64>,
    /// The points seen and expected since slopfarm started, by window and model.
    points: BTreeMap<(String, String), (f64, f64)>,
}

/// A request under way to a provider whose windows slopfarm sizes.
#[derive(Debug)]
pub(crate) struct Watching {
    watched: Arc<Watched>,
    model: String,
    /// What the request cost at API prices.
    pub(crate) usd: f64,
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.watched.end(&self.model, self.usd);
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

    fn end(self: &Arc<Self>, model: &str, usd: f64) {
        let mut watch = lock(&self.watch);
        *watch.spent.entry(model.to_owned()).or_default() += usd;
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
            let points = compare(&watched.provider, &before, &after, &spent);
            let mut watch = lock(&watched.watch);
            for (key, (seen, expected)) in points {
                let total = watch.points.entry(key).or_default();
                *total = (total.0 + seen, total.1 + expected);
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

/// The points that each window went down by between two reads, and those that the
/// requests that ran in between were expected to use: what they cost at API prices, at
/// their models' shares of the plan as budgets count them, by window and model. A window's
/// points go to the models that it limits, by what each was expected to use. A window that
/// began anew in between, or that none of them was expected to use, counts nothing.
fn compare(
    provider: &Provider,
    before: &[Window],
    after: &[Window],
    spent: &BTreeMap<String, f64>,
) -> Vec<((String, String), (f64, f64))> {
    let mut points = Vec::new();
    for window in after {
        let earlier = before
            .iter()
            .find(|w| w.name == window.name && w.starts_at == window.starts_at);
        let (Some(earlier), Some(holds)) = (earlier, window.holds) else {
            continue;
        };
        let seen = ((window.used - earlier.used) * 100.0).round().max(0.0);
        let expected: Vec<_> = (spent.iter())
            .filter(|(model, _)| window.limits(model))
            .map(|(model, usd)| (model, usd * plan_share(provider, model).unwrap_or(1.0) / holds * 100.0))
            .collect();
        let total: f64 = expected.iter().map(|(_, points)| points).sum();
        if total == 0.0 {
            continue;
        }
        for (model, expected) in expected {
            points.push((
                (window.name.clone(), model.clone()),
                (seen * (expected / total), expected),
            ));
        }
    }
    points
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
    providers: Vec<Arc<Provider>>,
}

impl Limits {
    pub(crate) fn new(quotas: Arc<Quotas>, cooldowns: Arc<Cooldowns>, providers: Vec<Arc<Provider>>) -> Self {
        Self {
            quotas,
            cooldowns,
            providers,
        }
    }

    /// The targets that cool down after failing.
    pub fn cooldowns(&self) -> Vec<Cooldown> {
        self.cooldowns.current(SystemTime::now())
    }

    /// The limits of every provider that reports them, or whose credit slopfarm counts;
    /// fetches them in the background where they are older than a minute.
    pub async fn status(&self) -> Vec<ProviderQuota> {
        self.quotas.all(&self.providers).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_month_begins_on_its_first_day_in_utc() {
        let at = |secs| UNIX_EPOCH + Duration::from_secs(secs);
        // 2026-12-10 05:00 and 2026-12-01 00:00 UTC.
        assert_eq!(start_of_month(at(1_796_878_800)), at(1_796_083_200));
        assert_eq!(start_of_month(at(1_796_083_200)), at(1_796_083_200));
        assert_eq!(start_of_month(at(1_796_083_199)), at(1_793_491_200), "2026-11-01");
    }
}
