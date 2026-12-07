//! The usage limits that providers report for their keys. The gateway skips a provider
//! whose limit for a model is used up, and the dashboard shows the limits. They are
//! fetched again once they are a minute old, and after a provider refused a request.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use futures_util::future::join_all;
use slopfarm_upstream::{Quota, Window};

use crate::cooldown::{Cooldown, Cooldowns};
use crate::gateway::Provider;

/// How long fetched limits count as current.
const CURRENT: Duration = Duration::from_secs(60);
/// How long fetching the limits may take.
const TIMEOUT: Duration = Duration::from_secs(10);

/// The latest limits of each provider, by name.
#[derive(Debug, Default)]
pub(crate) struct Quotas(Mutex<HashMap<Arc<str>, Known>>);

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
    fn lock(&self) -> MutexGuard<'_, HashMap<Arc<str>, Known>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The provider's limit for the model that is used up, as last known. Fetches the
    /// limits in the background when they are not current.
    pub(crate) fn used_up(self: &Arc<Self>, provider: &Arc<Provider>, model: &str) -> Option<Window> {
        let now = SystemTime::now();
        let mut known = self.lock();
        let entry = known.entry(provider.name.clone()).or_default();
        if entry.begin_fetch(now) {
            let (quotas, provider) = (Arc::clone(self), Arc::clone(provider));
            tokio::spawn(async move {
                let latest = fetch(&provider).await;
                quotas.store(&provider.name, latest);
            });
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
        if let Some(entry) = self.lock().get_mut(provider) {
            entry.outdated = true;
        }
    }

    fn store(&self, provider: &Arc<str>, latest: Result<Option<Quota>, String>) {
        let mut known = self.lock();
        let entry = known.entry(provider.clone()).or_default();
        entry.latest = Some((SystemTime::now(), latest));
        entry.fetching = false;
    }

    /// The limits of every provider that reports them, fetched first where they are
    /// not current.
    async fn all(&self, providers: &[Arc<Provider>]) -> Vec<ProviderQuota> {
        let now = SystemTime::now();
        let stale: Vec<_> = {
            let mut known = self.lock();
            providers
                .iter()
                .filter(|p| known.entry(p.name.clone()).or_default().begin_fetch(now))
                .collect()
        };
        for (provider, latest) in join_all(stale.iter().map(|p| async move { (p, fetch(p).await) })).await {
            self.store(&provider.name, latest);
        }
        let known = self.lock();
        let mut all: Vec<_> = known
            .iter()
            .filter_map(|(provider, entry)| {
                let (at, latest) = entry.latest.as_ref()?;
                let quota = latest.clone().transpose()?;
                Some(ProviderQuota {
                    provider: provider.to_string(),
                    at: *at,
                    quota,
                })
            })
            .collect();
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
        let quotas = Quotas::default();
        let name: Arc<str> = "p".into();
        let begin = || quotas.lock().get_mut(&name).unwrap().begin_fetch(SystemTime::now());
        quotas.store(&name, Ok(None));
        assert!(!begin(), "current");
        quotas.outdate(&name);
        assert!(begin());
        quotas.outdate(&name);
        quotas.store(&name, Ok(None));
        assert!(begin(), "refused after the fetch began");
    }
}
