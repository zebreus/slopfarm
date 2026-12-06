//! Rolling budgets: the most requests may cost within windows of time, such as 1 USD
//! per minute and 5 USD per 10 minutes, for the models as consumers request them and
//! for the providers' models that answer.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use futures_core::Stream;
use serde::Serialize;
use slopfarm_types::Value;
use tokio::sync::{OnceCell, OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep};

use crate::config::{self, INTERNAL, matches};
use crate::journal::Store;

/// A window such as `30s`, `1m`, `10m`, `1h` or `1d`.
pub(crate) fn window(text: &str) -> Option<Duration> {
    let (number, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit())?);
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return None,
    };
    let number: u64 = number.parse().ok().filter(|&n| n > 0)?;
    Some(Duration::from_secs(number * seconds))
}

/// Which name of a request a budget limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer {
    /// The model as the consumer requests it: an alias or a `<provider>/<model>`.
    Downstream,
    /// The `<provider>/<model>` that answers.
    Upstream,
}

/// The ledger of a budget: the models that match its pattern share it.
#[derive(Debug)]
struct Ledger {
    layer: Layer,
    pattern: String,
    /// Each window, as configured and as a duration, with the most it may cost.
    limits: Vec<(String, Duration, f64)>,
    /// What to do past a limit instead of refusing requests.
    throttle: Option<Throttle>,
    /// What requests cost and when they finished, oldest first, as far back as the
    /// longest window.
    spent: Mutex<VecDeque<(SystemTime, f64)>>,
}

/// How a budget that is used up answers: at a pace, one request at a time.
#[derive(Debug, Clone)]
pub(crate) struct Throttle {
    chars_per_second: f64,
    /// The turn of the one request that is answered; the others wait for it.
    turn: Arc<Semaphore>,
    /// How many requests wait for the turn.
    waiting: Arc<AtomicUsize>,
}

/// A budget that is used up.
#[derive(Debug, Clone)]
pub(crate) struct Exceeded {
    pub(crate) pattern: String,
    pub(crate) window: String,
    pub(crate) limit: f64,
    pub(crate) spent: f64,
    /// How long until the spending in the window is below the limit again.
    pub(crate) retry: Duration,
    /// How to answer instead of refusing, if the budget says so.
    pub(crate) throttle: Option<Throttle>,
}

/// All budgets.
#[derive(Debug, Default)]
pub(crate) struct Budgets {
    ledgers: Vec<Ledger>,
    /// Set once the spending from before slopfarm started counts.
    history: OnceCell<()>,
}

/// A budget as it stands.
#[derive(Debug, Clone, PartialEq)]
pub struct BudgetStatus {
    /// The models it limits, by a pattern such as `smart`, `go/*` or `coder|reviewer`.
    pub pattern: String,
    /// Whether it limits the `<provider>/<model>` that answers, rather than the models
    /// as consumers request them.
    pub upstream: bool,
    /// Each window, such as `1m`, with what was spent in it and its limit, in USD.
    pub windows: Vec<(String, f64, f64)>,
    /// The pace past a limit, if the budget throttles instead of refusing.
    pub chars_per_second: Option<f64>,
    /// Whether a window is used up, so that requests are refused or throttled.
    pub exceeded: bool,
    /// Whether a throttled request is being answered.
    pub answering: bool,
    /// How many throttled requests wait for their turn.
    pub waiting: usize,
}

/// The budgets of a gateway, for the dashboard.
#[derive(Debug, Clone)]
pub struct Spending {
    budgets: Arc<Budgets>,
    store: Store,
}

impl Spending {
    pub(crate) fn new(budgets: Arc<Budgets>, store: Store) -> Self {
        Self { budgets, store }
    }

    /// Every budget as it stands now.
    pub async fn status(&self) -> Result<Vec<BudgetStatus>, turso::Error> {
        self.budgets.load(&self.store).await?;
        Ok(self.budgets.status(SystemTime::now()))
    }
}

impl Budgets {
    /// Budgets from the configuration.
    pub(crate) fn new(config: &config::Budgets) -> Result<Self, String> {
        let downstream = config
            .downstream
            .iter()
            .map(|(pattern, budget)| Ledger::new(Layer::Downstream, pattern, &budget.limits, budget.chars_per_second));
        let upstream = config
            .upstream
            .iter()
            .map(|(pattern, limits)| Ledger::new(Layer::Upstream, pattern, limits, None));
        Ok(Self {
            ledgers: downstream.chain(upstream).collect::<Result<_, _>>()?,
            history: OnceCell::new(),
        })
    }

