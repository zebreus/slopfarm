//! The usage limits that providers report for their keys. The gateway skips a provider
//! whose limit for a model is used up, and the dashboard shows the limits. They are
//! fetched again once they are a minute old, and after a provider refused a request.
//! Pricing learns from them what the windows of a plan hold, where the provider
//! publishes no allowance.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use slopfarm_upstream::{Quota, Window};

use crate::cache::{Cache, Fetch};
use crate::cooldown::{Cooldown, Cooldowns};
use crate::gateway::Provider;
use crate::pricing::Prices;

/// How long fetched limits count as current.
const CURRENT: Duration = Duration::from_secs(60);
/// How long the dashboard waits for the first limits of a provider.
const WAIT: Duration = Duration::from_secs(10);

/// The latest limits of each provider, by name, and the prices that learn from them.
#[derive(Debug)]
pub(crate) struct Quotas {
    /// The limits of each provider; `None` where the provider reports none.
    limits: HashMap<Arc<str>, Arc<Cache<Option<Quota>>>>,
    prices: Prices,
}

/// What a provider reports about the usage limits of its key.
#[derive(Debug, Clone)]
pub struct ProviderQuota {
    pub provider: String,
    /// The limits as the provider reported them last, and when; `None` before a fetch
    /// succeeded.
    pub quota: Option<(SystemTime, Quota)>,
    /// Why the latest fetch failed, if it did.
    pub error: Option<String>,
}

impl Quotas {
    pub(crate) fn new<'a>(providers: impl Iterator<Item = &'a Arc<Provider>>, prices: Prices) -> Self {
        Self {
            limits: providers
                .map(|p| (p.name.clone(), Cache::new(None, UNIX_EPOCH)))
                .collect(),
            prices,
        }
    }

    /// The provider's limit for the model that is used up, as last known. Fetches the
    /// limits in the background when they are not current.
    pub(crate) fn used_up(&self, provider: &Arc<Provider>, model: &str) -> Option<Window> {
        let limits = self.limits.get(&provider.name)?;
        let (_, quota) = limits.get(|_| fetch(provider.clone(), self.prices.clone())).value?;
        let now = SystemTime::now();
        let current = |window: &Window| window.resets_at.is_none_or(|at| at > now);
        (quota?.windows.into_iter()).find(|window| window.exhausted && window.limits(model) && current(window))
    }

    /// Fetches the provider's limits again at the next look, such as after it refused
    /// a request.
    pub(crate) fn outdate(&self, provider: &str) {
        if let Some(limits) = self.limits.get(provider) {
            limits.outdate();
        }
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
            let quota = match latest.value {
                Some((_, None)) => continue,
                Some((at, Some(mut quota))) => {
                    // Where the provider publishes no allowance, what the windows leave of
                    // each model comes from what slopfarm learned they hold.
                    if quota.models.is_empty() {
                        quota.models = self.prices.left(provider, &quota.windows);
                    }
                    Some((at, quota))
                }
                None if latest.error.is_none() => continue,
                None => None,
            };
            all.push(ProviderQuota {
                provider: provider.name.to_string(),
                quota,
                error: latest.error,
            });
        }
        all.sort_by(|a, b| a.provider.cmp(&b.provider));
        all
    }
}

/// Fetches the provider's limits, and learns from them what the windows of its plan hold
/// while what slopfarm spent in them is as current as they are.
async fn fetch(provider: Arc<Provider>, prices: Prices) -> Fetch<Option<Quota>> {
    let quota = provider.client.get().quota().await.map_err(|e| e.to_string());
    if let Ok(Some(quota)) = &quota {
        prices.learn(&provider, &quota.windows).await;
    }
    Fetch {
        value: quota,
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
