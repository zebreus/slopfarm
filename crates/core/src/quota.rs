//! The usage limits that providers report for their keys. The gateway skips a provider
//! whose limit for a model is used up, and the dashboard shows the limits. They are
//! fetched again once they are a minute old, and after a provider refused a request.
//! Pricing learns from them what the windows of a plan hold, where the provider
//! publishes no allowance.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures_util::future::join_all;
use slopfarm_upstream::{Quota, Window};

use crate::cooldown::{Cooldown, Cooldowns};
use crate::gateway::Provider;
use crate::lock;
use crate::pricing::Prices;

/// How long fetched limits count as current.
const CURRENT: Duration = Duration::from_secs(60);
/// How long fetching the limits may take.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The latest limits of each provider, by name, and the prices that learn from them.
#[derive(Debug)]
pub(crate) struct Quotas {
    known: Mutex<HashMap<Arc<str>, Known>>,
    prices: Prices,
}

#[derive(Debug, Default)]
struct Known {
    /// The latest answer and when it came: the limits, `None` if the provider reports
    /// none, or why they could not be read.
    latest: Option<(SystemTime, Result<Option<Quota>, String>)>,
    /// Whether the limits are fetched again at the next look.
    outdated: bool,
    fetching: bool,
}

impl Known {
    /// Marks the limits as being fetched if they need to be. A refusal during the fetch
    /// outdates its answer.
    fn begin_fetch(&mut self, now: SystemTime) -> bool {
        let old = self
            .latest
            .as_ref()
            .is_none_or(|(at, _)| now.duration_since(*at).unwrap_or_default() >= CURRENT);
        let fetch = !self.fetching && (self.outdated || old);
        self.fetching |= fetch;
        self.outdated &= !fetch;
        fetch
    }
}

/// What a provider reports about the usage limits of its key.
#[derive(Debug, Clone)]
pub struct ProviderQuota {
    pub provider: String,
    /// When the provider reported it.
    pub at: SystemTime,
    /// The limits, or why they could not be read.
    pub quota: Result<Quota, String>,
}

impl Quotas {
    pub(crate) fn new(prices: Prices) -> Self {
        Self {
            known: Mutex::default(),
            prices,
        }
    }

    /// The provider's limit for the model that is used up, as last known. Fetches the
    /// limits in the background when they are not current.
    pub(crate) fn used_up(self: &Arc<Self>, provider: &Arc<Provider>, model: &str) -> Option<Window> {
        let now = SystemTime::now();
        let mut known = lock(&self.known);
        let entry = known.entry(provider.name.clone()).or_default();
        if entry.begin_fetch(now) {
            let (quotas, provider) = (Arc::clone(self), Arc::clone(provider));
            tokio::spawn(async move { quotas.refresh(&provider).await });
        }
        let Some((_, Ok(Some(quota)))) = &entry.latest else {
            return None;
        };
        let current = |window: &&Window| window.resets_at.is_none_or(|at| at > now);
        quota
            .windows
            .iter()
            .find(|window| window.exhausted && window.limits(model) && current(window))
            .cloned()
    }

    /// Fetches the provider's limits again at the next look, such as after it refused
    /// a request.
    pub(crate) fn outdate(&self, provider: &str) {
        if let Some(entry) = lock(&self.known).get_mut(provider) {
            entry.outdated = true;
        }
    }

    /// Fetches the provider's limits, and learns from them what the windows of its plan
    /// hold while what slopfarm spent in them is as current as they are.
    async fn refresh(&self, provider: &Provider) {
        let latest = fetch(provider).await;
        if let Ok(Some(quota)) = &latest {
            self.prices.learn(provider, &quota.windows).await;
        }
        let mut known = lock(&self.known);
        let entry = known.entry(provider.name.clone()).or_default();
        entry.latest = Some((SystemTime::now(), latest));
        entry.fetching = false;
    }

    /// The limits of every provider that reports them, fetched first where they are
    /// not current.
    async fn all(&self, providers: &[Arc<Provider>]) -> Vec<ProviderQuota> {
        let now = SystemTime::now();
        let stale: Vec<_> = {
            let mut known = lock(&self.known);
            providers
                .iter()
                .filter(|p| known.entry(p.name.clone()).or_default().begin_fetch(now))
                .collect()
        };
        join_all(stale.iter().map(|provider| self.refresh(provider))).await;
        let latest = |provider: &Provider| {
            let known = lock(&self.known);
            let (at, latest) = known.get(&provider.name)?.latest.as_ref()?;
            Some((*at, latest.clone().transpose()?))
        };
        let mut all = Vec::new();
        for provider in providers {
            let Some((at, mut quota)) = latest(provider) else {
                continue;
            };
            // Where the provider publishes no allowance, what the windows leave of each
            // model comes from what slopfarm learned they hold.
            if let Ok(quota) = &mut quota
                && quota.models.is_empty()
            {
                quota.models = self.prices.left(provider, &quota.windows);
            }
            all.push(ProviderQuota {
                provider: provider.name.to_string(),
                at,
                quota,
            });
        }
        all.sort_by(|a, b| a.provider.cmp(&b.provider));
        all
    }
}

async fn fetch(provider: &Provider) -> Result<Option<Quota>, String> {
    match tokio::time::timeout(TIMEOUT, provider.client.get().quota()).await {
        Ok(quota) => quota.map_err(|e| e.to_string()),
        Err(_) => Err("the provider did not answer in time".into()),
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

    /// The limits of every provider that reports them, fetched first where they are
    /// older than a minute.
    pub async fn status(&self) -> Vec<ProviderQuota> {
        self.quotas.all(&self.providers).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_during_a_fetch_fetches_again() {
        let mut known = Known::default();
        let now = SystemTime::now();
        known.latest = Some((now, Ok(None)));
        assert!(!known.begin_fetch(now), "current");
        known.outdated = true;
        assert!(known.begin_fetch(now));
        known.outdated = true;
        (known.latest, known.fetching) = (Some((now, Ok(None))), false);
        assert!(known.begin_fetch(now), "refused after the fetch began");
    }
}