    /// The budgets of the layer that limit a name. An internal name counts for those of
    /// its plain `<provider>/<model>` too.
    fn of<'a>(&'a self, layer: Layer, name: &'a str) -> impl Iterator<Item = &'a Ledger> {
        let plain = name.strip_prefix(INTERNAL);
        self.ledgers.iter().filter(move |ledger| {
            let named = |name| matches(&ledger.pattern, name);
            ledger.layer == layer && (named(name) || plain.is_some_and(named))
        })
    }

    /// Counts the spending from before slopfarm started, once.
    pub(crate) async fn load(&self, store: &Store) -> Result<(), turso::Error> {
        self.history
            .get_or_try_init(|| async {
                for (model, target, finished, charged, cost) in store.costs(SystemTime::now() - self.horizon()).await? {
                    self.charge(&model, &target, finished, charged, cost);
                }
                Ok::<_, turso::Error>(())
            })
            .await?;
        Ok(())
    }

    /// Every budget as it stands.
    fn status(&self, now: SystemTime) -> Vec<BudgetStatus> {
        self.ledgers
            .iter()
            .map(|ledger| {
                let spent = ledger.spent.lock().unwrap_or_else(PoisonError::into_inner);
                let windows: Vec<_> = ledger
                    .limits
                    .iter()
                    .map(|(text, window, limit)| {
                        let total = spent
                            .iter()
                            .filter(|(at, _)| *at + *window > now)
                            .map(|(_, cost)| cost)
                            .sum();
                        (text.clone(), total, *limit)
                    })
                    .collect();
                BudgetStatus {
                    pattern: ledger.pattern.clone(),
                    upstream: ledger.layer == Layer::Upstream,
                    exceeded: windows.iter().any(|(_, spent, limit)| spent >= limit),
                    windows,
                    chars_per_second: ledger.throttle.as_ref().map(|t| t.chars_per_second),
                    answering: ledger
                        .throttle
                        .as_ref()
                        .is_some_and(|t| t.turn.available_permits() == 0),
                    waiting: ledger
                        .throttle
                        .as_ref()
                        .map_or(0, |t| t.waiting.load(Ordering::Relaxed)),
                }
            })
            .collect()
    }

    /// Whether a budget of the layer limits the name.
    pub(crate) fn limit(&self, layer: Layer, name: &str) -> bool {
        self.of(layer, name).next().is_some()
    }

    /// How far back spending counts: the longest window.
    pub(crate) fn horizon(&self) -> Duration {
        self.ledgers.iter().map(Ledger::horizon).max().unwrap_or_default()
    }

    /// Whether a request may go ahead now: whether every budget of the layer that limits
    /// the name has money left in every window. A budget that refuses requests counts
    /// before one that throttles them.
    pub(crate) fn admit(&self, layer: Layer, name: &str, now: SystemTime) -> Result<(), Exceeded> {
        let mut throttled = None;
        for ledger in self.of(layer, name) {
            match ledger.exceeded(now) {
                Some(exceeded) if exceeded.throttle.is_none() => return Err(exceeded),
                Some(exceeded) => throttled = throttled.or(Some(exceeded)),
                None => {}
            }
        }
        throttled.map_or(Ok(()), Err)
    }

    /// Notes a request when it finished: what it was charged for the model as the consumer
    /// requested it, and what it cost the `<provider>/<model>` that answered.
    pub(crate) fn charge(
        &self,
        model: &str,
        target: &str,
        finished: SystemTime,
        charged: Option<f64>,
        cost: Option<f64>,
    ) {
        let ledgers = (self.of(Layer::Downstream, model).map(|ledger| (ledger, charged)))
            .chain(self.of(Layer::Upstream, target).map(|ledger| (ledger, cost)));
        for (ledger, usd) in ledgers {
            let Some(usd) = usd else { continue };
            let mut spent = ledger.spent.lock().unwrap_or_else(PoisonError::into_inner);
            let at = spent
                .iter()
                .rposition(|(other, _)| *other <= finished)
                .map_or(0, |i| i + 1);
            spent.insert(at, (finished, usd));
        }
    }
}

