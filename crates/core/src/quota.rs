//! The usage limits that providers report for their keys. The gateway skips a provider
//! whose limit for a model is used up, and the dashboard shows the limits. They are
//! fetched again once they are a minute old, and after a provider refused a request.
//! Pricing learns from them what the windows of a plan hold, where the provider
//! publishes no allowance.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use slopfarm_types::Model;
use slopfarm_upstream::Window;

use crate::cache::{Cache, Fetch};
use crate::cooldown::{Cooldown, Cooldowns};
use crate::gateway::Provider;
use crate::lists::Lists;
use crate::pricing::Prices;

/// How long fetched limits count as current.
const CURRENT: Duration = Duration::from_secs(60);
/// How long the dashboard waits for the first limits of a provider.
const WAIT: Duration = Duration::from_secs(10);

/// The latest limits of each provider, by name, the prices that learn from them, and the
/// model lists that state the models' shares of a plan.
#[derive(Debug)]
pub(crate) struct Quotas {
    limits: HashMap<Arc<str>, Arc<Cache<Windows>>>,
    prices: Prices,
    models: Arc<Lists<Vec<Model>>>,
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
    /// Why the latest fetch failed, if it did.
    pub error: Option<String>,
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
    pub(crate) fn new<'a>(
        providers: impl Iterator<Item = &'a Arc<Provider>>,
        prices: Prices,
        models: Arc<Lists<Vec<Model>>>,
    ) -> Self {
        Self {
            limits: providers
                .map(|p| (p.name.clone(), Cache::new(None, UNIX_EPOCH)))
                .collect(),
            prices,
            models,
        }
    }

    /// The provider's limit for the model that is used up, as last known. Fetches the
    /// limits in the background when they are not current.
    pub(crate) fn used_up(&self, provider: &Arc<Provider>, model: &str) -> Option<Window> {
        let limits = self.limits.get(&provider.name)?;
        let (_, windows) = limits.get(|_| fetch(provider.clone(), self.prices.clone())).value?;
        let now = SystemTime::now();
        let current = |window: &Window| window.resets_at.is_none_or(|at| at > now);
        (windows?.into_iter()).find(|window| window.exhausted && window.limits(model) && current(window))
    }

    /// Fetches the provider's limits again at the next look, such as after it refused
    /// a request.
    pub(crate) fn outdate(&self, provider: &str) {
        if let Some(limits) = self.limits.get(provider) {
            limits.outdate();
        }
    }

    /// The limits of each provider that reports them, as last fetched.
    pub(crate) fn latest(&self) -> impl Iterator<Item = (&Arc<str>, Vec<Window>)> {
        (self.limits.iter()).filter_map(|(provider, limits)| Some((provider, limits.latest().value?.1?)))
    }

    /// The limits of every provider that reports them, waiting for those that have
    /// none yet.
    async fn all(&self, providers: &[Arc<Provider>]) -> Vec<ProviderQuota> {
        let latest = join_all(providers.iter().filter_map(|provider| {
            let limits = self.limits.get(&provider.name)?;
            let fetch = |_| fetch(provider.clone(), self.prices.clone());
            Some(async move { (provider, limits.wait(fetch, WAIT).await) })
        }))
        .await;
        let mut all = Vec::new();
        for (provider, latest) in latest {
            let windows = match latest.value {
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
                    true => self.models.get(provider).await.value.map(|(_, models)| models),
                    false => None,
                };
                models = self.prices.left(provider, windows, &listed.unwrap_or_default());
            }
            all.push(ProviderQuota {
                provider: provider.name.to_string(),
                windows,
                models,
                error: latest.error,
            });
        }
        all.sort_by(|a, b| a.provider.cmp(&b.provider));
        all
    }
}

/// Fetches the provider's limits, and learns from them what the windows of its plan hold
/// while what slopfarm spent in them is as current as they are.
async fn fetch(provider: Arc<Provider>, prices: Prices) -> Fetch<Windows> {
    let windows = provider.client.get().quota().await.map_err(|e| e.to_string());
    if let Ok(Some(windows)) = &windows {
        prices.learn(&provider, windows).await;
    }
    Fetch {
        value: windows,
        next: CURRENT,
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

    /// The limits of every provider that reports them; fetches them in the background
    /// where they are older than a minute.
    pub async fn status(&self) -> Vec<ProviderQuota> {
        self.quotas.all(&self.providers).await
    }
}
