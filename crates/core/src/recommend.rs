//! The routing models `slopfarm/recommended-option` and
//! `slopfarm/dangerously-skip-refusals`. Each picks among the models of the providers
//! that name it, of those that Artificial Analysis scores at their best setting: at least a
//! floor, 29 by default, for the recommended option, whatever the score for the other. A
//! model that Artificial Analysis does not list counts if it is rated like one it lists.
//! A new conversation gets one at random of the free models and those on a plan, or of
//! the free models and those paid by use while none on a plan can answer. A model's chance falls with how far
//! it is from the best value: what a request is expected to cost on it, with 5 points of
//! score worth twice the cost. A request costs its input at the provider's price for
//! cached input, and an answer as long as the model's answers of the last 7 days on
//! average, at its price for output. The chance falls again with how far the model is
//! from its provider's frontier of score and cost, and grows towards a preferred score if
//! one is set.
//! A model's best setting is the one that Artificial Analysis measured with the highest
//! score, the cheaper of two, of those its provider can run. A model runs there, at the
//! nearest effort its provider takes, unless the consumer asks for an effort: then at that
//! one, or the nearest its provider takes.
//! A conversation keeps the model that answered it while the provider's prompt cache
//! lasts; after that it gets a new pick.
//! Requests take at most 350,000 tokens of input, and go only to models that take their
//! images, audio and files. Answers name the model the same
//! whichever provider answers, and count against the budgets of the routing model and of
//! the client what they cost; a free model's at its list price. Each routing model has its
//! own catalog and pins.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering as Atomic};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use slopfarm_downstream::{Error, StatusCode};
use slopfarm_types::{Model, ReasoningEffort, Value};
use slopfarm_upstream::{Capabilities, Feature, Offer, Price, Wire};

use crate::benchmarks::{Benchmark, BenchmarkStatus, Benchmarks};
use crate::budget::{Budgets, Layer};
use crate::cache::{Cache, Fetch};
use crate::config::Rating;
use crate::cooldown::Cooldowns;
use crate::gateway::{Provider, Routed, Target, advertise, input, media};
use crate::journal::Store;
use crate::lists::Lists;
use crate::lock;
use crate::pricing::{Prices, plan_share};
use crate::quota::Quotas;

/// A routing model: a name below `slopfarm/` that picks a provider's model for each
/// conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum RoutingModel {
    /// The best models for the money.
    #[serde(rename = "slopfarm/recommended-option")]
    Recommended,
    /// The models of providers that answer what other models refuse, whatever they score.
    #[serde(rename = "slopfarm/dangerously-skip-refusals")]
    SkipRefusals,
}

impl RoutingModel {
    pub const ALL: [Self; 2] = [Self::Recommended, Self::SkipRefusals];

    pub fn name(self) -> &'static str {
        match self {
            Self::Recommended => "slopfarm/recommended-option",
            Self::SkipRefusals => "slopfarm/dangerously-skip-refusals",
        }
    }
}

/// The most tokens of input a request may take; models must take at least as many.
const MAX_INPUT_TOKENS: u64 = 350_000;
/// How long a conversation keeps its model after its last answer: the shortest common
/// life of a prompt cache, such as Anthropic's and OpenAI's 5 minutes.
const PINNED: Duration = Duration::from_secs(5 * 60);
/// How many points below the preferred score a model's chance starts to grow.
const NEAR: f64 = 5.0;
/// How many points of score count as much as twice the cost.
const POINTS: f64 = 5.0;
/// How old the catalog may get before it is built again.
const CURRENT: Duration = Duration::from_secs(10 * 60);
/// How soon the catalog is built again while a provider's model list is missing.
const RETRY: Duration = Duration::from_secs(60);
/// How long the start waits for the first catalog.
const BUILD: Duration = Duration::from_secs(60);
/// What an image, audio or file part counts as, in tokens. Providers document 765 to 2,645
/// tokens for an image of 1920 by 1080 pixels; seen live on 2026-12-09, it took 968 at
/// DeepSeek V4.1 Flash and 2,042 at Nemotron 3.5 Super VL.
const MEDIA_TOKENS: u64 = 1_600;
/// How far back answers count for how long a model's answers are.
const ANSWERS: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Efforts from the least to the most.
const EFFORTS: [ReasoningEffort; 7] = [
    ReasoningEffort::None,
    ReasoningEffort::Minimal,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::Xhigh,
    ReasoningEffort::Max,
];
/// Ratings that count unless the configuration rates the model itself: Muse Spark 1.3
/// does worse in use than its score says.
static RATINGS: [(&str, Rating); 1] = [(
    "muse-spark-1.3",
    Rating {
        like: None,
        points: -6.0,
        effort: None,
    },
)];

/// How the requests to a model are paid, cheapest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Free,
    /// By a subscription, such as OpenCode Go.
    Plan,
    /// By use.
    Usage,
}

/// A provider's model that a routing model may pick.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub provider: Arc<str>,
    pub model: String,
    /// The effort its best setting runs at, or its rating's, sent unless the consumer asks
    /// for one; `None` for the model's default, which sends none.
    pub effort: Option<ReasoningEffort>,
    /// The efforts its provider takes, if it says.
    pub efforts: Option<Vec<ReasoningEffort>>,
    pub tier: Tier,
    /// What a million tokens count against budgets on this target, in USD: at its price,
    /// else at Artificial Analysis's, times its share of a plan and its cost multiplier;
    /// `None` if neither says.
    pub rates: Option<Price>,
    /// How many tokens the model's answers took on average over the last 7 days, at any
    /// provider; every model's average if it has none, and 0 while there are none.
    pub answer: f64,
    pub intelligence: f64,
    /// Artificial Analysis's name of the model and its best setting, such as
    /// `Gemini 4 Argon (High)`; for a rated model, with the rating's points, such as
    /// `GLM-5.3 (Max) -2` for one rated like GLM-5.3.
    pub benchmark: String,
    /// The model's name at every provider, spelled like Artificial Analysis's slugs, such
    /// as `kimi-k3-1-pro`.
    pub name: String,
    /// For a free model, the list price that its answers count at against the budgets of
    /// the routing model and of the client: Artificial Analysis's. Other models count what
    /// their answers cost.
    pub price: Option<Price>,
    /// What the model lacks beyond what its provider lacks.
    pub lacks: Vec<Feature>,
}