impl Ledger {
    fn new(
        layer: Layer,
        pattern: &str,
        limits: &BTreeMap<String, f64>,
        chars_per_second: Option<f64>,
    ) -> Result<Self, String> {
        let mut limits = limits
            .iter()
            .map(|(text, &usd)| match window(text) {
                Some(duration) if usd >= 0.0 => Ok((text.clone(), duration, usd)),
                Some(_) => Err(format!("budget {pattern}: {usd} is no amount of USD")),
                None => Err(format!("budget {pattern}: {text:?} is no window such as 1m, 10m or 1h")),
            })
            .collect::<Result<Vec<_>, _>>()?;
        limits.sort_by_key(|(_, duration, _)| *duration);
        let throttle = match chars_per_second {
            Some(pace) if pace > 0.0 => Some(Throttle {
                chars_per_second: pace,
                turn: Arc::new(Semaphore::new(1)),
                waiting: Arc::default(),
            }),
            Some(pace) => return Err(format!("budget {pattern}: {pace} characters per second is no pace")),
            None => None,
        };
        Ok(Self {
            layer,
            pattern: pattern.to_owned(),
            limits,
            throttle,
            spent: Mutex::default(),
        })
    }

    /// The longest window; the limits are sorted by window.
    fn horizon(&self) -> Duration {
        self.limits.last().map(|(_, window, _)| *window).unwrap_or_default()
    }

    /// The first window without money left.
    fn exceeded(&self, now: SystemTime) -> Option<Exceeded> {
        let mut spent = self.spent.lock().unwrap_or_else(PoisonError::into_inner);
        let horizon = self.horizon();
        while spent.front().is_some_and(|(at, _)| *at + horizon <= now) {
            spent.pop_front();
        }
        for (text, window, limit) in &self.limits {
            let recent = || spent.iter().filter(|(at, _)| *at + *window > now);
            let total: f64 = recent().map(|(_, cost)| cost).sum();
            if total < *limit {
                continue;
            }
            // The window has money again once enough of its oldest costs age out.
            let mut remaining = total;
            let retry = recent()
                .find_map(|(at, cost)| {
                    remaining -= cost;
                    (remaining < *limit).then(|| (*at + *window).duration_since(now).unwrap_or_default())
                })
                .unwrap_or(*window);
            return Some(Exceeded {
                pattern: self.pattern.clone(),
                window: text.clone(),
                limit: *limit,
                spent: total,
                retry,
                throttle: self.throttle.clone(),
            });
        }
        None
    }
}

/// Fields with text: content, reasoning, refusals, tool call arguments, and the text of
/// legacy completions. Reasoning is also mirrored to `reasoning_content`; it counts once.
const TEXT: &[&str] = &["content", "refusal", "reasoning", "arguments", "text"];

/// The characters of text in an answer or a chunk.
fn text(answer: &impl Serialize) -> usize {
    fn chars(value: &Value) -> usize {
        match value {
            Value::Object(fields) => fields
                .iter()
                .map(|(key, item)| match item {
                    Value::String(text) if TEXT.contains(&key.as_str()) => text.chars().count(),
                    item => chars(item),
                })
                .sum(),
            Value::Array(items) => items.iter().map(chars).sum(),
            _ => 0,
        }
    }
    serde_json::to_value(answer).map_or(0, |value| chars(&value))
}

/// The pace of a throttled request. It holds its budget's turn until it is dropped, so
/// that the next request waits.
#[derive(Debug)]
pub(crate) struct Pace {
    chars_per_second: f64,
    started: Instant,
    _turn: OwnedSemaphorePermit,
}

impl Pace {
    /// Waits for the turn of a request.
    pub(crate) async fn take(throttle: Throttle) -> Self {
        /// Counts a waiting request until it has its turn or gives up.
        struct Waiting<'a>(&'a AtomicUsize);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        throttle.waiting.fetch_add(1, Ordering::Relaxed);
        let waiting = Waiting(&throttle.waiting);
        let turn = throttle
            .turn
            .clone()
            .acquire_owned()
            .await
            .expect("the turn is never closed");
        drop(waiting);
        Self {
            chars_per_second: throttle.chars_per_second,
            started: Instant::now(),
            _turn: turn,
        }
    }

    /// When the text up to this many characters is due.
    fn due(&self, chars: usize) -> Instant {
        self.started + Duration::from_secs_f64(chars as f64 / self.chars_per_second)
    }

    /// The wait until a whole answer is due.
    pub(crate) fn deliver(&self, answer: &impl Serialize) -> Sleep {
        tokio::time::sleep_until(self.due(text(answer)))
    }
}

/// A stream at the pace of a throttled request. It reads ahead, so that the provider
/// never waits and no timeout passes while chunks wait to be due.
pub(crate) struct Paced<S: Stream> {
    chunks: S,
    pace: Pace,
    /// Chunks read and not yet passed on, with when they are due.
    waiting: VecDeque<(Instant, S::Item)>,
    /// The characters of text read so far.
    read: usize,
    timer: Pin<Box<Sleep>>,
    ended: bool,
}

