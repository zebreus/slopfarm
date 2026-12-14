//! Rolling budgets: the most requests may cost within windows of time, such as 1 USD
//! per minute and 5 USD per 10 minutes, for the models as consumers request them, for
//! the providers' models that answer and for the clients. A window that is used up stays
//! so until a share of it is free again.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use futures_util::Stream;
use serde::Serialize;
use slopfarm_downstream::{Limit, seconds};
use slopfarm_types::{TEXT_FIELDS, Value};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, Sleep};

use crate::config::{self, INTERNAL, matches};
use crate::journal::Store;
use crate::lock;

/// Which name of a request a budget limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layer {
    /// The model as the consumer requests it: an alias, a routing model or an
    /// `internal/<provider>/<model>`.
    Downstream,
    /// The `<provider>/<model>` that answers.
    Upstream,
    /// The client whose key the request carries; it counts what downstream budgets count.
    Client,
}

impl Layer {
    fn name(self) -> &'static str {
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
    /// The share of its limit that a used-up window waits to be free again.
    free_again: f64,
    /// What to do past a limit instead of refusing requests.
    throttle: Option<Throttle>,
    spent: Mutex<Spent>,
}

/// What the requests of a budget cost, and whether that used up each window.
#[derive(Debug)]
struct Spent {
    /// What requests cost and when they finished, oldest first, as far back as the
    /// longest window.
    costs: VecDeque<(SystemTime, f64)>,
    /// Whether each window was used up when the last cost came.
    used_up: Vec<bool>,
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
    /// How long until the window takes requests again.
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
    /// The share of its limit that a used-up window waits to be free again; with 0, any
    /// money that is free will do.
    pub free_again: f64,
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
    /// Whether requests are refused or throttled: from when what they cost reaches the
    /// limit until the budget's share of it is free again.
    pub used_up: bool,
    /// How long until more of the limit is free: until enough of the oldest spending is
    /// older than the window. Once the window is used up, until it takes requests again.
    pub frees: Duration,
}

impl BudgetWindow {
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
            used_up: self.used_up,
            resets_in: Some(seconds(self.frees)),
            limit_usd: Some(self.limit),
            // A used-up window leaves nothing to spend, though it may have spent less than
            // its limit.
            left_usd: Some(if self.used_up {
                0.0
            } else {
                ((self.limit - self.spent) * 1e6).round() / 1e6
            }),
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
    /// Budgets from the configuration, for clients with these names, with a journal that
    /// keeps records for `records`, if not forever.
    pub(crate) fn new<'a>(
        config: &config::Budgets,
        names: impl Iterator<Item = &'a str> + Clone,
        records: Option<Duration>,
    ) -> Result<Self, String> {
        let free_again = config.free_again.unwrap_or(0.1);
        if !(0.0..1.0).contains(&free_again) {
            return Err(format!(
                "budgets: free_again = {free_again} is no share of a limit, from 0 to below 1"
            ));
        }
        let downstream = config.downstream.iter().map(|(pattern, budget)| {
            let limits = &budget.limits;
            Ledger::new(Layer::Downstream, pattern, limits, budget.chars_per_second, free_again)
        });
        // Upstream budgets keep to the providers' own limits: any money free will do.
        let upstream = config
            .upstream
            .iter()
            .map(|(pattern, limits)| Ledger::new(Layer::Upstream, pattern, limits, None, 0.0));
        let clients =
            (config.clients.iter()).map(
                |(pattern, limits)| match names.clone().any(|name| matches(pattern, name)) {
                    true => Ledger::new(Layer::Client, pattern, limits, None, free_again),
                    false => Err(format!(
                        "budget {pattern}: no client under [clients] has a name that it matches"
                    )),
                },
            );
        let budgets = Self {
            ledgers: downstream.chain(upstream).chain(clients).collect::<Result<_, _>>()?,
        };
        // After a restart, they count what the journal keeps, from twice their longest
        // window back.
        let longest = (budgets.ledgers.iter()).filter_map(|ledger| ledger.limits.last());
        match (records, longest.max_by_key(|(_, window, _)| *window)) {
            (Some(kept), Some((text, window, _))) if kept < 2 * *window => Err(format!(
                "database: keep is below twice {text}, the longest budget window, which budgets count back"
            )),
            _ => Ok(budgets),
        }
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

    /// Counts the spending from before slopfarm started, in the order the requests
    /// finished, from twice as far back as the longest window: what each window spent
    /// before tells whether it is still used up.
    pub(crate) async fn load(&self, store: &Store) -> Result<(), turso::Error> {
        let mut costs = store.costs(SystemTime::now() - 2 * self.horizon()).await?;
        costs.sort_by_key(|(_, _, finished, _)| *finished);
        for (layer, name, finished, usd) in costs {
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

    /// Whether a request may go ahead now: whether no budget that limits one of its
    /// names, each of a layer, has a window that is used up. Else the used-up budget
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
            ledger.charge(finished, usd);
        }
    }
}