impl Candidate {
    pub fn target(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

/// How high an effort is; `None` for one that slopfarm does not know.
fn level(effort: &ReasoningEffort) -> Option<usize> {
    EFFORTS.iter().position(|e| e == effort)
}

/// The effort to send for one that a request asks for: the nearest that the provider
/// lists, the lower of two, or the one asked for if it lists none; `None` for an effort
/// that slopfarm does not know.
fn nearest(listed: Option<&[ReasoningEffort]>, asked: &ReasoningEffort) -> Option<ReasoningEffort> {
    let wanted = level(asked)?;
    let listed = (listed.into_iter().flatten()).filter_map(|effort| Some((effort, level(effort)?)));
    let nearest = listed.min_by_key(|(_, at)| (at.abs_diff(wanted), *at));
    Some(nearest.map_or(asked, |(effort, _)| effort).clone())
}

/// A benchmark's score; none counts as the lowest.
fn score(benchmark: &Benchmark) -> f64 {
    benchmark.intelligence.unwrap_or(f64::NEG_INFINITY)
}

/// The benchmarks by model key, with the effort of the setting each measured: those of
/// the latest list, else those listed before.
fn by_model(benchmarks: &[Benchmark]) -> HashMap<String, Vec<(&Benchmark, Option<ReasoningEffort>)>> {
    let mut models: HashMap<_, Vec<_>> = HashMap::new();
    for b in benchmarks {
        if let Some((key, effort)) = measured(&b.name, &b.slug) {
            models.entry(key).or_default().push((b, effort));
        }
    }
    for measured in models.values_mut() {
        if measured.iter().any(|(b, _)| b.current) {
            measured.retain(|(b, _)| b.current);
        }
    }
    models
}

/// The model key of a benchmark and the effort of its setting, `None` for the model's
/// default, from the last parenthesis of its name, such as "Gemini 4 Argon (Medium)" with
/// the slug `gemini-4-argon-medium`. The slug loses the setting only where it ends with
/// it and the model's name does not: the top setting's slug has none, and "Qwen4 Max"
/// names no setting. Reasoning off is the effort `none`. `None` for a setting that no
/// request can ask for: two at once, or reasoning on without an effort, since hybrid
/// models differ in how to turn it on.
fn measured(name: &str, slug: &str) -> Option<(String, Option<ReasoningEffort>)> {
    let (model, label) = match name.rsplit_once('(') {
        Some((model, rest)) => (model, rest.split_once(')').map(|(label, _)| label)),
        None => (name, None),
    };
    let words: Vec<String> = label
        .into_iter()
        .flat_map(|l| l.split(','))
        .map(|w| w.trim().to_lowercase())
        .collect();
    let settings: Vec<&String> = words
        .iter()
        .filter(|w| {
            [
                "minimal",
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "reasoning",
                "non-reasoning",
            ]
            .contains(&w.as_str())
        })
        .collect();
    let (effort, word) = match settings.as_slice() {
        [] => (None, None),
        [word] => match word.as_str() {
            "reasoning" => return None,
            "non-reasoning" => (Some(ReasoningEffort::None), Some(*word)),
            effort => (Some(ReasoningEffort::from(effort)), Some(*word)),
        },
        _ => return None,
    };
    let slug = (word.map(|word| format!("-{word}")))
        .filter(|suffix| !key(model.trim()).ends_with(suffix))
        .and_then(|suffix| slug.strip_suffix(&suffix))
        .unwrap_or(slug);
    Some((key(slug), effort))
}

/// A model name as a key that a provider's name and Artificial Analysis's slug share:
/// the last path segment in lower case, with `-` for `.`, `_` and spaces, without
/// OpenRouter's `:free`, OpenCode's `-free`, the `-contributor` of variants that train on
/// requests, and the date that Artificial Analysis gives some versions, such as
/// `deepseek-v4-1-flash-1017`.
fn key(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or(name);
    let key = last.to_lowercase().replace(['.', '_', ' '], "-");
    let key = key
        .strip_suffix(":free")
        .or_else(|| key.strip_suffix("-free"))
        .unwrap_or(&key);
    let key = key.strip_suffix("-contributor").unwrap_or(key);
    match key.rsplit_once('-') {
        Some((model, date)) if date.len() == 4 && date.bytes().all(|b| b.is_ascii_digit()) => model,
        _ => key,
    }
    .to_owned()
}

/// A provider's models, with how its requests count against budgets.
#[derive(Debug)]
struct Seller {
    provider: Arc<str>,
    /// Whether the provider is paid by a subscription.
    plan: bool,
    /// The cost multiplier that applies to its requests.
    multiplier: f64,
    /// Its models, priced as budgets price them.
    offers: Vec<Offer>,
}

/// The providers' models that take 350,000 tokens and that Artificial Analysis scores
/// at least `floor` at their best setting: of the settings it measured that the provider
/// can run, the one with the highest score, the cheaper of two. A setting runs at the nearest
/// effort that the provider's list names, at any effort if the list names none, and at
/// a provider that takes no effort only if it is the model's default. A rated model that
/// Artificial Analysis does not score has the settings of the model it is rated like,
/// with its points added; a rating that names no model adds them to the model's own.
/// The `ratings` of the configuration replace the [`RATINGS`] of the same models.
fn catalog(
    benchmarks: &[Benchmark],
    ratings: &BTreeMap<String, Rating>,
    floor: Option<f64>,
    sellers: &[Seller],
) -> Vec<Candidate> {
    let scored = by_model(benchmarks);
    let ratings: HashMap<_, _> = (RATINGS.iter().map(|(model, rating)| (key(model), rating)))
        .chain(ratings.iter().map(|(model, rating)| (key(model), rating)))
        .collect();
    let mut candidates = Vec::new();
    for seller in sellers {
        for offer in &seller.offers {
            let name = key(&offer.model);
            let rating = ratings.get(&name).copied();
            let like = rating.and_then(|r| r.like.as_deref());
            // A model's own scores count before those of one it is rated like, with the
            // points of a rating that names none.
            let Some((measured, rating)) = (match (scored.get(&name), like) {
                (Some(own), Some(_)) => Some((own, None)),
                (Some(own), None) => Some((own, rating)),
                (None, like) => like.and_then(|like| scored.get(&key(like))).map(|like| (like, rating)),
            }) else {
                continue;
            };
            if offer.context.is_some_and(|context| context < MAX_INPUT_TOKENS) {
                continue;
            }
            let runs = |effort: &Option<ReasoningEffort>| match (effort, offer.efforts.as_deref()) {
                (None, _) => Some(None),
                (Some(_), Some([])) => None,
                (Some(effort), listed) => nearest(listed, effort).map(Some),
            };
            let settings = measured
                .iter()
                .filter_map(|(benchmark, effort)| Some((*benchmark, runs(effort)?)));
            let best = settings.max_by(|(a, _), (b, _)| {
                score(a)
                    .total_cmp(&score(b))
                    .then(by_cost(b.cost_per_task, a.cost_per_task))
            });
            let points = rating.map_or(0.0, |r| r.points);
            let over = |score: f64| floor.is_none_or(|floor| score + points >= floor);
            if let Some((benchmark, effort)) = best.filter(|(benchmark, _)| benchmark.intelligence.is_some_and(over)) {
                // A rating's effort runs like a measured one.
                let rated = rating
                    .and_then(|r| r.effort.clone())
                    .and_then(|effort| runs(&Some(effort)));
                candidates.push(seller.priced(offer, name, benchmark, rated.unwrap_or(effort), rating));
            }
        }
    }
    candidates
}

impl Seller {
    /// One of its models as a candidate at a setting that Artificial Analysis measured, of
    /// the model itself or of the one it is rated like.
    fn priced(
        &self,
        offer: &Offer,
        name: String,
        benchmark: &Benchmark,
        effort: Option<ReasoningEffort>,
        rating: Option<&Rating>,
    ) -> Candidate {
        let tier = match offer.price {
            Some(price) if price.input == 0.0 && price.output == 0.0 => Tier::Free,
            _ if self.plan || offer.plan_share.is_some() => Tier::Plan,
            _ => Tier::Usage,
        };
        let share = offer.plan_share.unwrap_or(1.0) * self.multiplier;
        let rates = (offer.price.or(benchmark.price)).map(|p| Price {
            input: p.input * share,
            output: p.output * share,
            cached_input: p.cached_input.map(|cached| cached * share),
        });
        // A model rated like another has no list price of its own at Artificial Analysis.
        let own = rating.is_none_or(|r| r.like.is_none());
        let price = (benchmark.price).filter(|p| tier == Tier::Free && own && p.input + p.output > 0.0);
        let points = rating.map_or(0.0, |r| r.points);
        Candidate {
            provider: self.provider.clone(),
            model: offer.model.clone(),
            effort,
            efforts: offer.efforts.clone(),
            tier,
            rates,
            answer: 0.0,
            intelligence: benchmark.intelligence.unwrap_or_default() + points,
            benchmark: match rating {
                Some(_) => format!("{} {points:+}", benchmark.name),
                None => benchmark.name.clone(),
            },
            name,
            price,
            lacks: offer.lacks.clone(),
        }
    }
}

/// Lower costs first; an unknown cost after every known one.
fn by_cost(a: Option<f64>, b: Option<f64>) -> Ordering {
    a.unwrap_or(f64::INFINITY).total_cmp(&b.unwrap_or(f64::INFINITY))
}

/// What a request with `tokens` of input is expected to count against budgets on a
/// candidate, in USD: the input as read from the provider's cache, as it is for the rest
/// of a conversation, which keeps its model; and an answer of the model's average length.
fn expected(candidate: &Candidate, tokens: u64) -> Option<f64> {
    let rates = candidate.rates?;
    let cached = rates.cached_input.unwrap_or(rates.input);
    Some((tokens as f64 * cached + candidate.answer * rates.output) / 1e6)
}

/// How many tokens a model's answers take on average, by its name at every provider, from
/// their sums by the provider's name of the model: every model's average for one without
/// answers, and 0 while there are none.
fn lengths(answers: Vec<(String, u64, u64)>) -> impl Fn(&str) -> f64 {
    let mut by_name: HashMap<String, (u64, u64)> = HashMap::new();
    for (model, tokens, count) in answers {
        let sum = by_name.entry(key(&model)).or_default();
        sum.0 += tokens;
        sum.1 += count;
    }
    let all = (by_name.values()).fold((0, 0), |(tokens, count), sum| (tokens + sum.0, count + sum.1));
    move |name| {
        let (tokens, count) = by_name.get(name).copied().unwrap_or(all);
        tokens as f64 / count.max(1) as f64
    }
}

/// Whether a candidate can answer now, and if not, why and until when.
#[derive(Debug, Clone, PartialEq)]
pub enum Usability {
    Usable,
    Unusable { until: Option<SystemTime>, reason: String },
}

/// Every candidate with whether it can answer now: those that can, free ones first, then
/// those on a plan, then those paid by use, each the cheapest first for a request with
/// `tokens` of input; then the others, so that the last is the one that can answer again
/// soonest. One that does not say when counts as the latest.
fn order<'a>(
    candidates: impl IntoIterator<Item = &'a Candidate>,
    usability: impl Fn(&Candidate) -> Usability,
    tokens: u64,
) -> Vec<(&'a Candidate, Usability)> {
    let better = |a: &Candidate, b: &Candidate| {
        (a.tier.cmp(&b.tier))
            .then(by_cost(expected(a, tokens), expected(b, tokens)))
            .then(b.intelligence.total_cmp(&a.intelligence))
            .then_with(|| a.target().cmp(&b.target()))
    };
    let mut ordered: Vec<_> = candidates.into_iter().map(|c| (c, usability(c))).collect();
    ordered.sort_by(|(a, x), (b, y)| match (x, y) {
        (Usability::Usable, Usability::Usable) => better(a, b),
        (Usability::Usable, _) => Ordering::Less,
        (_, Usability::Usable) => Ordering::Greater,
        (Usability::Unusable { until: s, .. }, Usability::Unusable { until: t, .. }) => {
            (t.is_none(), t).cmp(&(s.is_none(), s)).then_with(|| better(a, b))
        }
    });
    ordered
}

/// How a model's chance falls with its distance from another in doublings of cost:
/// hardly for a little, to half for one, to a fifth for two, a tenth for three.
fn falloff(doublings: f64) -> f64 {
    1.0 / (1.0 + doublings.powi(2))
}

/// How a model's chance grows with its score towards the preferred one, if one is set:
/// from 5 points below it to 4 times at it and above, and a little more near it.
fn preferred(score: f64, preference: Option<f64>) -> f64 {
    preference.map_or(1.0, |preference| {
        let x = (score - preference) / NEAR;
        1.0 + 3.0 / (1.0 + (-6.0 * x - 3.0).exp()) + (-x * x).exp() / 2.0
    })
}

/// Which ordered candidates a new conversation may get: of those that can answer, the
/// free ones and those of the first tier that is not free.
fn pickable(ordered: &[(&Candidate, Usability)]) -> impl Fn(&Candidate, &Usability) -> bool {
    let paid = (ordered.iter())
        .filter(|(c, u)| *u == Usability::Usable && c.tier != Tier::Free)
        .map(|(c, _)| c.tier)
        .min();
    move |c, u| *u == Usability::Usable && (c.tier == Tier::Free || Some(c.tier) == paid)
}

/// The chance of each ordered candidate that a new conversation with `tokens` of input
/// gets it, of those it may get. A model's chance falls with how far it is from the best
/// value, in doublings of cost, where 5 points of score count as twice the cost; and again
/// with how far it is from its provider's frontier of score and cost, since models off it
/// waste the provider's limits: with how many doublings it costs more than the cheapest
/// of its provider's that scores as high, and with how many points it scores less than
/// the best of its provider's that costs no more. It grows towards the `preference`. A
/// model that costs nothing counts at half the cheapest that costs something, rather than
/// infinitely cheap.
fn chances(ordered: &[(&Candidate, Usability)], tokens: u64, preference: Option<f64>) -> Vec<f64> {
    let pickable = pickable(ordered);
    let group: Vec<&Candidate> = (ordered.iter())
        .filter(|(c, u)| pickable(c, u))
        .map(|(c, _)| *c)
        .collect();
    if group.is_empty() {
        return vec![0.0; ordered.len()];
    }
    let least = (group.iter())
        .filter_map(|c| expected(c, tokens))
        .filter(|cost| *cost > 0.0)
        .reduce(f64::min);
    let cost = |c: &Candidate| {
        let cost = expected(c, tokens)?;
        Some(least.filter(|_| cost == 0.0).map_or(cost, |least| least / 2.0))
    };
    // Doublings of cost; costs are all 0 or none is.
    let log = |cost: f64| if cost > 0.0 { cost.log2() } else { 0.0 };
    let value = |c: &Candidate, cost: f64| log(cost) - c.intelligence / POINTS;
    let best = (group.iter()).filter_map(|c| Some(value(c, cost(c)?))).reduce(f64::min);
    let weight = |c: &Candidate| {
        let (Some(own), Some(best)) = (cost(c), best) else {
            // Without a price, it has a chance only if no model has one.
            return if best.is_none() {
                preferred(c.intelligence, preference)
            } else {
                0.0
            };
        };
        let peers = || {
            (group.iter())
                .filter(|o| o.provider == c.provider)
                .filter_map(|o| Some((o.intelligence, cost(o)?)))
        };
        let frontier_cost =
            (peers().filter(|(score, _)| *score >= c.intelligence)).fold(own, |low, (_, cost)| low.min(cost));
        let frontier_score =
            (peers().filter(|(_, cost)| *cost <= own)).fold(c.intelligence, |high, (score, _)| high.max(score));
        falloff(value(c, own) - best)
            * falloff(log(own) - log(frontier_cost))
            * falloff((frontier_score - c.intelligence) / POINTS)
            * preferred(c.intelligence, preference)
    };
    let weights: Vec<f64> = (ordered.iter())
        .map(|(c, u)| if pickable(c, u) { weight(c) } else { 0.0 })
        .collect();
    let total: f64 = weights.iter().sum();
    weights.into_iter().map(|w| w / total).collect()
}

/// The candidates to try in order for a request with `tokens` of input: the pinned one
/// while a new conversation may get it, else one picked at random by [`chances`]; then
/// the others as [`order`] has them.
fn rank<'a>(
    candidates: impl IntoIterator<Item = &'a Candidate>,
    usability: impl Fn(&Candidate) -> Usability,
    tokens: u64,
    preference: Option<f64>,
    pinned: Option<&str>,
    random: u64,
) -> Vec<&'a Candidate> {
    let ordered = order(candidates, usability, tokens);
    let mut left = random as f64 / u64::MAX as f64;
    let picked = (chances(&ordered, tokens, preference).into_iter()).position(|chance| {
        left -= chance;
        left < 0.0
    });
    let pickable = pickable(&ordered);
    let kept = (ordered.iter()).position(|(c, u)| pickable(c, u) && pinned == Some(c.target().as_str()));
    let mut ranked: Vec<&Candidate> = ordered.iter().map(|(c, _)| *c).collect();
    if let Some(at) = kept.or(picked) {
        let chosen = ranked.remove(at);
        ranked.insert(0, chosen);
    }
    ranked
}

