//! Targets that failed recently. A provider's model that failed in a way the next
//! request would likely repeat, such as a rate limit, a model that is gone or an
//! outage, cools down: aliases skip it until the provider's `Retry-After`, else for 10
//! minutes, twice as long with each failure in a row. Nothing counts for longer than 3
//! hours, since things change upstream, and an answer ends the cooldown.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

/// How long a target cools down after a failure when the provider does not say.
const FIRST: Duration = Duration::from_secs(10 * 60);
/// The longest cooldown, and how long failures in a row are remembered after one.
const LONGEST: Duration = Duration::from_secs(3 * 60 * 60);

/// The targets that failed recently, by `<provider>/<model>`.
#[derive(Debug, Default)]
pub(crate) struct Cooldowns(Mutex<HashMap<String, Cooldown>>);

/// A target that failed recently.
#[derive(Debug, Clone, PartialEq)]
pub struct Cooldown {
    /// The `<provider>/<model>`.
    pub target: String,
    /// Until when aliases skip it.
    pub until: SystemTime,
    /// How often it failed in a row.
    pub failures: u32,
    /// What the provider answered last.
    pub reason: String,
}

impl Cooldowns {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Cooldown>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The target's cooldown, if it lasts.
    pub(crate) fn of(&self, target: &str, now: SystemTime) -> Option<Cooldown> {
        self.lock().get(target).filter(|c| c.until > now).cloned()
    }

    /// Notes that a target failed; `wait` is how long the provider asked to wait.
    pub(crate) fn failed(&self, target: &str, wait: Option<Duration>, reason: String, now: SystemTime) {
        let mut cooldowns = self.lock();
        cooldowns.retain(|_, c| now < c.until + LONGEST);
        let failures = cooldowns.get(target).map_or(0, |c| c.failures) + 1;
        let doubled = FIRST.saturating_mul(1 << (failures - 1).min(16));
        let cooldown = Cooldown {
            target: target.to_owned(),
            until: now + wait.unwrap_or(doubled).min(LONGEST),
            failures,
            reason,
        };
        cooldowns.insert(target.to_owned(), cooldown);
    }

    /// Notes that a target answered, which ends its cooldown.
    pub(crate) fn answered(&self, target: &str) {
        self.lock().remove(target);
    }

    /// The cooldowns that last, by target.
    pub(crate) fn current(&self, now: SystemTime) -> Vec<Cooldown> {
        let mut current: Vec<_> = self.lock().values().filter(|c| c.until > now).cloned().collect();
        current.sort_by(|a, b| a.target.cmp(&b.target));
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_in_a_row_cool_down_longer_up_to_three_hours() {
        let cooldowns = Cooldowns::default();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let minutes = |m: u64| Duration::from_secs(m * 60);
        let lasts = |now| cooldowns.of("p/m", now).map(|c| c.until.duration_since(now).unwrap());

        cooldowns.failed("p/m", None, "503".into(), t0);
        assert_eq!(lasts(t0), Some(minutes(10)));
        assert_eq!(lasts(t0 + minutes(10)), None, "over");
        let t1 = t0 + minutes(10);
        cooldowns.failed("p/m", None, "503".into(), t1);
        assert_eq!(lasts(t1), Some(minutes(20)), "the second failure in a row");
        cooldowns.failed("p/m", Some(minutes(2)), "429".into(), t1);
        assert_eq!(lasts(t1), Some(minutes(2)), "as the provider asks");
        cooldowns.failed("p/m", Some(minutes(600)), "429".into(), t1);
        assert_eq!(lasts(t1), Some(minutes(180)), "never longer than 3 hours");
        for _ in 0..40 {
            cooldowns.failed("p/m", None, "503".into(), t1);
        }
        assert_eq!(lasts(t1), Some(minutes(180)));

        cooldowns.answered("p/m");
        assert_eq!(lasts(t1), None, "an answer ends it");
        cooldowns.failed("p/m", None, "503".into(), t1);
        assert_eq!(lasts(t1), Some(minutes(10)), "and its failures");

        let later = t1 + minutes(10) + minutes(180);
        cooldowns.failed("other/m", None, "503".into(), later);
        cooldowns.failed("p/m", None, "503".into(), later);
        assert_eq!(lasts(later), Some(minutes(10)), "old failures are forgotten");
        assert_eq!(cooldowns.current(later).len(), 2);
    }
}
