//! Rolling budgets: the most requests may cost within windows of time, such as 1 USD
//! per minute and 5 USD per 10 minutes, for the models as consumers request them, for
//! the providers' models that answer and for the clients.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use futures_core::Stream;
use serde::Serialize;
use slopfarm_downstream::Limit;
use slopfarm_types::{TEXT_FIELDS, Value};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep};

use crate::config::{self, INTERNAL, matches};
use crate::journal::Store;
use crate::lock;

/// A window such as `30s`, `1m`, `10m`, `1h` or `1d`.
fn window(text: &str) -> Option<Duration> {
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
    /// The model as the consumer requests it: an alias, a routing model, an `internal/`
    /// name or a `<provider>/<model>`.
    Downstream,
    /// The `<provider>/<model>` that answers.
    Upstream,
    /// The client whose key the request carries; it counts what downstream budgets count.
    Client,
}

impl Layer {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Downstream => "downstream",
            Self::Upstream => "upstream",
            Self::Client => "client",
        }
    }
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
#[derive(Debug)]
pub(crate) struct Exceeded {
    pub(crate) layer: Layer,
    pub(crate) pattern: String,
    pub(crate) window: String,
    pub(crate) limit: f64,
    /// How long until the spending in the window is below the limit again.
    pub(crate) retry: Duration,
    /// How to answer instead of refusing, if the budget says so.
    pub(crate) throttle: Option<Throttle>,
}

/// All budgets.
#[derive(Debug)]
pub(crate) struct Budgets {
    ledgers: Vec<Ledger>,
}

/// A budget as it stands.
#[derive(Debug, Clone, PartialEq)]
pub struct BudgetStatus {
    /// The models or clients it limits, by a pattern such as `smart`, `go/*` or
    /// `coder|reviewer`.
    pub pattern: String,
    /// What it limits: `downstream` the models as consumers request them, `upstream` the
    /// `<provider>/<model>` that answers, `client` the clients.
    pub layer: &'static str,
    /// Each window as it stands.
    pub windows: Vec<BudgetWindow>,
    /// The pace past a limit, if the budget throttles instead of refusing.
    pub chars_per_second: Option<f64>,
    /// Whether a window is used up, so that requests are refused or throttled.
    pub exceeded: bool,
    /// Whether a throttled request is being answered.
    pub answering: bool,
    /// How many throttled requests wait for their turn.
    pub waiting: usize,
}

/// A window of a budget as it stands.
#[derive(Debug, Clone, PartialEq)]
pub struct BudgetWindow {
    /// As configured, such as `1m`.
    pub window: String,
    pub length: Duration,
    /// What requests cost in it, in USD.
    pub spent: f64,
    /// The most they may cost in it, in USD.
    pub limit: f64,
    /// How long until more of the limit is free: until enough of the oldest spending is
    /// older than the window. Once the window is used up, until a tenth of it is free.
    pub frees: Duration,
}

impl BudgetWindow {
    pub fn used_up(&self) -> bool {
        self.spent >= self.limit
    }

    /// The window as consumers see it, with the pace past its limit if the budget
    /// throttles.
    fn limit(&self, chars_per_second: Option<f64>) -> Limit {
        Limit {
            window: self.window.clone(),
            seconds: Some(self.length.as_secs()),
            used: if self.limit > 0.0 {
                (self.spent / self.limit).min(1.0)
            } else {
                1.0
            },
            used_up: self.used_up(),
            resets_in: Some(self.frees.as_secs_f64().ceil() as u64),
            limit_usd: Some(self.limit),
            left_usd: Some(((self.limit - self.spent).max(0.0) * 1e6).round() / 1e6),
            chars_per_second,
        }
    }
}

/// The budgets of a gateway, for the dashboard.
#[derive(Debug, Clone)]
pub struct Spending(pub(crate) Arc<Budgets>);

impl Spending {
    /// Every budget as it stands now.
    pub fn status(&self) -> Vec<BudgetStatus> {
        self.0.status(SystemTime::now())
    }
}

