//! Values that slopfarm fetches and keeps between fetches: the limits and price lists
//! that providers report, their model lists, the benchmarks, DecisionBench's scores,
//! models.dev's list, and what the routing models work out from them. A value is fetched
//! in the background once it is due, so that a caller that gives up does not stop the
//! fetch. A failed fetch keeps the value from before, and callers can wait for the first
//! one.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use crate::lock;

/// How long a caller waits for the first value while it is fetched.
pub(crate) const WAIT: Duration = Duration::from_secs(10);
/// How long after a failed fetch the value is fetched again.
pub(crate) const RETRY: Duration = Duration::from_secs(60);

/// A value that is fetched again when it is due.
#[derive(Debug)]
pub(crate) struct Cache<T> {
    state: Mutex<State<T>>,
    /// Tells those that wait that a fetch ended.
    fetched: watch::Sender<()>,
}

/// What a fetch brought, and how long until the next fetch is due.
pub(crate) struct Fetch<T> {
    pub(crate) value: Result<T, String>,
    pub(crate) next: Duration,
}

/// The latest value and when it came, and why the latest fetch failed, if it did.
#[derive(Debug, Clone)]
pub(crate) struct Latest<T> {
    pub(crate) value: Option<(SystemTime, T)>,
    pub(crate) error: Option<String>,
}

impl<T> Default for Latest<T> {
    fn default() -> Self {
        Self {
            value: None,
            error: None,
        }
    }
}

#[derive(Debug)]
struct State<T> {
    latest: Latest<T>,
    /// When the next fetch is due.
    due: SystemTime,
    fetching: bool,
    /// Whether the value was outdated after the running fetch began.
    outdated: bool,
}

impl<T: Clone + Send + 'static> Cache<T> {
    /// A cache with the value from before, if there is one, whose next fetch is due at `due`.
    pub(crate) fn new(value: Option<(SystemTime, T)>, due: SystemTime) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                latest: Latest { value, error: None },
                due,
                fetching: false,
                outdated: false,
            }),
            fetched: watch::Sender::new(()),
        })
    }

    /// The latest value, without fetching.
    pub(crate) fn latest(&self) -> Latest<T> {
        lock(&self.state).latest.clone()
    }

    /// The latest value. Starts `fetch` in the background when a fetch is due and none runs.
    pub(crate) fn get<F>(self: &Arc<Self>, fetch: impl FnOnce() -> F) -> Latest<T>
    where
        F: Future<Output = Fetch<T>> + Send + 'static,
    {
        let mut state = lock(&self.state);
        if !state.fetching && SystemTime::now() >= state.due {
            (state.fetching, state.outdated) = (true, false);
            let fetching = fetch();
            let this = Arc::clone(self);
            tokio::spawn(async move {
                let Fetch { value, next } = fetching.await;
                let now = SystemTime::now();
                let mut state = lock(&this.state);
                match value {
                    Ok(value) => {
                        state.latest = Latest {
                            value: Some((now, value)),
                            error: None,
                        }
                    }
                    Err(error) => state.latest.error = Some(error),
                }
                if !state.outdated {
                    state.due = now + next;
                }
                state.fetching = false;
                drop(state);
                this.fetched.send_replace(());
            });
        }
        state.latest.clone()
    }

    /// Like [`get`](Self::get), but waits up to `wait` for the running fetch while there
    /// is no value.
    pub(crate) async fn wait<F>(self: &Arc<Self>, fetch: impl FnOnce() -> F, wait: Duration) -> Latest<T>
    where
        F: Future<Output = Fetch<T>> + Send + 'static,
    {
        // Subscribed first, so that the end of the fetch is not missed.
        let mut fetched = self.fetched.subscribe();
        if self.get(fetch).value.is_none() && lock(&self.state).fetching {
            let _ = tokio::time::timeout(wait, fetched.changed()).await;
        }
        self.latest()
    }

    /// Waits until no fetch runs.
    #[cfg(test)]
    pub(crate) async fn settled(&self) {
        let mut fetched = self.fetched.subscribe();
        while lock(&self.state).fetching {
            let _ = fetched.changed().await;
        }
    }

    /// Fetches again at the next look, also when a fetch runs, such as after the provider
    /// refused a request.
    pub(crate) fn outdate(&self) {
        let mut state = lock(&self.state);
        (state.due, state.outdated) = (UNIX_EPOCH, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fetch that brings `value` at once, due again in an hour.
    fn brings(value: Result<u32, &str>) -> impl FnOnce() -> std::future::Ready<Fetch<u32>> {
        let value = value.map_err(str::to_owned);
        move || {
            std::future::ready(Fetch {
                value,
                next: Duration::from_secs(3600),
            })
        }
    }

    #[tokio::test]
    async fn a_failed_fetch_keeps_the_value_before() {
        let cache = Cache::new(None, UNIX_EPOCH);
        let max = Duration::from_secs(5);
        assert_eq!(cache.wait(brings(Ok(1)), max).await.value.unwrap().1, 1);
        cache.outdate();
        cache.wait(brings(Err("down")), max).await;
        // The failed fetch ends after the waiter, which had a value.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let latest = cache.latest();
        assert_eq!((latest.value.unwrap().1, latest.error.as_deref()), (1, Some("down")));
        cache.outdate();
        cache.get(brings(Ok(2)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let latest = cache.latest();
        assert_eq!((latest.value.unwrap().1, latest.error), (2, None));
        assert_eq!(cache.get(brings(Ok(3))).value.unwrap().1, 2, "current for an hour");
    }

    #[tokio::test]
    async fn outdating_during_a_fetch_fetches_again() {
        let cache = Cache::new(None, UNIX_EPOCH);
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        cache.get(|| async move {
            let _ = released.await;
            Fetch {
                value: Ok(1),
                next: Duration::from_secs(3600),
            }
        });
        cache.outdate();
        release.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        cache.get(brings(Ok(2)));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            cache.latest().value.unwrap().1,
            2,
            "the first answer may predate the refusal"
        );
    }

    #[tokio::test]
    async fn a_fetch_outlasts_a_caller_that_gives_up() {
        let cache = Cache::new(None, UNIX_EPOCH);
        let slow = || async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Fetch {
                value: Ok(1),
                next: Duration::from_secs(3600),
            }
        };
        assert!(cache.wait(slow, Duration::from_millis(10)).await.value.is_none());
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(cache.latest().value.unwrap().1, 1);
    }
}