/// About how many tokens of input a request takes: one for four ASCII characters or for
/// any other character, and 1,600 for each image, audio or file part.
fn input_tokens(request: &impl Serialize) -> u64 {
    fn tokens(value: &Value) -> u64 {
        match value {
            Value::String(text) => {
                let ascii = text.bytes().filter(u8::is_ascii).count() as u64;
                ascii.div_ceil(4) + text.chars().filter(|c| !c.is_ascii()).count() as u64
            }
            Value::Array(items) => items.iter().map(tokens).sum(),
            Value::Object(fields) => fields
                .iter()
                .map(|(name, value)| match name.as_str() {
                    "image_url" | "input_audio" | "file" => MEDIA_TOKENS,
                    _ => tokens(value),
                })
                .sum(),
            _ => 0,
        }
    }
    serde_json::to_value(request).map_or(0, |value| tokens(&value))
}

/// Which target each conversation keeps, and since when.
#[derive(Debug, Default)]
struct Pins(Mutex<HashMap<u64, (String, SystemTime)>>);

impl Pins {
    fn get(&self, conversation: u64, now: SystemTime) -> Option<String> {
        let pins = lock(&self.0);
        let (target, since) = pins.get(&conversation)?;
        (now.duration_since(*since).unwrap_or_default() < PINNED).then(|| target.clone())
    }

    fn set(&self, conversation: u64, target: String, now: SystemTime) {
        let mut pins = lock(&self.0);
        pins.retain(|_, (_, since)| now.duration_since(*since).unwrap_or_default() < PINNED);
        pins.insert(conversation, (target, now));
    }

    /// How many conversations keep each target now.
    fn count(&self, now: SystemTime) -> HashMap<String, usize> {
        let mut count = HashMap::new();
        for (target, since) in lock(&self.0).values() {
            if now.duration_since(*since).unwrap_or_default() < PINNED {
                *count.entry(target.clone()).or_default() += 1;
            }
        }
        count
    }
}

/// A routing model, for the gateway and the dashboard.
#[derive(Debug, Clone)]
pub struct Recommender(Arc<Inner>);

/// What every routing model reads, shared with the gateway.
#[derive(Debug, Clone)]
pub(crate) struct Shared {
    pub(crate) prices: Prices,
    pub(crate) benchmarks: Benchmarks,
    /// Ratings of models, by model name.
    pub(crate) ratings: BTreeMap<String, Rating>,
    /// The score that the recommended option's models must have at least.
    pub(crate) floor: f64,
    /// A score that the routing models prefer, if set.
    pub(crate) preference: Option<f64>,
    pub(crate) quotas: Arc<Quotas>,
    /// The model list of each provider.
    pub(crate) models: Arc<Lists<Vec<Model>>>,
    pub(crate) budgets: Arc<Budgets>,
    pub(crate) cooldowns: Arc<Cooldowns>,
    /// Where how long answers are is.
    pub(crate) store: Store,
}

#[derive(Debug)]
struct Inner {
    model: RoutingModel,
    /// The providers that name it.
    providers: Vec<Arc<Provider>>,
    shared: Shared,
    catalog: Arc<Cache<Arc<Catalog>>>,
    pins: Pins,
    /// The input tokens of the latest request, for the dashboard.
    tokens: AtomicU64,
}