impl Ledger {
    fn new(
        layer: Layer,
        pattern: &str,
        limits: &BTreeMap<String, f64>,
        chars_per_second: Option<f64>,
        free_again: f64,
    ) -> Result<Self, String> {
        if limits.is_empty() {
            return Err(format!("budget {pattern}: it has no window such as 1h"));
        }
        let mut limits = limits
            .iter()
            .map(
                |(text, &usd)| match config::duration(text).filter(|window| !window.is_zero()) {
                    Some(duration) if usd >= 0.0 => Ok((text.clone(), duration, usd)),
                    Some(_) => Err(format!("budget {pattern}: {usd} is no amount of USD")),
                    None => Err(format!("budget {pattern}: {text:?} is no window such as 1m, 10m or 1h")),
                },
            )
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
        let spent = Spent {
            costs: VecDeque::new(),
            used_up: vec![false; limits.len()],
        };
        Ok(Self {
            layer,
            pattern: pattern.to_owned(),
            limits,
            free_again,
            throttle,
            spent: Mutex::new(spent),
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

    /// Notes what a request cost when it finished. In each window, the oldest costs age
    /// out, which may leave it free again, and the cost may use it up. Spending older than
    /// the longest window is forgotten.
    fn charge(&self, finished: SystemTime, usd: f64) {
        let mut spent = lock(&self.spent);
        let Spent { costs, used_up } = &mut *spent;
        for ((_, window, limit), used_up) in self.limits.iter().zip(used_up) {
            let total = recent(costs, *window, finished).fold(0.0, |total, (_, cost)| total + cost);
            *used_up = self.used_up(self.used_up(*used_up, total, *limit), total + usd, *limit);
        }
        // Requests may finish in another order than they are charged.
        let at = costs.partition_point(|(at, _)| *at <= finished);
        costs.insert(at, (finished, usd));
        let horizon = self.horizon();
        while costs.front().is_some_and(|(at, _)| *at + horizon <= finished) {
            costs.pop_front();
        }
    }

    /// Whether a window is used up with this much spent in it, if it was before: from when
    /// what it spent reaches its limit until it is free again, so that a consumer who
    /// waits gets more than one request through.
    fn used_up(&self, was: bool, spent: f64, limit: f64) -> bool {
        spent >= limit || (was && spent >= self.again(limit))
    }

    /// The spending below which a used-up window is free again: its limit less the share
    /// `free_again` of it.
    fn again(&self, limit: f64) -> f64 {
        (1.0 - self.free_again) * limit
    }

    /// Each window as it stands.
    fn windows(&self, now: SystemTime) -> Vec<BudgetWindow> {
        let spent = lock(&self.spent);
        (self.limits.iter().zip(&spent.used_up))
            .map(|((text, window, limit), was)| {
                let recent = || recent(&spent.costs, *window, now);
                // From +0.0: a sum of no floats is -0.0, which consumers would see.
                let total = recent().fold(0.0, |total, (_, cost)| total + cost);
                // Since the last cost, spending only aged out, which may leave it free again.
                let used_up = self.used_up(*was, total, *limit);
                // More is free once enough of the oldest costs age out: any cost while the
                // window is not used up, else enough that it is free again.
                let free = if used_up { self.again(*limit) } else { total };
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
                    used_up,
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
            exceeded: windows.iter().any(|window| window.used_up),
            windows,
            chars_per_second: self.pace(),
            free_again: self.free_again,
            answering: throttle.is_some_and(|t| t.turn.available_permits() == 0),
            waiting: throttle.map_or(0, |t| t.waiting.load(Ordering::Relaxed)),
        }
    }

    /// Of the windows that are used up, the one that takes requests again last.
    fn exceeded(&self, now: SystemTime) -> Option<Exceeded> {
        (self.windows(now).into_iter())
            .filter(|window| window.used_up)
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

/// The costs that a window counts at `now`, oldest first.
fn recent(
    costs: &VecDeque<(SystemTime, f64)>,
    window: Duration,
    now: SystemTime,
) -> impl Iterator<Item = &(SystemTime, f64)> {
    costs.iter().filter(move |(at, _)| *at + window > now)
}

/// Calls `each` with every text of an answer or a chunk, and whether it is reasoning.
/// Reasoning counts once: slopfarm mirrors it to `reasoning_content`, and some providers
/// repeat it in `reasoning_details`.
pub(crate) fn texts(answer: &impl Serialize, each: &mut impl FnMut(&str, bool)) {
    fn walk(value: &Value, each: &mut impl FnMut(&str, bool)) {
        match value {
            Value::Object(fields) => {
                for (key, item) in fields {
                    match item {
                        _ if key == "reasoning_content" || key == "reasoning_details" => {}
                        Value::String(text) if TEXT_FIELDS.contains(&key.as_str()) => each(text, key == "reasoning"),
                        item => walk(item, each),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, each)),
            _ => {}
        }
    }
    if let Ok(value) = serde_json::to_value(answer) {
        walk(&value, each);
    }
}

/// The characters of text in an answer or a chunk.
fn text(answer: &impl Serialize) -> usize {
    let mut chars = 0;
    texts(answer, &mut |text, _| chars += text.chars().count());
    chars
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
        Budgets::new(&budgets, std::iter::empty(), None)
    }

    fn budgets(config: &[(&'static str, &[(&str, f64)])]) -> Budgets {
        downstream(config.iter().map(|(pattern, limits)| (*pattern, budget(limits, None)))).unwrap()
    }

    #[test]
    fn paced_text_is_every_text_that_an_answer_streams_once() {
        let piece = serde_json::json!({"choices": [{"index": 0, "delta": {
            "content": "ab", "reasoning": "cd", "reasoning_content": "cd",
            "reasoning_details": [{"type": "reasoning.text", "text": "cd"}],
            "tool_calls": [{"index": 0, "type": "custom", "custom": {"name": "shell", "input": "ef"}}],
            "audio": {"data": "AAAA", "transcript": "gh"}}}]});
        assert_eq!(text(&piece), 8);
    }

    #[test]
    fn windows() {
        let wrong = |budget| downstream([("m", budget)]).is_err();
        assert!(wrong(budget(&[("1w", 1.0)], None)));
        assert!(wrong(budget(&[("0m", 1.0)], None)), "a window takes some time");
        assert!(wrong(budget(&[("1m", 1.0)], Some(0.0))), "no pace");
        assert!(wrong(budget(&[], Some(10.0))), "no window");
        let clients = config::Budgets {
            clients: BTreeMap::from([("gust".to_owned(), BTreeMap::from([("1d".to_owned(), 1.0)]))]),
            ..Default::default()
        };
        let error = Budgets::new(&clients, ["guest"].into_iter(), None).unwrap_err();
        assert!(error.contains("no client"), "{error}");
        // The journal keeps what they count after a restart.
        let days = |days: u64| Some(Duration::from_secs(days * 86_400));
        let month = budget(&[("1h", 1.0), ("30d", 9.0)], None);
        let downstream = config::Budgets {
            downstream: BTreeMap::from([("m".to_owned(), month)]),
            ..Default::default()
        };
        let kept = |records| Budgets::new(&downstream, std::iter::empty(), records).map(|_| ());
        assert_eq!((kept(None), kept(days(60))), (Ok(()), Ok(())));
        let error = kept(days(59)).unwrap_err();
        assert!(error.contains("below twice 30d"), "{error}");
        let share = |free_again| {
            let budgets = config::Budgets {
                free_again: Some(free_again),
                ..Default::default()
            };
            Budgets::new(&budgets, std::iter::empty(), None).is_ok()
        };
        assert!(share(0.0) && share(0.5));
        assert!(!share(1.0) && !share(-0.1) && !share(f64::NAN));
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
    fn costs_count_by_when_they_finished_whatever_their_order() {
        let budgets = budgets(&[("smart", &[("1m", 1.0)])]);
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = |seconds: u64| t0 + Duration::from_secs(seconds);
        budgets.charge(Layer::Downstream, "smart", at(30), 0.5);
        // A request that finished earlier is charged after a later one; a minute on, it has
        // left the window, which holds 0.95 of 1 USD.
        budgets.charge(Layer::Downstream, "smart", at(5), 0.4);
        budgets.charge(Layer::Downstream, "smart", at(66), 0.45);
        assert!(budgets.admit([(Layer::Downstream, "smart")], at(66)).is_ok());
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
            "only without the first two costs is a tenth of it free"
        );
        assert!(budgets.limits(Layer::Upstream, "smart", t0).is_empty());
    }

    #[test]
    fn a_used_up_window_takes_requests_again_once_its_share_is_free() {
        let one = || BTreeMap::from([("1m".to_owned(), 1.0)]);
        let config = config::Budgets {
            free_again: Some(0.5),
            upstream: BTreeMap::from([("up".to_owned(), one())]),
            downstream: BTreeMap::from([("down".to_owned(), budget(&[("1m", 1.0)], None))]),
            clients: BTreeMap::from([("guest".to_owned(), one())]),
        };
        let budgets = Budgets::new(&config, ["guest"].into_iter(), None).unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = |seconds: u64| t0 + Duration::from_secs(seconds);
        let names = [
            (Layer::Upstream, "up"),
            (Layer::Downstream, "down"),
            (Layer::Client, "guest"),
        ];
        for (layer, name) in names {
            for (seconds, usd) in [(0, 0.25), (10, 0.25), (20, 0.625)] {
                budgets.charge(layer, name, at(seconds), usd);
            }
        }
        let wait = |(layer, name), seconds| {
            let exceeded = budgets.admit([(layer, name)], at(seconds)).err();
            exceeded.map(|exceeded| exceeded.retry.as_secs())
        };
        // 1.125 of 1 USD: an upstream budget takes requests again once the first cost ages
        // out, the others once half of the limit is free, without the last cost.
        let waits: Vec<_> = names.into_iter().map(|name| wait(name, 30)).collect();
        assert_eq!(waits, [Some(30), Some(50), Some(50)]);
        let waits: Vec<_> = names.into_iter().map(|name| wait(name, 65)).collect();
        assert_eq!(waits, [None, Some(15), Some(15)], "0.875 USD");
        let limit = &budgets.limits(Layer::Downstream, "down", at(65))[0];
        assert_eq!(
            (limit.used, limit.used_up, limit.left_usd, limit.resets_in),
            (0.875, true, Some(0.0), Some(15)),
            "nothing is left to spend"
        );
        let status = budgets.status(at(65));
        let shares: Vec<_> = status.iter().map(|b| (b.free_again, b.exceeded)).collect();
        assert_eq!(shares, [(0.5, true), (0.0, false), (0.5, true)]);

        // Once it was free again, a cost uses it up only at the limit.
        budgets.charge(Layer::Downstream, "down", at(85), 0.75);
        assert_eq!(wait((Layer::Downstream, "down"), 85), None);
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
            ..Default::default()
        };
        let budgets = Budgets::new(&config, ["guest", "me"].into_iter(), None).unwrap();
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
