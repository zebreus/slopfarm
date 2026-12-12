//! Targets that failed recently. A provider's model that failed in a way the next
//! request would likely repeat, such as a rate limit, a model that is gone or an
//! outage, cools down until the provider's `Retry-After`, else for 10 minutes, twice as
//! long with each failure in a row. Aliases, the routing models and web search skip it
//! meanwhile, except the one of their targets that cools down soonest, which they try
//! last. Nothing
//! counts for longer than 3 hours, since things change upstream, and an answer ends the
//! cooldown. A stream counts when it ends, so one that fails midway cools its
//! target down too. A timeout cools its target down only when it fails again: it may
//! have been slow once, and likely holds the prompt in its cache.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use slopfarm_downstream::Error;

use crate::gateway::{censored, lacking, timed_out, wrong};
use crate::lock;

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
    /// Until when it cools down.
    pub until: SystemTime,
    /// How often it failed in a row.
    pub failures: u32,
    /// What the provider answered last.
    pub reason: String,
}

impl Cooldowns {
    /// The target's cooldown, if it lasts.
    pub(crate) fn of(&self, target: &str, now: SystemTime) -> Option<Cooldown> {
        lock(&self.0).get(target).filter(|c| c.until > now).cloned()
    }

    /// The targets in their order, without those that cool down but the one that cools
    /// down soonest, which goes last: things change upstream.
    pub(crate) fn order<T>(
        &self,
        targets: impl IntoIterator<Item = T>,
        name: impl Fn(&T) -> String,
        now: SystemTime,
    ) -> impl Iterator<Item = T> {
        let until = |target: &T| self.of(&name(target), now).map(|cooldown| cooldown.until);
        let (fresh, cooling): (Vec<_>, Vec<_>) = targets.into_iter().partition(|target| until(target).is_none());
        let soonest = cooling.into_iter().min_by_key(until);
        fresh.into_iter().chain(soonest)
    }

    /// Notes how an attempt at a target ended. An answer ends its cooldown, and a failure
    /// cools it down unless the request was wrong, the provider only lacked a feature or
    /// refused what the request asks, or the consumer went away, which says nothing about
    /// the target.
    pub(crate) fn note(&self, target: &str, result: Result<(), &Error>, now: SystemTime) {
        match result {
            Ok(()) => drop(lock(&self.0).remove(target)),
            Err(error) if !wrong(error) && !lacking(error) && !censored(error) && error.status.as_u16() != 499 => {
                let reason = format!("{} {}", error.status.as_u16(), error.body.message);
                self.failed(target, error.retry_after, timed_out(error), reason, now);
            }
            Err(_) => {}
        }
    }

    /// Notes that a target failed, or timed out; `wait` is how long the provider asked to
    /// wait.
    fn failed(&self, target: &str, wait: Option<Duration>, timeout: bool, reason: String, now: SystemTime) {
        let mut cooldowns = lock(&self.0);
        cooldowns.retain(|_, c| now < c.until + LONGEST);
        let failures = cooldowns.get(target).map_or(0, |c| c.failures) + 1;
        let doubled = FIRST.saturating_mul(1 << (failures - 1).min(16));
        let wait = match timeout && failures == 1 {
            true => Duration::ZERO,
            false => wait.unwrap_or(doubled).min(LONGEST),
        };
        let cooldown = Cooldown {
            target: target.to_owned(),
            until: now + wait,
            failures,
            reason,
        };
        cooldowns.insert(target.to_owned(), cooldown);
    }

    /// The cooldowns that last, by target.
    pub(crate) fn current(&self, now: SystemTime) -> Vec<Cooldown> {
        let mut current: Vec<_> = lock(&self.0).values().filter(|c| c.until > now).cloned().collect();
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

        cooldowns.failed("p/m", None, false, "503".into(), t0);
        assert_eq!(lasts(t0), Some(minutes(10)));
        assert_eq!(lasts(t0 + minutes(10)), None, "over");
        let t1 = t0 + minutes(10);
        cooldowns.failed("p/m", None, false, "503".into(), t1);
        assert_eq!(lasts(t1), Some(minutes(20)), "the second failure in a row");
        cooldowns.failed("p/m", Some(minutes(2)), false, "429".into(), t1);
        assert_eq!(lasts(t1), Some(minutes(2)), "as the provider asks");
        cooldowns.failed("p/m", Some(minutes(600)), false, "429".into(), t1);
        assert_eq!(lasts(t1), Some(minutes(180)), "never longer than 3 hours");
        for _ in 0..40 {
            cooldowns.failed("p/m", None, false, "503".into(), t1);
        }
        assert_eq!(lasts(t1), Some(minutes(180)));

        cooldowns.note("p/m", Ok(()), t1);
        assert_eq!(lasts(t1), None, "an answer ends it");
        cooldowns.failed("p/m", None, false, "503".into(), t1);
        assert_eq!(lasts(t1), Some(minutes(10)), "and its failures");

        let later = t1 + minutes(10) + minutes(180);
        cooldowns.failed("other/m", None, false, "503".into(), later);
        cooldowns.failed("p/m", None, false, "503".into(), later);
        assert_eq!(lasts(later), Some(minutes(10)), "old failures are forgotten");
        assert_eq!(cooldowns.current(later).len(), 2);
    }

    #[test]
    fn a_timeout_cools_down_only_when_its_target_fails_again() {
        let cooldowns = Cooldowns::default();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let minutes = |m: u64| Duration::from_secs(m * 60);
        let lasts = |now| cooldowns.of("p/m", now).map(|c| c.until.duration_since(now).unwrap());
        let timeout = Error::gateway_timeout("the provider did not answer in time");

        cooldowns.note("p/m", Err(&timeout), t0);
        assert_eq!(lasts(t0), None, "it may have been slow once");
        cooldowns.note("p/m", Err(&timeout), t0);
        assert_eq!(lasts(t0), Some(minutes(20)), "the second failure in a row");
        cooldowns.note("p/m", Ok(()), t0);
        cooldowns.note("p/m", Err(&timeout), t0);
        assert_eq!(lasts(t0), None, "after an answer, it may be slow once again");
        cooldowns.note("p/m", Err(&Error::bad_gateway("down")), t0);
        assert_eq!(lasts(t0), Some(minutes(20)), "and fail otherwise");
    }
}