#[derive(Debug, Default)]
struct Catalog {
    candidates: Vec<Candidate>,
    /// Why the benchmarks or how long answers are could not be read, and the ratings
    /// that name no benchmark.
    errors: Vec<String>,
}

/// A routing model as it stands.
#[derive(Debug, Clone)]
pub struct RecommendedStatus {
    /// When the candidates were worked out.
    pub built: Option<SystemTime>,
    /// Why the benchmarks, how long answers are or providers' lists could not be read,
    /// and the ratings that name no benchmark.
    pub errors: Vec<String>,
    /// The input tokens of the latest request, which the order is for.
    pub tokens: u64,
    /// Every candidate in the order that a conversation tries them after its pick, for a
    /// request with that input.
    pub candidates: Vec<CandidateStatus>,
}

#[derive(Debug, Clone)]
pub struct CandidateStatus {
    pub candidate: Candidate,
    /// The input it takes, as model lists name it: text, and media such as `image`.
    pub input: Vec<&'static str>,
    pub usability: Usability,
    /// What a request with that input is expected to count against budgets, in USD.
    pub expected: Option<f64>,
    /// The chance that a new conversation gets it.
    pub chance: f64,
    /// How many conversations keep it now.
    pub conversations: usize,
}

impl Recommender {
    /// The routing model `model` over the providers that name it.
    pub(crate) fn new(model: RoutingModel, providers: Vec<Arc<Provider>>, shared: Shared) -> Self {
        Self(Arc::new(Inner {
            model,
            providers,
            shared,
            catalog: Cache::new(None, UNIX_EPOCH),
            pins: Pins::default(),
            tokens: AtomicU64::default(),
        }))
    }

    pub fn model(&self) -> RoutingModel {
        self.0.model
    }

    /// The score that its models must have at least at their best setting: the configured
    /// floor for the recommended option; `None` for any score.
    pub fn floor(&self) -> Option<f64> {
        match self.0.model {
            RoutingModel::Recommended => Some(self.0.shared.floor),
            RoutingModel::SkipRefusals => None,
        }
    }

    /// A score that the routing models prefer, if set.
    pub fn preference(&self) -> Option<f64> {
        self.0.shared.preference
    }

    /// Its entry in the model list of a client with a budget or without, with the input it
    /// takes: the tokens, and the media that some of the client's candidates take.
    pub(crate) fn listed(&self, budgeted: bool) -> Model {
        let mut model = Model::new(self.0.model.name(), "slopfarm");
        model.extra.insert("context_length".into(), MAX_INPUT_TOKENS.into());
        let (_, catalog) = self.catalog();
        let candidates: Vec<_> = (self.candidates(&catalog, budgeted))
            .filter_map(|c| self.capabilities(c))
            .collect();
        advertise(&mut model, &candidates);
        model
    }