impl Budgets {
    /// Budgets from the configuration, for clients with these names.
    pub(crate) fn new<'a>(
        config: &config::Budgets,
        names: impl Iterator<Item = &'a str> + Clone,
    ) -> Result<Self, String> {
        let downstream = config
            .downstream
            .iter()
            .map(|(pattern, budget)| Ledger::new(Layer::Downstream, pattern, &budget.limits, budget.chars_per_second));
        let upstream = config
            .upstream
            .iter()
            .map(|(pattern, limits)| Ledger::new(Layer::Upstream, pattern, limits, None));
        let clients =
            (config.clients.iter()).map(
                |(pattern, limits)| match names.clone().any(|name| matches(pattern, name)) {
                    true => Ledger::new(Layer::Client, pattern, limits, None),
                    false => Err(format!(
                        "budget {pattern}: no client under [clients] has a name that it matches"
                    )),
                },
            );
        Ok(Self {
            ledgers: downstream.chain(upstream).chain(clients).collect::<Result<_, _>>()?,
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

    /// Counts the spending from before slopfarm started.
    pub(crate) async fn load(&self, store: &Store) -> Result<(), turso::Error> {
        for (layer, name, finished, usd) in store.costs(SystemTime::now() - self.horizon()).await? {
            self.charge(layer, &name, finished, usd);
        }
        Ok(())
    }

    /// Every budget as it stands.
    pub(crate) fn status(&self, now: SystemTime) -> Vec<BudgetStatus> {
        self.ledgers.iter().map(|ledger| ledger.status(now)).collect()
    }

    /// The windows of the budgets of the layer that limit a name, as consumers see them.
    pub(crate) fn limits(&self, layer: Layer, name: &str, now: SystemTime) -> Vec<Limit> {
        (self.of(layer, name))
            .flat_map(|ledger| {
                let pace = ledger.pace();
                ledger.windows(now).into_iter().map(move |window| window.limit(pace))
            })
            .collect()
    }

    /// Whether a budget of the layer limits the name.
    pub(crate) fn limit(&self, layer: Layer, name: &str) -> bool {
        self.of(layer, name).next().is_some()
    }

    /// How far back spending counts: the longest window.
    fn horizon(&self) -> Duration {
        self.ledgers.iter().map(Ledger::horizon).max().unwrap_or_default()
    }

    /// Whether a request may go ahead now: whether every budget that limits one of its
    /// names, each of a layer, has money left in every window. Else the used-up budget
    /// that counts: one that refuses requests before one that throttles them, and of those
    /// the one that is free again last.
    pub(crate) fn admit<'a>(
        &self,
        names: impl IntoIterator<Item = (Layer, &'a str)>,
        now: SystemTime,
    ) -> Result<(), Exceeded> {
        let exceeded =
            (names.into_iter()).flat_map(|(layer, name)| self.of(layer, name).filter_map(|l| l.exceeded(now)));
        exceeded
            .max_by_key(|e| (e.throttle.is_none(), e.retry))
            .map_or(Ok(()), Err)
    }

    /// Notes spending when its request finished: what it was charged for the model as the
    /// consumer requested it and for its client, or what it cost a `<provider>/<model>` it
    /// went to.
    pub(crate) fn charge(&self, layer: Layer, name: &str, finished: SystemTime, usd: f64) {
        for ledger in self.of(layer, name) {
            let mut spent = lock(&ledger.spent);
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
        if limits.is_empty() {
            return Err(format!("budget {pattern}: it has no window such as 1h"));
        }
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

    /// The pace past a limit, if the budget throttles instead of refusing.
    fn pace(&self) -> Option<f64> {
        self.throttle.as_ref().map(|t| t.chars_per_second)
    }

    /// Each window as it stands. Spending older than the longest window is forgotten.
    fn windows(&self, now: SystemTime) -> Vec<BudgetWindow> {
        let mut spent = lock(&self.spent);
        let horizon = self.horizon();
        while spent.front().is_some_and(|(at, _)| *at + horizon <= now) {
            spent.pop_front();
        }
        (self.limits.iter())
            .map(|(text, window, limit)| {
                let recent = || spent.iter().filter(|(at, _)| *at + *window > now);
                // From +0.0: a sum of no floats is -0.0, which consumers would see.
                let total = recent().fold(0.0, |total, (_, cost)| total + cost);
                // More is free once enough of the oldest costs age out: any cost while money
                // is left, else enough to free a tenth of the limit, so that a consumer who
                // waits gets more than one request through.
                let free = if total < *limit { total } else { 0.9 * limit };
                let mut remaining = total;
                let frees = recent()
                    .find_map(|(at, cost)| {
                        remaining -= cost;
                        (remaining < free).then(|| (*at + *window).duration_since(now).unwrap_or_default())
                    })
                    .unwrap_or(*window);
                BudgetWindow {
                    window: text.clone(),
                    length: *window,
                    spent: total,
                    limit: *limit,
                    frees,
                }
            })
            .collect()
    }

    fn status(&self, now: SystemTime) -> BudgetStatus {
        let windows = self.windows(now);
        let throttle = self.throttle.as_ref();
        BudgetStatus {
            pattern: self.pattern.clone(),
            layer: self.layer.name(),
            exceeded: windows.iter().any(BudgetWindow::used_up),
            windows,
            chars_per_second: self.pace(),
            answering: throttle.is_some_and(|t| t.turn.available_permits() == 0),
            waiting: throttle.map_or(0, |t| t.waiting.load(Ordering::Relaxed)),
        }
    }

    /// Of the windows without money left, the one that is free again last.
    fn exceeded(&self, now: SystemTime) -> Option<Exceeded> {
        (self.windows(now).into_iter())
            .filter(BudgetWindow::used_up)
            .max_by_key(|window| window.frees)
            .map(|window| Exceeded {
                layer: self.layer,
                pattern: self.pattern.clone(),
                window: window.window,
                limit: window.limit,
                retry: window.frees,
                throttle: self.throttle.clone(),
            })
    }
}

/// The characters of text in an answer or a chunk. Reasoning is mirrored to
/// `reasoning_content`; it counts once.
fn text(answer: &impl Serialize) -> usize {
    fn chars(value: &Value) -> usize {
        match value {
            Value::Object(fields) => fields
                .iter()
                .map(|(key, item)| match item {
                    Value::String(text) if key != "reasoning_content" && TEXT_FIELDS.contains(&key.as_str()) => {
                        text.chars().count()
                    }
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
    use crate::chunk;
    use crate::config::Budget;

    fn budget(limits: &[(&str, f64)], chars_per_second: Option<f64>) -> Budget {
        Budget {
            chars_per_second,
            limits: limits.iter().map(|(w, usd)| (w.to_string(), *usd)).collect(),
        }
    }

    fn downstream(budgets: impl IntoIterator<Item = (&'static str, Budget)>) -> Result<Budgets, String> {
        let budgets = config::Budgets {
            downstream: budgets.into_iter().map(|(p, b)| (p.to_owned(), b)).collect(),
            ..Default::default()
        };
        Budgets::new(&budgets, std::iter::empty())
    }

    fn budgets(config: &[(&'static str, &[(&str, f64)])]) -> Budgets {
        downstream(config.iter().map(|(pattern, limits)| (*pattern, budget(limits, None)))).unwrap()
    }

    #[test]
    fn paced_text_is_every_text_that_an_answer_streams_once() {
        let piece = serde_json::json!({"choices": [{"index": 0, "delta": {
            "content": "ab", "reasoning": "cd", "reasoning_content": "cd",
            "tool_calls": [{"index": 0, "type": "custom", "custom": {"name": "shell", "input": "ef"}}],
            "audio": {"data": "AAAA", "transcript": "gh"}}}]});
        assert_eq!(text(&piece), 8);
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
        assert!(wrong(budget(&[], Some(10.0))), "no window");
        let clients = config::Budgets {
            clients: BTreeMap::from([("gust".to_owned(), BTreeMap::from([("1d".to_owned(), 1.0)]))]),
            ..Default::default()
        };
        let error = Budgets::new(&clients, ["guest"].into_iter()).unwrap_err();
        assert!(error.contains("no client"), "{error}");
    }

    #[test]
    fn a_budget_that_throttles_yields_to_one_that_refuses() {
        let budgets = downstream([
            ("smart", budget(&[("1m", 1.0)], Some(50.0))),
            ("*", budget(&[("1h", 2.0)], None)),
        ])
        .unwrap();
        let now = SystemTime::now();
        budgets.charge(Layer::Downstream, "smart", now, 1.5);
        let exceeded = budgets.admit([(Layer::Downstream, "smart")], now).unwrap_err();
        assert!(exceeded.throttle.is_some(), "only the throttling budget is used up");
        budgets.charge(Layer::Downstream, "smart", now, 1.0);
        let exceeded = budgets.admit([(Layer::Downstream, "smart")], now).unwrap_err();
        assert_eq!(exceeded.pattern, "*");
        assert!(exceeded.throttle.is_none(), "a refusing budget wins");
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
        let admit = |model, now| budgets.admit([(Layer::Downstream, model)], now);
        assert!(admit("smart", t0).is_ok());
        budgets.charge(Layer::Downstream, "smart", at(0), 0.6);
        budgets.charge(Layer::Downstream, "smart", at(10), 0.5);
        let exceeded = admit("smart", at(20)).unwrap_err();
        assert_eq!((exceeded.window.as_str(), exceeded.limit), ("1m", 1.0));
        assert_eq!(
            exceeded.retry,
            Duration::from_secs(40),
            "once the first cost is older than a minute"
        );
        assert!(admit("smart", at(60)).is_ok());
        assert!(admit("other", at(20)).is_ok(), "other models have no budget");

        // Spending a dollar a minute stays within the first window but not the second.
        for minute in 1..=4 {
            budgets.charge(Layer::Downstream, "smart", at(60 * minute + 30), 0.99);
        }
        let exceeded = admit("smart", at(5 * 60)).unwrap_err();
        assert_eq!(exceeded.window, "10m");
        assert_eq!(
            exceeded.retry,
            Duration::from_secs(300),
            "once the first cost is older than ten minutes"
        );
        // Past both windows, a request waits for the one that is free again last, until a
        // tenth of it is: without the first two costs, 4.46 USD of 5.
        budgets.charge(Layer::Downstream, "smart", at(5 * 60), 0.5);
        let exceeded = admit("smart", at(5 * 60)).unwrap_err();
        assert_eq!(
            (exceeded.window.as_str(), exceeded.retry),
            ("10m", Duration::from_secs(310))
        );
    }

    #[test]
    fn consumers_see_what_is_left_and_when_more_is_free() {
        let budgets = downstream([("smart", budget(&[("1m", 1.0)], Some(50.0)))]).unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = |seconds: u64| t0 + Duration::from_secs(seconds);
        let limits = |now| budgets.limits(Layer::Downstream, "smart", now);
        let whole = Limit {
            window: "1m".into(),
            seconds: Some(60),
            used: 0.0,
            used_up: false,
            resets_in: Some(60),
            limit_usd: Some(1.0),
            left_usd: Some(1.0),
            chars_per_second: Some(50.0),
        };
        assert_eq!(limits(t0), [whole]);
        assert!(limits(t0)[0].used.is_sign_positive(), "not -0.0");
        budgets.charge(Layer::Downstream, "smart", at(0), 0.2);
        budgets.charge(Layer::Downstream, "smart", at(10), 0.4);
        let limit = &limits(at(20))[0];
        assert_eq!(
            (limit.left_usd, limit.resets_in),
            (Some(0.4), Some(40)),
            "the first cost is free again at 60 s"
        );
        budgets.charge(Layer::Downstream, "smart", at(20), 0.6);
        let limit = &limits(at(30))[0];
        assert_eq!(
            (limit.used, limit.used_up, limit.left_usd, limit.resets_in),
            (1.0, true, Some(0.0), Some(40)),
            "only without the first two costs is it below the limit"
        );
        assert!(budgets.limits(Layer::Upstream, "smart", t0).is_empty());
    }

    #[test]
    fn a_pattern_shares_its_budget() {
        let budgets = budgets(&[("openrouter/*", &[("1h", 1.0)])]);
        let now = SystemTime::now();
        budgets.charge(Layer::Downstream, "openrouter/a", now, 0.7);
        budgets.charge(Layer::Downstream, "openrouter/b", now, 0.4);
        assert!(budgets.admit([(Layer::Downstream, "openrouter/c")], now).is_err());
        assert!(budgets.limit(Layer::Downstream, "openrouter/c") && !budgets.limit(Layer::Downstream, "ollama/c"));
    }

    #[test]
    fn requests_count_for_the_model_requested_the_target_that_answered_and_the_client() {
        let config = config::Budgets {
            upstream: BTreeMap::from([("go/*".to_owned(), BTreeMap::from([("5h".to_owned(), 2.0)]))]),
            downstream: BTreeMap::from([("coder|smart".to_owned(), budget(&[("1h", 1.5)], Some(10.0)))]),
            clients: BTreeMap::from([("guest".to_owned(), BTreeMap::from([("1d".to_owned(), 1.0)]))]),
        };
        let budgets = Budgets::new(&config, ["guest", "me"].into_iter()).unwrap();
        let now = SystemTime::now();
        budgets.charge(Layer::Downstream, "coder", now, 1.0);
        budgets.charge(Layer::Upstream, "go/kimi-k3", now, 1.0);
        budgets.charge(Layer::Downstream, "other", now, 1.0);
        budgets.charge(Layer::Upstream, "go/glm-5.3", now, 1.0);
        assert!(
            budgets.admit([(Layer::Downstream, "smart")], now).is_ok(),
            "1 of 1.5 USD"
        );
        let exceeded = budgets.admit([(Layer::Upstream, "go/minimax-m4")], now).unwrap_err();
        assert_eq!(exceeded.pattern, "go/*");
        assert!(exceeded.throttle.is_none(), "a target's budget only refuses");
        assert!(
            budgets.admit([(Layer::Downstream, "go/minimax-m4")], now).is_ok(),
            "the layers do not mix"
        );
        assert!(budgets.admit([(Layer::Upstream, "openrouter/x")], now).is_ok());
        let layers: Vec<_> = (budgets.status(now).into_iter())
            .map(|b| (b.pattern, b.layer))
            .collect();
        let layers: Vec<_> = layers
            .iter()
            .map(|(pattern, layer)| (pattern.as_str(), *layer))
            .collect();
        assert_eq!(
            layers,
            [("coder|smart", "downstream"), ("go/*", "upstream"), ("guest", "client")]
        );

        // The routing model counts a free model at its list price, for the model and the
        // client; it costs nothing.
        budgets.charge(Layer::Downstream, "smart", now, 0.5);
        budgets.charge(Layer::Client, "guest", now, 0.5);
        budgets.charge(Layer::Upstream, "go/free", now, 0.0);
        let spent: Vec<_> = budgets.status(now).iter().map(|b| b.windows[0].spent).collect();
        assert_eq!(spent, [1.5, 2.0, 0.5]);
        assert!(budgets.admit([(Layer::Downstream, "coder")], now).is_err());
        budgets.charge(Layer::Client, "guest", now, 0.5);
        assert!(budgets.admit([(Layer::Client, "guest")], now).is_err());
        assert!(
            budgets.admit([(Layer::Client, "me")], now).is_ok(),
            "other clients have no budget"
        );
    }
}