impl<S: Stream> Paced<S> {
    pub(crate) fn new(chunks: S, pace: Pace) -> Self {
        Self {
            chunks,
            pace,
            waiting: VecDeque::new(),
            read: 0,
            timer: Box::pin(tokio::time::sleep(Duration::ZERO)),
            ended: false,
        }
    }
}

impl<S, T, E> Stream for Paced<S>
where
    S: Stream<Item = Result<T, E>> + Unpin,
    T: Serialize + Unpin,
    E: Unpin,
{
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        while !this.ended {
            match Pin::new(&mut this.chunks).poll_next(cx) {
                Poll::Ready(Some(item)) => {
                    if let Ok(chunk) = &item {
                        this.read += text(chunk);
                    }
                    this.waiting.push_back((this.pace.due(this.read), item));
                }
                Poll::Ready(None) => this.ended = true,
                Poll::Pending => break,
            }
        }
        let Some(due) = this.waiting.front().map(|(due, _)| *due) else {
            return if this.ended { Poll::Ready(None) } else { Poll::Pending };
        };
        if due > Instant::now() {
            this.timer.as_mut().reset(due);
            if this.timer.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
        }
        Poll::Ready(this.waiting.pop_front().map(|(_, item)| item))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Budget;

    fn budget(limits: &[(&str, f64)], chars_per_second: Option<f64>) -> Budget {
        Budget {
            chars_per_second,
            limits: limits.iter().map(|(w, usd)| (w.to_string(), *usd)).collect(),
        }
    }

    fn downstream(budgets: impl IntoIterator<Item = (&'static str, Budget)>) -> Result<Budgets, String> {
        Budgets::new(&config::Budgets {
            downstream: budgets.into_iter().map(|(p, b)| (p.to_owned(), b)).collect(),
            ..Default::default()
        })
    }

    fn budgets(config: &[(&'static str, &[(&str, f64)])]) -> Budgets {
        downstream(config.iter().map(|(pattern, limits)| (*pattern, budget(limits, None)))).unwrap()
    }

    #[test]
    fn windows() {
        assert_eq!(window("30s"), Some(Duration::from_secs(30)));
        assert_eq!(window("10m"), Some(Duration::from_secs(600)));
        assert_eq!(window("1d"), Some(Duration::from_secs(86_400)));
        for wrong in ["", "m", "0m", "1", "1 m", "1w", "-1m"] {
            assert_eq!(window(wrong), None, "{wrong}");
        }
        let wrong = |budget| downstream([("m", budget)]).is_err();
        assert!(wrong(budget(&[("1w", 1.0)], None)));
        assert!(wrong(budget(&[("1m", 1.0)], Some(0.0))), "no pace");
    }

    #[test]
    fn a_budget_that_throttles_yields_to_one_that_refuses() {
        let budgets = downstream([
            ("smart", budget(&[("1m", 1.0)], Some(50.0))),
            ("*", budget(&[("1h", 2.0)], None)),
        ])
        .unwrap();
        let now = SystemTime::now();
        budgets.charge("smart", "p/m", now, Some(1.5), Some(1.5));
        let exceeded = budgets.admit(Layer::Downstream, "smart", now).unwrap_err();
        assert!(exceeded.throttle.is_some(), "only the throttling budget is used up");
        budgets.charge("smart", "p/m", now, Some(1.0), Some(1.0));
        let exceeded = budgets.admit(Layer::Downstream, "smart", now).unwrap_err();
        assert_eq!(exceeded.pattern, "*");
        assert!(exceeded.throttle.is_none(), "a refusing budget wins");
    }

    fn chunk(choice: serde_json::Value) -> slopfarm_types::ChatCompletionChunk {
        serde_json::from_value(serde_json::json!({"id": "x", "object": "chat.completion.chunk", "created": 1, "model": "m", "choices": [choice]})).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn throttled_requests_take_turns_at_their_pace() {
        use futures_util::StreamExt;
        let throttle = Throttle {
            chars_per_second: 10.0,
            turn: Arc::new(Semaphore::new(1)),
            waiting: Arc::default(),
        };
        let first = Pace::take(throttle.clone()).await;
        let started = Instant::now();
        let next = tokio::spawn(Pace::take(throttle.clone()));

        // 10 characters of content, 10 of reasoning (also mirrored, which counts once),
        // 10 of tool call arguments, and a finish without text.
        let chunks = vec![
            chunk(serde_json::json!({"index": 0, "delta": {"content": "0123456789"}})),
            chunk(
                serde_json::json!({"index": 0, "delta": {"reasoning": "abcdefghij", "reasoning_content": "abcdefghij"}}),
            ),
            chunk(
                serde_json::json!({"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"a\":\"12\"}"}}]}}),
            ),
            chunk(serde_json::json!({"index": 0, "delta": {}, "finish_reason": "stop"})),
        ];
        let upstream = futures_util::stream::iter(chunks.into_iter().map(Ok::<_, ()>));
        let times: Vec<u64> = Paced::new(upstream, first)
            .map(|_| started.elapsed().as_secs())
            .collect()
            .await;
        assert_eq!(times, [1, 2, 3, 3]);
        let next = next.await.unwrap();
        assert_eq!(
            next.started.duration_since(started),
            Duration::from_secs(3),
            "the next request had to wait its turn"
        );
    }

    #[test]
    fn spending_rolls_out_of_each_window() {
        let budgets = budgets(&[("smart", &[("1m", 1.0), ("10m", 5.0)])]);
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = |seconds: u64| t0 + Duration::from_secs(seconds);
        let admit = |model, now| budgets.admit(Layer::Downstream, model, now);
        assert!(admit("smart", t0).is_ok());
        budgets.charge("smart", "p/m", at(0), Some(0.6), Some(0.6));
        budgets.charge("smart", "p/m", at(10), Some(0.5), Some(0.5));
        let exceeded = admit("smart", at(20)).unwrap_err();
        assert_eq!((exceeded.window.as_str(), exceeded.limit), ("1m", 1.0));
        assert!((exceeded.spent - 1.1).abs() < 1e-9);
        assert_eq!(
            exceeded.retry,
            Duration::from_secs(40),
            "once the first cost is older than a minute"
        );
        assert!(admit("smart", at(60)).is_ok());
        assert!(admit("other", at(20)).is_ok(), "other models have no budget");

        // Spending a dollar a minute stays within the first window but not the second.
        for minute in 1..=4 {
            budgets.charge("smart", "p/m", at(60 * minute + 30), Some(0.99), Some(0.99));
        }
        let exceeded = admit("smart", at(5 * 60)).unwrap_err();
        assert_eq!(exceeded.window, "10m");
        assert_eq!(
            exceeded.retry,
            Duration::from_secs(300),
            "once the first cost is older than ten minutes"
        );
    }

    #[test]
    fn a_pattern_shares_its_budget() {
        let budgets = budgets(&[("openrouter/*", &[("1h", 1.0)])]);
        let now = SystemTime::now();
        budgets.charge("openrouter/a", "openrouter/a", now, Some(0.7), Some(0.7));
        budgets.charge("openrouter/b", "openrouter/b", now, Some(0.4), Some(0.4));
        assert!(budgets.admit(Layer::Downstream, "openrouter/c", now).is_err());
        assert!(budgets.limit(Layer::Downstream, "openrouter/c") && !budgets.limit(Layer::Downstream, "ollama/c"));
    }

    #[test]
    fn requests_count_for_the_model_requested_and_the_target_that_answered() {
        let budgets = Budgets::new(&config::Budgets {
            upstream: BTreeMap::from([("go/*".to_owned(), BTreeMap::from([("5h".to_owned(), 2.0)]))]),
            downstream: BTreeMap::from([("coder|smart".to_owned(), budget(&[("1h", 1.5)], Some(10.0)))]),
        })
        .unwrap();
        let now = SystemTime::now();
        budgets.charge("coder", "go/kimi-k3", now, Some(1.0), Some(1.0));
        budgets.charge("other", "go/glm-5.3", now, Some(1.0), Some(1.0));
        assert!(budgets.admit(Layer::Downstream, "smart", now).is_ok(), "1 of 1.5 USD");
        let exceeded = budgets.admit(Layer::Upstream, "go/minimax-m4", now).unwrap_err();
        assert_eq!(exceeded.pattern, "go/*");
        assert!(exceeded.throttle.is_none(), "a target's budget only refuses");
        assert!(
            budgets.admit(Layer::Downstream, "go/minimax-m4", now).is_ok(),
            "the layers do not mix"
        );
        assert!(budgets.admit(Layer::Upstream, "openrouter/x", now).is_ok());
        let layers: Vec<_> = budgets
            .status(now)
            .iter()
            .map(|b| (b.pattern.clone(), b.upstream))
            .collect();
        assert_eq!(layers, [("coder|smart".to_owned(), false), ("go/*".to_owned(), true)]);

        // The routing model charges a free model at its list price; it costs nothing.
        budgets.charge("smart", "go/free", now, Some(0.5), Some(0.0));
        let spent: Vec<_> = budgets.status(now).iter().map(|b| b.windows[0].1).collect();
        assert_eq!(spent, [1.5, 2.0]);
        assert!(budgets.admit(Layer::Downstream, "coder", now).is_err());
    }
}