    /// The candidates of a client: with a budget, those whose cost the budget can count.
    fn candidates<'a>(&self, catalog: &'a Catalog, budgeted: bool) -> impl Iterator<Item = &'a Candidate> {
        (catalog.candidates.iter()).filter(move |c| !budgeted || self.countable(c))
    }

    /// The targets to try for a request of a conversation that asks for an effort, or for
    /// none, in order.
    pub(crate) fn route(
        &self,
        request: &impl Wire,
        conversation: Option<u64>,
        asked: Option<ReasoningEffort>,
        budgeted: bool,
    ) -> Result<Vec<Target>, Error> {
        let name = self.0.model.name();
        let tokens = input_tokens(request);
        if tokens > MAX_INPUT_TOKENS {
            let mut error = Error::bad_request(format!(
                "the input takes about {tokens} tokens; {name} takes at most {MAX_INPUT_TOKENS}"
            ))
            .with_code("context_length_exceeded");
            error.body.param = Some("messages".into());
            return Err(error);
        }
        self.0.tokens.store(tokens, Atomic::Relaxed);
        let (_, catalog) = self.catalog();
        let mut candidates: Vec<_> = self.candidates(&catalog, budgeted).collect();
        // A request with images, audio or files goes only to the models that take them.
        for feature in media(request) {
            let some = !candidates.is_empty();
            candidates.retain(|c| self.capabilities(c).is_some_and(|c| c.supports(feature)));
            if some && candidates.is_empty() {
                let mut error =
                    Error::bad_request(format!("no model for {name} takes {feature}")).with_code("unsupported_feature");
                error.body.param = Some(feature.to_string());
                return Err(error);
            }
        }
        let now = SystemTime::now();
        let pinned = conversation.and_then(|c| self.0.pins.get(c, now));
        let ranked = rank(
            candidates,
            |c| self.usability(c, now),
            tokens,
            self.preference(),
            pinned.as_deref(),
            getrandom::u64().unwrap_or_default(),
        );
        if ranked.is_empty() {
            let errors = self.errors(&catalog).join("; ");
            let over = self
                .floor()
                .map_or(String::new(), |floor| format!(" of at least {floor}"));
            let left_out = match budgeted {
                true => " Models whose cost the client's budget cannot count are left out.",
                false => "",
            };
            let message = format!(
                "no model for {name} has a score{over} and takes {MAX_INPUT_TOKENS} tokens.{left_out} {errors}"
            );
            return Err(
                Error::new(StatusCode::SERVICE_UNAVAILABLE, "server_error", message).with_code("no_model_available")
            );
        }
        Ok(ranked
            .into_iter()
            .filter_map(|c| {
                Some(Target {
                    provider: self.provider(&c.provider)?.clone(),
                    model: c.model.clone(),
                    lacks: c.lacks.clone(),
                    routed: Some(Routed {
                        // An effort that slopfarm does not know counts as none asked for.
                        effort: (asked.as_ref().and_then(|asked| nearest(c.efforts.as_deref(), asked)))
                            .or_else(|| c.effort.clone()),
                        name: c.name.clone(),
                        price: c.price,
                    }),
                })
            })
            .collect())
    }

    /// Keeps a conversation on the target that answered it, whose prompt cache holds it.
    pub(crate) fn keep(&self, conversation: u64, target: &str) {
        self.0.pins.set(conversation, target.to_owned(), SystemTime::now());
    }

    /// The routing model as it stands, for the dashboard.
    pub fn status(&self) -> RecommendedStatus {
        let (built, catalog) = self.catalog();
        let now = SystemTime::now();
        let tokens = self.0.tokens.load(Atomic::Relaxed);
        let ordered = order(&catalog.candidates, |c| self.usability(c, now), tokens);
        let chances = chances(&ordered, tokens, self.preference());
        let pins = self.0.pins.count(now);
        RecommendedStatus {
            built,
            errors: self.errors(&catalog),
            tokens,
            candidates: (ordered.into_iter().enumerate())
                .map(|(at, (c, usability))| CandidateStatus {
                    input: input(self.capabilities(c).as_slice()),
                    usability,
                    expected: expected(c, tokens),
                    chance: chances[at],
                    conversations: pins.get(&c.target()).copied().unwrap_or_default(),
                    candidate: c.clone(),
                })
                .collect(),
        }
    }

    /// The provider of that name that names the routing model.
    fn provider(&self, name: &str) -> Option<&Arc<Provider>> {
        self.0.providers.iter().find(|p| &*p.name == name)
    }

    /// What a candidate supports.
    fn capabilities(&self, candidate: &Candidate) -> Option<Capabilities> {
        Some(self.provider(&candidate.provider)?.capabilities(&candidate.lacks))
    }

    /// Whether a budget that counts what the routing model's answers are charged can count
    /// a candidate's: a free one's at its list price, another's at what it costs.
    fn countable(&self, candidate: &Candidate) -> bool {
        match candidate.tier {
            Tier::Free => candidate.price.is_some(),
            _ => (self.provider(&candidate.provider))
                .is_some_and(|p| !self.0.shared.prices.pricing(p, &candidate.model).costless()),
        }
    }

    /// Whether a candidate can answer now: not past a limit its provider reports, nor
    /// past an upstream budget, nor cooling down.
    fn usability(&self, candidate: &Candidate, now: SystemTime) -> Usability {
        let target = candidate.target();
        let provider = self.provider(&candidate.provider);
        if let Some(window) = provider.and_then(|p| self.0.shared.quotas.used_up(p, &candidate.model)) {
            return Usability::Unusable {
                until: window.resets_at,
                reason: format!("limit used up: {}", window.name),
            };
        }
        if let Err(exceeded) = self.0.shared.budgets.admit([(Layer::Upstream, target.as_str())], now) {
            return Usability::Unusable {
                until: Some(now + exceeded.retry),
                reason: format!("budget used up: {}", exceeded.pattern),
            };
        }
        match self.0.shared.cooldowns.of(&target, now) {
            Some(cooldown) => Usability::Unusable {
                until: Some(cooldown.until),
                reason: format!("failed recently: {}", cooldown.reason),
            },
            None => Usability::Usable,
        }
    }

    /// The catalog, and when it was built: again in the background once it is 10 minutes
    /// old, or a minute while a provider's model list or the benchmarks are missing.
    fn catalog(&self) -> (Option<SystemTime>, Arc<Catalog>) {
        let latest = self.0.catalog.get(|_| self.clone().build());
        let unbuilt = || Catalog {
            errors: vec!["the candidates are not worked out yet".into()],
            ..Catalog::default()
        };
        (latest.value).map_or_else(|| (None, Arc::new(unbuilt())), |(at, catalog)| (Some(at), catalog))
    }

    /// Waits up to a minute for the first catalog, as at start.
    pub(crate) async fn ready(&self) {
        self.0.catalog.wait(|_| self.clone().build(), BUILD).await;
    }

    /// Why the catalog lacks what it could have: what its build could not read, and the
    /// providers' model lists that failed last.
    fn errors(&self, catalog: &Catalog) -> Vec<String> {
        let models = &self.0.shared.models;
        let failed =
            (self.0.providers.iter()).filter_map(|p| Some(format!("{}: {}", p.name, models.latest(&p.name).error?)));
        catalog.errors.iter().cloned().chain(failed).collect()
    }

    /// Works out the candidates from each provider's model list and prices, waiting for
    /// those that have not come yet.
    async fn build(self) -> Fetch<Arc<Catalog>> {
        let Shared {
            prices,
            models,
            benchmarks,
            ..
        } = &self.0.shared;
        let lists = join_all(self.0.providers.iter().map(|p| async move {
            prices.fetched().ready(p).await;
            models.wait(p).await.value.map(|(_, list)| list)
        }))
        .await;
        let benchmarks = benchmarks.status().await;
        let next = match lists.iter().all(Option::is_some) && benchmarks.fetched.is_some() {
            true => CURRENT,
            false => RETRY,
        };
        let lists = lists.into_iter().map(Option::unwrap_or_default).collect();
        Fetch {
            value: Ok(Arc::new(self.assemble(lists, benchmarks).await)),
            next,
        }
    }

    /// Works out the candidates from the benchmarks and each provider's model list, in the
    /// order of the providers.
    async fn assemble(&self, models: Vec<Arc<Vec<Model>>>, benchmarks: BenchmarkStatus) -> Catalog {
        let Shared {
            prices,
            ratings,
            budgets,
            store,
            ..
        } = &self.0.shared;
        let budgeted = budgets.limit(Layer::Downstream, self.0.model.name());
        let sellers: Vec<Seller> = (self.0.providers.iter().zip(models))
            .map(|(provider, models)| {
                let efforts = (provider.client.get().capabilities()).supports(Feature::ReasoningEffort);
                let offers = models.iter().filter_map(|model| {
                    let mut offer = provider.offer(model);
                    // A provider that takes no effort runs every model at its default.
                    if !efforts {
                        offer.efforts = Some(Vec::new());
                    }
                    let pricing = prices.pricing(provider, &offer.model);
                    offer.price = pricing.price.or(offer.price);
                    offer.plan_share = offer.plan_share.or_else(|| plan_share(provider, &offer.model));
                    // The gateway refuses a request when an upstream budget counts a target
                    // whose cost it cannot tell, so such a model is no candidate.
                    let target = format!("{}/{}", provider.name, offer.model);
                    (!budgets.limit(Layer::Upstream, &target) || !pricing.costless()).then_some(offer)
                });
                Seller {
                    provider: provider.name.clone(),
                    plan: provider.plan,
                    multiplier: match provider.dialect.reports_costs() {
                        true => provider.multiplier.reported,
                        false => provider.multiplier.estimated,
                    },
                    offers: offers.collect(),
                }
            })
            .collect();
        let mut candidates = catalog(&benchmarks.models, ratings, self.floor(), &sellers);
        // Nor is one whose cost the routing model's budget cannot count; a client's budget
        // counts the same, so routing leaves those out for a client with one.
        candidates.retain(|c| !budgeted || self.countable(c));
        let mut errors = Vec::new();
        let answers = (store.answers(SystemTime::now() - ANSWERS).await)
            .inspect_err(|e| errors.push(format!("cannot read how long answers are: {e}")))
            .unwrap_or_default();
        let length = lengths(answers);
        for candidate in &mut candidates {
            candidate.answer = length(&candidate.name);
        }
        let scored = by_model(&benchmarks.models);
        let unrated = (ratings.iter())
            .filter(|(model, rating)| {
                !scored.is_empty() && !scored.contains_key(&key(rating.like.as_deref().unwrap_or(model)))
            })
            .map(|(model, rating)| match &rating.like {
                Some(like) => format!("{model} is rated like {like}, which Artificial Analysis does not list"),
                None => format!("{model} is rated, but Artificial Analysis does not list it"),
            });
        Catalog {
            candidates,
            errors: (benchmarks.error.iter().map(|e| format!("benchmarks: {e}")))
                .chain(unrated)
                .chain(errors)
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price((input, output): (f64, f64)) -> Price {
        Price {
            input,
            output,
            cached_input: None,
        }
    }

    fn benchmark(name: &str, slug: &str, intelligence: f64, cost: f64, (input, output): (f64, f64)) -> Benchmark {
        Benchmark {
            id: slug.into(),
            name: name.into(),
            slug: slug.into(),
            creator: "lab".into(),
            current: true,
            listed: SystemTime::UNIX_EPOCH,
            intelligence: Some(intelligence),
            cost_per_task: Some(cost),
            time_per_task: None,
            price: Some(price((input, output))),
        }
    }

    fn offer(model: &str, price: Option<(f64, f64)>, efforts: Option<&[&str]>, plan_share: Option<f64>) -> Offer {
        Offer {
            model: model.into(),
            context: Some(1_000_000),
            price: price.map(self::price),
            efforts: efforts.map(|e| e.iter().map(|e| ReasoningEffort::from(*e)).collect()),
            plan_share,
            lacks: Vec::new(),
        }
    }

    #[test]
    fn benchmarks_name_their_setting() {
        use ReasoningEffort::{High, Max, Medium, None as Off};
        let cases = [
            (
                "Gemini 4 Argon (High)",
                "gemini-4-argon",
                "gemini-4-argon",
                Some(Some(High)),
            ),
            (
                "Gemini 4 Argon (Medium)",
                "gemini-4-argon-medium",
                "gemini-4-argon",
                Some(Some(Medium)),
            ),
            (
                "Claude Fable 5.2 (Max, Default Fallback)",
                "claude-fable-5-2",
                "claude-fable-5-2",
                Some(Some(Max)),
            ),
            (
                "GPT-6.1 Terra (Non-reasoning)",
                "gpt-6-1-terra-non-reasoning",
                "gpt-6-1-terra",
                Some(Some(Off)),
            ),
            ("Qwen4 Max", "qwen4-max", "qwen4-max", Some(None)),
            ("MiniMax-M4", "minimax-m4", "minimax-m4", Some(None)),
            ("Kimi K3.1 Pro", "kimi-k3-1-pro", "kimi-k3-1-pro", Some(None)),
            ("Qwen4 Max (Max)", "qwen4-max", "qwen4-max", Some(Some(Max))),
            ("Qwen4 Max (High)", "qwen4-max-high", "qwen4-max", Some(Some(High))),
            ("Claude Sonnet 4.6 (Non-reasoning, High)", "claude-sonnet-4-6", "", None),
            ("DeepSeek V4 (Reasoning)", "deepseek-v4-reasoning", "", None),
            // Seen live on 2026-12-08: a version's date.
            (
                "DeepSeek V4.1 Flash 1017 (High)",
                "deepseek-v4-1-flash-1017-high",
                "deepseek-v4-1-flash",
                Some(Some(High)),
            ),
            (
                "DeepSeek V4.1 Flash 1017 (Max)",
                "deepseek-v4-1-flash-1017",
                "deepseek-v4-1-flash",
                Some(Some(Max)),
            ),
        ];
        for (name, slug, key, effort) in cases {
            assert_eq!(measured(name, slug), effort.map(|e| (key.to_owned(), e)), "{name}");
        }
        assert_eq!(key("moonshotai/kimi-k3.1-pro"), "kimi-k3-1-pro");
        assert_eq!(key("nvidia/nemotron-3.5-lightning:free"), "nemotron-3-5-lightning");
        assert_eq!(key("hy4-flash-free"), "hy4-flash", "OpenCode's free models");
        assert_eq!(key("muse-spark-1.3-contributor"), "muse-spark-1-3", "OpenCode Go");
        assert_eq!(key("meta/muse-spark-1.3-contributor"), "muse-spark-1-3", "OpenRouter");
        assert_eq!(key("iceman-contributor-free"), "iceman");
        assert_eq!(key("MiniMax-M4"), "minimax-m4");
        assert_eq!(key("openai/gpt-6:batch"), "gpt-6:batch", "never matches");
        assert_eq!(key("deepseek-v4.1-flash"), "deepseek-v4-1-flash");
        assert_eq!(
            key("gpt-4.1-mini-2025-04-14"),
            "gpt-4-1-mini-2025-04-14",
            "not a version's date"
        );
    }

    /// The candidates as on 2026-12-06, with answers of 1,000 tokens: Go's prices are
    /// Artificial Analysis's.
    fn today() -> Vec<Candidate> {
        let benchmarks = [
            benchmark("Gemini 4 Argon (High)", "gemini-4-argon", 51.0, 7.06, (4.0, 20.0)),
            benchmark(
                "Gemini 4 Argon (Medium)",
                "gemini-4-argon-medium",
                48.0,
                8.63,
                (4.0, 20.0),
            ),
            // Cheaper than at high effort, and over 40, but it scores lower.
            benchmark("Gemini 4 Argon (Low)", "gemini-4-argon-low", 42.0, 3.0, (4.0, 20.0)),
            benchmark("Kimi K3.1 Pro", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0)),
            benchmark("MiniMax-M4", "minimax-m4", 47.0, 1.74, (0.8, 3.1)),
            benchmark("Step 5", "step-5", 39.0, 1.0, (1.0, 2.7)),
            benchmark("Free One (Low)", "free-one-low", 45.0, 2.0, (1.0, 1.0)),
            benchmark("Free Two", "free-two", 50.0, 9.0, (1.0, 1.0)),
        ];
        let go = Seller {
            provider: "go".into(),
            plan: false,
            multiplier: 1.0,
            offers: vec![
                offer(
                    "gemini-4-argon",
                    Some((4.0, 20.0)),
                    Some(&["low", "medium", "high"]),
                    Some(10.0 / 15.0),
                ),
                Offer {
                    price: Some(Price {
                        cached_input: Some(0.2),
                        ..price((2.0, 10.0))
                    }),
                    ..offer("kimi-k3.1-pro", None, Some(&["low", "high", "max"]), Some(10.0 / 60.0))
                },
                offer("minimax-m4", Some((0.8, 3.1)), None, Some(10.0 / 15.0)),
                offer("step-5", Some((1.0, 2.7)), None, Some(10.0 / 15.0)),
            ],
        };
        let minimax = Seller {
            provider: "minimax".into(),
            plan: true,
            multiplier: 0.2,
            offers: vec![offer("MiniMax-M4", Some((0.8, 3.1)), None, None)],
        };
        let router = Seller {
            provider: "router".into(),
            plan: false,
            multiplier: 1.0,
            offers: vec![
                offer(
                    "moonshotai/kimi-k3.1-pro",
                    Some((0.253, 8.1)),
                    Some(&["max", "high", "low", "none"]),
                    None,
                ),
                offer("lab/free-one:free", Some((0.0, 0.0)), Some(&["low"]), None),
                offer("lab/free-two:free", Some((0.0, 0.0)), None, None),
                offer("lab/small", Some((0.1, 0.1)), None, None),
            ],
        };
        let mut candidates = catalog(&benchmarks, &BTreeMap::new(), Some(40.0), &[go, minimax, router]);
        for candidate in &mut candidates {
            candidate.answer = 1000.0;
        }
        candidates
    }

    #[test]
    fn each_model_runs_at_its_best_setting_priced_by_how_it_is_paid() {
        let today = today();
        let seen: Vec<_> = (today.iter())
            .map(|c| {
                (
                    c.target(),
                    c.tier,
                    c.effort.clone(),
                    c.rates.map(|r| (r.output * 100.0).round() / 100.0),
                )
            })
            .collect();
        use ReasoningEffort::{High, Low};
        // What a million output tokens count: on Go its share of the plan, on the plan of
        // the seller named minimax its cost multiplier.
        assert_eq!(
            seen,
            [
                ("go/gemini-4-argon".into(), Tier::Plan, Some(High), Some(13.33)),
                // Measured at its default only: no effort is sent.
                ("go/kimi-k3.1-pro".into(), Tier::Plan, None, Some(1.67)),
                ("go/minimax-m4".into(), Tier::Plan, None, Some(2.07)),
                ("minimax/MiniMax-M4".into(), Tier::Plan, None, Some(0.62)),
                ("router/moonshotai/kimi-k3.1-pro".into(), Tier::Usage, None, Some(8.1)),
                ("router/lab/free-one:free".into(), Tier::Free, Some(Low), Some(0.0)),
                ("router/lab/free-two:free".into(), Tier::Free, None, Some(0.0)),
            ],
            "Step 5 scores 39, under it"
        );
        let cached = today[1].rates.and_then(|r| r.cached_input).unwrap();
        assert!((cached - 0.2 / 6.0).abs() < 1e-12, "{cached}");
        let free = &today[5];
        assert_eq!(
            (free.name.as_str(), free.price),
            ("free-one", Some(price((1.0, 1.0)))),
            "the list price"
        );

        // A model that takes too little input is no candidate.
        let go = Seller {
            provider: "go".into(),
            plan: false,
            multiplier: 1.0,
            offers: vec![Offer {
                context: Some(200_000),
                ..offer("gemini-4-argon", None, Some(&["high"]), None)
            }],
        };
        let benchmarks = [benchmark(
            "Gemini 4 Argon (High)",
            "gemini-4-argon",
            51.0,
            7.06,
            (4.0, 20.0),
        )];
        assert!(catalog(&benchmarks, &BTreeMap::new(), None, &[go]).is_empty());
    }

    #[test]
    fn the_best_setting_scores_highest_and_costs_least_of_those_the_provider_can_run() {
        let benchmarks = [
            // Lower at max than at xhigh.
            benchmark(
                "Claude Fable 5.1 (Xhigh)",
                "claude-fable-5-1-xhigh",
                50.0,
                10.85,
                (5.0, 25.0),
            ),
            benchmark("Claude Fable 5.1 (Max)", "claude-fable-5-1", 49.0, 12.99, (5.0, 25.0)),
            // As good at xhigh as at max, and cheaper.
            benchmark("GPT-6.2 Astra (Xhigh)", "gpt-6-2-astra-xhigh", 62.0, 2.52, (2.0, 16.0)),
            benchmark("GPT-6.2 Astra (Max)", "gpt-6-2-astra", 62.0, 4.0, (2.0, 16.0)),
            // A model no longer listed counts as it was.
            Benchmark {
                current: false,
                ..benchmark("Gemini 4 Argon (High)", "gemini-4-argon", 51.0, 7.06, (4.0, 20.0))
            },
            Benchmark {
                current: false,
                ..benchmark(
                    "Gemini 4 Argon (Medium)",
                    "gemini-4-argon-medium",
                    48.0,
                    8.63,
                    (4.0, 20.0),
                )
            },
            benchmark(
                "GPT-6.1 Terra (Non-reasoning)",
                "gpt-6-1-terra-non-reasoning",
                30.0,
                0.23,
                (0.4, 1.6),
            ),
            benchmark("GPT-6.1 Terra (High)", "gpt-6-1-terra-high", 39.0, 0.26, (0.4, 1.6)),
            benchmark("Kimi K3.1 Pro", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0)),
            // No longer listed: the setting that is counts.
            Benchmark {
                id: "kimi-k3-1-pro-max".into(),
                current: false,
                ..benchmark("Kimi K3.1 Pro (Max)", "kimi-k3-1-pro", 48.0, 3.0, (2.0, 10.0))
            },
        ];
        let seller = |provider: &str, offers| Seller {
            provider: provider.into(),
            plan: false,
            multiplier: 1.0,
            offers,
        };
        let sellers = [
            seller(
                "p",
                vec![
                    // No list: every setting counts.
                    offer("anthropic/claude-fable-5.1", Some((5.0, 25.0)), None, None),
                    offer("openai/gpt-6.2-astra", Some((2.0, 16.0)), Some(&["xhigh", "max"]), None),
                    // Takes no high: the best setting runs at the nearest effort.
                    offer("gemini-4-argon", Some((4.0, 20.0)), Some(&["low", "medium"]), None),
                    offer("openai/gpt-6.1-terra", Some((0.4, 1.6)), Some(&["none", "high"]), None),
                    offer("kimi-k3.1-pro", Some((2.0, 10.0)), Some(&["low", "high", "max"]), None),
                ],
            ),
            // A provider that takes no effort: only a model's default counts.
            seller(
                "q",
                vec![
                    offer("gemini-4-argon", Some((4.0, 20.0)), Some(&[]), None),
                    offer("kimi-k3.1-pro", Some((2.0, 10.0)), Some(&[]), None),
                ],
            ),
        ];
        let best: Vec<_> = (catalog(&benchmarks, &BTreeMap::new(), Some(40.0), &sellers).into_iter())
            .map(|c| (c.target(), c.effort.map(|e| e.to_string()), c.benchmark))
            .collect();
        let setting = |target: &str, effort: Option<&str>, benchmark: &str| {
            (target.to_owned(), effort.map(Into::into), benchmark.to_owned())
        };
        assert_eq!(
            best,
            [
                setting(
                    "p/anthropic/claude-fable-5.1",
                    Some("xhigh"),
                    "Claude Fable 5.1 (Xhigh)"
                ),
                setting("p/openai/gpt-6.2-astra", Some("xhigh"), "GPT-6.2 Astra (Xhigh)"),
                setting("p/gemini-4-argon", Some("medium"), "Gemini 4 Argon (High)"),
                setting("p/kimi-k3.1-pro", None, "Kimi K3.1 Pro"),
                setting("q/kimi-k3.1-pro", None, "Kimi K3.1 Pro"),
            ],
            "GPT-6.1 Terra scores 39 at best"
        );
    }

    #[test]
    fn routing_models_take_the_scores_at_their_floor_and_over() {
        let benchmarks = [
            benchmark("GLM-5.3 (Max)", "glm-5-3", 32.0, 5.01, (1.4, 4.4)),
            Benchmark {
                intelligence: None,
                ..benchmark("Unscored", "unscored", 0.0, 1.0, (1.0, 1.0))
            },
        ];
        let seller = Seller {
            provider: "p".into(),
            plan: true,
            multiplier: 1.0,
            offers: vec![
                offer("glm-5.3", Some((1.4, 4.4)), None, None),
                offer("unscored", Some((1.0, 1.0)), None, None),
            ],
        };
        let targets = |floor| {
            let candidates = catalog(&benchmarks, &BTreeMap::new(), floor, std::slice::from_ref(&seller));
            candidates.iter().map(Candidate::target).collect::<Vec<_>>()
        };
        assert!(targets(Some(40.0)).is_empty(), "32 is under 40");
        assert_eq!(targets(Some(32.0)), ["p/glm-5.3"], "the floor itself counts");
        assert_eq!(targets(None), ["p/glm-5.3"], "whatever the score, but not without one");
    }

    #[test]
    fn a_rated_model_runs_at_the_settings_of_the_one_it_is_like_at_its_own_price() {
        let benchmarks = [
            benchmark("GLM-5.3 (Max)", "glm-5-3", 32.0, 5.01, (1.4, 4.4)),
            benchmark("GLM-5.3 (Low)", "glm-5-3-low", 23.0, 1.57, (1.4, 4.4)),
            benchmark("Kimi K3.1 Pro", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0)),
        ];
        let ratings = |points: f64| {
            let rating = |like: &str| Rating {
                like: Some(like.into()),
                points,
                effort: None,
            };
            BTreeMap::from([
                ("ablitron-pro".to_owned(), rating("glm-5.3")),
                ("kimi-k3.1-pro".to_owned(), rating("glm-5.3")),
                ("other".to_owned(), rating("unlisted")),
            ])
        };
        let seller = Seller {
            provider: "ablitron".into(),
            plan: true,
            multiplier: 1.0,
            offers: vec![
                offer("ablitron-pro", Some((3.9, 6.5)), None, None),
                offer("ablitron-core", Some((1.3, 3.9)), None, None),
                offer("kimi-k3.1-pro", Some((2.0, 10.0)), None, None),
                offer("other", Some((1.0, 1.0)), None, None),
            ],
        };
        let sellers = std::slice::from_ref(&seller);
        let candidates = catalog(&benchmarks, &ratings(-2.0), None, sellers);
        let [pro, kimi] = candidates.as_slice() else {
            panic!("only models scored themselves or through a rating: {candidates:?}")
        };
        assert_eq!(
            (pro.benchmark.as_str(), pro.intelligence, &pro.effort, pro.name.as_str()),
            ("GLM-5.3 (Max) -2", 30.0, &Some(ReasoningEffort::Max), "ablitron-pro")
        );
        assert_eq!(pro.rates, Some(price((3.9, 6.5))), "Ablitron's price, not GLM-5.3's");
        assert_eq!(pro.price, None, "its answers count what they cost");
        let mut high = ratings(-2.0);
        high.get_mut("ablitron-pro").unwrap().effort = Some(ReasoningEffort::High);
        assert_eq!(
            (catalog(&benchmarks, &high, None, sellers).into_iter())
                .map(|c| (c.effort, c.intelligence))
                .next(),
            Some((Some(ReasoningEffort::High), 30.0)),
            "a rating's effort runs at the score of the best setting"
        );
        assert_eq!(
            (kimi.benchmark.as_str(), kimi.intelligence),
            ("Kimi K3.1 Pro", 47.0),
            "a model's own scores count before a rating"
        );

        // The points count against the floor: 32 + 9 is over 40.
        let targets = |points| {
            let candidates = catalog(&benchmarks, &ratings(points), Some(40.0), sellers);
            candidates.iter().map(Candidate::target).collect::<Vec<_>>()
        };
        assert_eq!(targets(-2.0), ["ablitron/kimi-k3.1-pro"]);
        assert_eq!(targets(9.0), ["ablitron/ablitron-pro", "ablitron/kimi-k3.1-pro"]);

        let mut seller = seller;
        seller.offers[0].efforts = Some(vec![ReasoningEffort::Low, ReasoningEffort::Medium]);
        assert_eq!(
            catalog(&benchmarks, &high, None, std::slice::from_ref(&seller))[0].effort,
            Some(ReasoningEffort::Medium),
            "a rating's effort runs at the nearest that the provider takes"
        );
    }

    #[test]
    fn a_rating_without_a_model_corrects_the_models_own_score() {
        let benchmarks = [benchmark(
            "Muse Spark 1.3 (Max)",
            "muse-spark-1-3",
            37.0,
            0.5,
            (0.1, 0.2),
        )];
        let ratings = BTreeMap::from([(
            "muse-spark-1.3".to_owned(),
            Rating {
                like: None,
                points: -5.0,
                effort: None,
            },
        )]);
        let seller = Seller {
            provider: "go".into(),
            plan: false,
            multiplier: 1.0,
            offers: vec![
                offer(
                    "muse-spark-1.3-contributor",
                    Some((0.1, 0.2)),
                    Some(&["minimal", "low", "medium", "high", "xhigh"]),
                    Some(10.0 / 60.0),
                ),
                offer("muse-spark-1.3-free", Some((0.0, 0.0)), None, None),
            ],
        };
        let rated = |ratings: &BTreeMap<String, Rating>, floor| {
            (catalog(&benchmarks, ratings, floor, std::slice::from_ref(&seller)).into_iter())
                .map(|c| (c.target(), c.benchmark, c.intelligence, c.effort, c.price))
                .collect::<Vec<_>>()
        };
        let setting = |target: &str, effort, price| {
            (
                target.to_owned(),
                "Muse Spark 1.3 (Max) -5".to_owned(),
                32.0,
                effort,
                price,
            )
        };
        assert_eq!(
            rated(&ratings, Some(30.0)),
            [
                setting("go/muse-spark-1.3-contributor", Some(ReasoningEffort::Xhigh), None),
                // A free model still counts at its own list price.
                setting(
                    "go/muse-spark-1.3-free",
                    Some(ReasoningEffort::Max),
                    Some(price((0.1, 0.2)))
                ),
            ]
        );
        assert!(rated(&ratings, Some(35.0)).is_empty(), "32 is not over 35");

        // Without a rating in the configuration, the built-in one counts.
        let builtin = rated(&BTreeMap::new(), None);
        assert_eq!((builtin[0].1.as_str(), builtin[0].2), ("Muse Spark 1.3 (Max) -6", 31.0));
    }

    #[test]
    fn an_effort_asked_for_becomes_the_nearest_listed() {
        use ReasoningEffort::{High, Low, Max, Medium, None as Off, Xhigh};
        let listed = [Low, High, Max];
        let nearest = |listed: Option<&[ReasoningEffort]>, asked: ReasoningEffort| nearest(listed, &asked);
        assert_eq!(nearest(Some(&listed), High), Some(High));
        assert_eq!(nearest(Some(&listed), Xhigh), Some(High), "the lower of two");
        assert_eq!(nearest(Some(&listed), Medium), Some(Low));
        assert_eq!(nearest(Some(&[Low, Medium]), Max), Some(Medium));
        assert_eq!(nearest(Some(&listed), Off), Some(Low));
        assert_eq!(nearest(None, Xhigh), Some(Xhigh), "no list");
        assert_eq!(nearest(Some(&[]), High), Some(High), "for the provider to leave out");
        assert_eq!(nearest(Some(&listed), "turbo".into()), None);
    }

    #[test]
    fn free_and_plan_models_are_picked_by_cost_and_score() {
        let candidates = today();
        let randoms = [0, u64::MAX / 2, u64::MAX / 10 * 8, u64::MAX - 1_000_000];
        let all_usable = |_: &Candidate| Usability::Usable;
        let targets = |ranked: Vec<&Candidate>| ranked.iter().map(|c| c.target()).collect::<Vec<_>>();
        assert_eq!(
            targets(rank(&candidates, all_usable, 0, None, None, 0)),
            [
                "router/lab/free-two:free",
                "router/lab/free-one:free",
                "minimax/MiniMax-M4",
                "go/kimi-k3.1-pro",
                "go/minimax-m4",
                "go/gemini-4-argon",
                "router/moonshotai/kimi-k3.1-pro",
            ]
        );

        let chances_for =
            |candidates: &[Candidate], usability: &dyn Fn(&Candidate) -> Usability, tokens, preference| {
                let ordered = order(candidates, usability, tokens);
                let chances = chances(&ordered, tokens, preference);
                assert!((chances.iter().sum::<f64>() - 1.0).abs() < 1e-12);
                (ordered.iter().zip(chances))
                    .filter(|(_, chance)| *chance > 0.0)
                    .map(|((c, _), chance)| (c.target(), (chance * 1000.0).round() / 1000.0))
                    .collect::<Vec<_>>()
            };
        let chance = |target: &str, chance: f64| (target.to_owned(), chance);

        // Free models and those on a plan, not those paid by use. The free ones count at
        // half the cheapest that costs something, MiniMax's 0.00062 USD. Free Two, at 50,
        // is the best value; MiniMax, at 47, is one doubling of cost and 3 points from it,
        // 1.6 doublings, for a weight of 0.28. Free One costs as much as Free Two and scores
        // 5 less: one doubling from the best value, and one from its provider's frontier.
        assert_eq!(
            chances_for(&candidates, &all_usable, 0, None),
            [
                chance("router/lab/free-two:free", 0.575),
                chance("router/lab/free-one:free", 0.144),
                chance("minimax/MiniMax-M4", 0.161),
                chance("go/kimi-k3.1-pro", 0.057),
                chance("go/minimax-m4", 0.043),
                chance("go/gemini-4-argon", 0.02),
            ]
        );

        let ranked = targets(rank(&candidates, all_usable, 0, None, Some("go/kimi-k3.1-pro"), 0));
        assert_eq!(
            ranked[0], "go/kimi-k3.1-pro",
            "free models can answer too, but it is kept"
        );

        // Without the free models, the plans: the cheaper, the likelier.
        let paid: Vec<Candidate> = candidates.into_iter().filter(|c| c.tier != Tier::Free).collect();
        // MiniMax costs 0.00062 USD, Go's Kimi 0.00167 at the same score: 1.43 doublings,
        // for a weight of 0.33. Go's MiniMax-M4 costs 0.00207: 1.74 doublings, for 0.25,
        // and 1.24 times Go's Kimi, which scores as high, for 0.91 of that. Gemini 4 Argon
        // costs 21.5 times the cheapest, 4.4 doublings, less 0.8 for its 4 points more: 0.07.
        assert_eq!(
            chances_for(&paid, &all_usable, 0, None),
            [
                chance("minimax/MiniMax-M4", 0.615),
                chance("go/kimi-k3.1-pro", 0.202),
                chance("go/minimax-m4", 0.14),
                chance("go/gemini-4-argon", 0.043),
            ]
        );
        let picks: Vec<_> = (randoms.iter())
            .map(|random| rank(&paid, all_usable, 0, None, None, *random)[0].target())
            .collect();
        assert_eq!(
            picks,
            [
                "minimax/MiniMax-M4",
                "minimax/MiniMax-M4",
                "go/kimi-k3.1-pro",
                "go/gemini-4-argon"
            ]
        );
        // With much input, the cheapest cached input counts most: 300,000 tokens cost 0.01
        // USD on Go's Kimi, 0.048 on MiniMax.
        assert_eq!(
            chances_for(&paid, &all_usable, 300_000, None),
            [
                chance("go/kimi-k3.1-pro", 0.814),
                chance("minimax/MiniMax-M4", 0.155),
                chance("go/minimax-m4", 0.003),
                chance("go/gemini-4-argon", 0.028),
            ]
        );

        // MiniMax's week is used up: the two Go accounts' kimi are equally the best.
        let mut two = paid.clone();
        two.push(Candidate {
            provider: "go-2".into(),
            ..paid.iter().find(|c| c.target() == "go/kimi-k3.1-pro").unwrap().clone()
        });
        let used_up = |c: &Candidate| match &*c.provider {
            "minimax" => Usability::Unusable {
                until: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(100)),
                reason: "week".into(),
            },
            "router" => Usability::Unusable {
                until: None,
                reason: "budget".into(),
            },
            _ => Usability::Usable,
        };
        // Go's MiniMax-M4 costs 1.24 times Kimi, which scores as high: 0.91 of 0.91.
        // Gemini 4 Argon costs 8 times as much, 3 doublings, less 0.8 for 4 points: 0.17.
        assert_eq!(
            chances_for(&two, &used_up, 0, None),
            [
                chance("go-2/kimi-k3.1-pro", 0.333),
                chance("go/kimi-k3.1-pro", 0.333),
                chance("go/minimax-m4", 0.277),
                chance("go/gemini-4-argon", 0.057),
            ]
        );
        // Preferring 51, Gemini 4 Argon counts 4.36 times, the others 4 points below 1.69.
        assert_eq!(
            chances_for(&two, &used_up, 0, Some(51.0)),
            [
                chance("go-2/kimi-k3.1-pro", 0.305),
                chance("go/kimi-k3.1-pro", 0.305),
                chance("go/minimax-m4", 0.254),
                chance("go/gemini-4-argon", 0.135),
            ]
        );
        let ranked = targets(rank(&two, used_up, 0, None, Some("go/gemini-4-argon"), 0));
        assert_eq!(ranked[0], "go/gemini-4-argon", "a conversation keeps its model");
        assert_eq!(
            ranked[ranked.len() - 2..],
            ["router/moonshotai/kimi-k3.1-pro", "minimax/MiniMax-M4"],
            "what cannot answer comes last, what can again soonest at the end"
        );
        let ranked = targets(rank(&two, used_up, 0, None, Some("minimax/MiniMax-M4"), 0));
        assert_eq!(ranked[0], "go-2/kimi-k3.1-pro", "unless its model cannot answer");
        let ranked = targets(rank(
            &paid,
            all_usable,
            0,
            None,
            Some("router/moonshotai/kimi-k3.1-pro"),
            0,
        ));
        assert_eq!(ranked[0], "minimax/MiniMax-M4", "or a cheaper tier can");
    }

    #[test]
    fn chances_fall_with_cost_and_grow_near_the_preferred_score() {
        let near = |x: f64, y: f64| (x - y).abs() < 1e-3;
        assert!(near(falloff(0.0), 1.0) && near(falloff(1.2_f64.log2()), 0.935));
        assert!(near(falloff(1.0), 0.5) && near(falloff(2.0), 0.2) && near(falloff(3.0), 0.1));
        assert_eq!(preferred(30.0, None), 1.0);
        assert!(near(preferred(35.0, Some(45.0)), 1.009) && near(preferred(40.0, Some(45.0)), 1.326));
        assert!(near(preferred(45.0, Some(45.0)), 4.358) && near(preferred(50.0, Some(45.0)), 4.183));
        assert!(near(preferred(60.0, Some(45.0)), 4.0));
    }

    #[test]
    fn conversations_keep_their_model_while_the_cache_lasts() {
        let pins = Pins::default();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        pins.set(7, "go/kimi".into(), t0);
        assert_eq!(pins.get(7, t0 + Duration::from_secs(299)).as_deref(), Some("go/kimi"));
        assert_eq!(pins.get(7, t0 + PINNED), None, "the cache is cold");
        assert_eq!(pins.count(t0)["go/kimi"], 1);
        pins.set(8, "go/glm".into(), t0 + PINNED);
        assert_eq!(pins.count(t0 + PINNED).len(), 1, "expired pins are dropped");
    }

    #[test]
    fn answers_count_by_the_model_at_every_provider() {
        let length = lengths(vec![
            ("moonshotai/kimi-k3.1-pro".into(), 3000, 2),
            ("kimi-k3.1-pro".into(), 1000, 2),
            ("MiniMax-M4".into(), 400, 4),
        ]);
        assert_eq!(length("kimi-k3-1-pro"), 1000.0);
        assert_eq!(length("minimax-m4"), 100.0);
        assert_eq!(length("glm-5-3"), 550.0, "every model's average");
        assert_eq!(lengths(Vec::new())("glm-5-3"), 0.0, "none yet");
    }

    #[test]
    fn input_is_counted_in_tokens() {
        let request = serde_json::json!({"model": "m", "messages": [
            {"role": "user", "content": [
                {"type": "text", "text": "a".repeat(4000)},
                {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", "A".repeat(100_000))}},
            ]},
            {"role": "user", "content": "äöü"},
        ]});
        // 1,000 for the text, 1,600 for the image, 3 for the umlauts, and a few for names.
        let tokens = input_tokens(&request);
        assert!((2603..2620).contains(&tokens), "{tokens}");
    }
}
