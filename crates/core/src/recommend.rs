//! The routing model `slopfarm/recommended-option`. Of the models that the providers
//! offer and Artificial Analysis scores over 40 at the effort they run at, it picks a free
//! one before one on a plan before one paid by use. Free ones go by score, since free
//! tiers limit requests, not tokens; the others by what one task of the Intelligence
//! Index would cost.
//! A model runs at the consumer's effort, or the nearest it takes; without one, at the
//! default a provider's list names for it, else at medium. Where Artificial Analysis did
//! not measure an effort, the score and the cost per task are estimated along the steps
//! that the models it measured at several efforts take, and scores rise with the effort.
//! A conversation keeps its model while the provider's prompt cache lasts; after
//! that it gets a new random pick among the best. Requests take at most 350,000 tokens of
//! input. Answers name the model and count against the routing model's budgets the same
//! whichever provider answers: by its name at every provider, at its list price.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use futures_util::future::join_all;
use serde::Serialize;
use slopfarm_downstream::{Error, StatusCode};
use slopfarm_types::{Model, ReasoningEffort, Value};
use slopfarm_upstream::{Feature, Offer, Wire};

use crate::benchmarks::{Benchmark, Benchmarks};
use crate::budget::{Budgets, Layer};
use crate::config::Price;
use crate::cooldown::Cooldowns;
use crate::gateway::{Provider, Routed, Target, internal, list_models};
use crate::journal::{Store, millis, time};
use crate::pricing::Prices;
use crate::quota::Quotas;

pub const RECOMMENDED: &str = "slopfarm/recommended-option";
/// The Intelligence Index that a model must score more than.
const MIN_INTELLIGENCE: f64 = 40.0;
/// The most tokens of input a request may take; models must take at least as many.
pub(crate) const MAX_INPUT_TOKENS: u64 = 350_000;
/// How long a conversation keeps its model after its last request: the shortest common
/// life of a prompt cache, such as Anthropic's and OpenAI's 5 minutes.
const PINNED: Duration = Duration::from_secs(5 * 60);
/// How many times the cheapest cost per task a model of the best tier may cost and still
/// be among the best.
const BEST: f64 = 1.5;
/// How old the catalog may get before it is built again.
const CURRENT: Duration = Duration::from_secs(10 * 60);
/// What an image, audio or file part counts as, in tokens.
const MEDIA_TOKENS: u64 = 1_600;
/// What cached input costs at a list price, as a share of input: a tenth, as most
/// providers charge it.
const CACHED: f64 = 0.1;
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
/// The steps from each effort to the next when too few models tell: about the medians of
/// 2026-12-06, from 20 models from `low` up and 5 below; the cost there a guess.
const FALLBACK: [(f64, f64); 6] = [(2.0, 1.2), (2.0, 1.2), (7.0, 1.9), (3.0, 1.4), (2.0, 1.4), (2.0, 1.6)];
/// How many models must be measured on both sides of a step for the curve to learn it.
const LEARNED: usize = 5;

/// How the requests to a model are paid, cheapest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Free,
    /// By a subscription, such as OpenCode Go.
    Plan,
    /// By use.
    Usage,
}

/// A provider's model that Artificial Analysis scores over 40 at the effort it runs at.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub provider: Arc<str>,
    pub model: String,
    /// The effort sent in place of the consumer's settings.
    pub effort: ReasoningEffort,
    pub tier: Tier,
    /// What one task of the Intelligence Index counts against budgets on this target, in
    /// USD; `None` if Artificial Analysis does not say.
    pub cost: Option<f64>,
    pub intelligence: f64,
    /// Artificial Analysis's name of the model and setting, such as `Gemini 4 Argon (High)`;
    /// for an effort it did not measure, the model's name and `(estimated)`.
    pub benchmark: String,
    /// The model's name at every provider: Artificial Analysis's slug without the setting,
    /// such as `kimi-k3-1-pro`.
    pub name: String,
    /// The list price that its answers are charged at, for the budgets of the routing model:
    /// Artificial Analysis's, else the provider's; cached input at a tenth of input.
    pub price: Option<Price>,
    /// What the model lacks beyond what its provider lacks.
    pub lacks: Vec<Feature>,
}

impl Candidate {
    pub fn target(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

/// The setting that Artificial Analysis measured a model at.
#[derive(Debug, Clone, PartialEq)]
enum Setting {
    /// The model's default.
    Default,
    Effort(ReasoningEffort),
}

/// How high an effort is; `None` for one that slopfarm does not know.
fn level(effort: &ReasoningEffort) -> Option<usize> {
    EFFORTS.iter().position(|e| e == effort)
}

/// A benchmark's score; none counts as the lowest.
fn score(benchmark: &Benchmark) -> f64 {
    benchmark.intelligence.unwrap_or(f64::NEG_INFINITY)
}

/// What a model gains from one effort to the next.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Step {
    /// Points of the Intelligence Index.
    pub score: f64,
    /// How many times the cost per task grows.
    pub cost: f64,
    /// How many models it was learned from; 0 for the fallback.
    pub models: usize,
}

/// The steps from each effort to the next, from `none` to `max`, for the efforts that
/// Artificial Analysis did not measure a model at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Curve([Step; 6]);

impl Default for Curve {
    fn default() -> Self {
        Self(FALLBACK.map(|(score, cost)| Step { score, cost, models: 0 }))
    }
}

impl Curve {
    /// The steps as the models measured at several efforts take them: the median of the
    /// models measured on both sides of a step, never down, where at least 5 are; else the
    /// fallback.
    fn learn(benchmarks: &[Benchmark]) -> Self {
        let mut seen: [Vec<(f64, f64)>; 6] = Default::default();
        for measured in by_model(benchmarks).values() {
            let mut points: Vec<(usize, f64, f64)> = (measured.iter())
                .filter_map(|(benchmark, setting)| match setting {
                    Setting::Effort(effort) => Some((
                        level(effort)?,
                        benchmark.intelligence?,
                        benchmark.cost_per_task.filter(|usd| *usd > 0.0)?.ln(),
                    )),
                    Setting::Default => None,
                })
                .collect();
            points.sort_by_key(|(at, ..)| *at);
            for pair in points.windows(2) {
                let [(a, x, p), (b, y, q)] = pair else { continue };
                let span = (b - a) as f64;
                for step in &mut seen[*a..*b] {
                    step.push(((y - x) / span, (q - p) / span));
                }
            }
        }
        let mut curve = Self::default();
        for (step, seen) in curve.0.iter_mut().zip(seen) {
            if seen.len() >= LEARNED {
                *step = Step {
                    score: median(seen.iter().map(|(score, _)| *score)).max(0.0),
                    cost: median(seen.iter().map(|(_, cost)| *cost)).max(0.0).exp(),
                    models: seen.len(),
                };
            }
        }
        curve
    }

    /// What a model gains from `none` up to an effort level: points of the index, and the
    /// logarithm of how many times its cost per task grows.
    fn rise(&self, level: usize) -> (f64, f64) {
        (self.0[..level].iter()).fold((0.0, 0.0), |(score, cost), step| {
            (score + step.score, cost + step.cost.ln())
        })
    }

    /// Each step with the efforts it goes from and to.
    pub fn steps(&self) -> impl Iterator<Item = (&ReasoningEffort, &ReasoningEffort, &Step)> {
        (EFFORTS.iter().zip(&EFFORTS[1..]).zip(&self.0)).map(|((from, to), step)| (from, to, step))
    }
}

fn median(values: impl Iterator<Item = f64>) -> f64 {
    let mut values: Vec<f64> = values.collect();
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    match values.len() % 2 {
        0 => (values[middle - 1] + values[middle]) / 2.0,
        _ => values[middle],
    }
}

/// A value at an effort level from the values measured at others, sorted by level: between
/// two measured levels along the curve's rise, scaled to meet both; beyond them along the
/// rise itself.
fn infer(measured: &[(usize, f64)], rise: impl Fn(usize) -> f64, at: usize) -> Option<f64> {
    let below = measured.iter().rev().find(|(level, _)| *level <= at);
    let above = measured.iter().find(|(level, _)| *level >= at);
    Some(match (below, above) {
        (Some(&(a, x)), Some(&(b, y))) if a < b => {
            x + (y - x) * (rise(at) - rise(a)) / (rise(b) - rise(a)).max(f64::MIN_POSITIVE)
        }
        (Some(&(a, x)), _) => x + rise(at) - rise(a),
        (None, Some(&(b, y))) => y - (rise(b) - rise(at)),
        (None, None) => return None,
    })
}

/// The benchmarks by model key, with the setting each measured.
fn by_model(benchmarks: &[Benchmark]) -> HashMap<String, Vec<(Benchmark, Setting)>> {
    let mut models: HashMap<String, Vec<(Benchmark, Setting)>> = HashMap::new();
    for b in benchmarks {
        if let Some((key, setting)) = measured(&b.name, &b.slug) {
            models.entry(key).or_default().push((b.clone(), setting));
        }
    }
    models
}

/// The model key of a benchmark and its setting, from the last parenthesis of its name,
/// such as "Gemini 4 Argon (Medium)" with the slug `gemini-4-argon-medium`. The slug
/// loses the setting only where it ends with it and the model's name does not: the top
/// setting's slug has none, and "Qwen4 Max" names no setting. Reasoning off is the effort
/// `none`. `None` for a setting that no request can ask for: two at once, or reasoning on
/// without an effort, since hybrid models differ in how to turn it on.
fn measured(name: &str, slug: &str) -> Option<(String, Setting)> {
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
    let (setting, word) = match settings.as_slice() {
        [] => (Setting::Default, None),
        [word] => match word.as_str() {
            "reasoning" => return None,
            "non-reasoning" => (Setting::Effort(ReasoningEffort::None), Some(*word)),
            effort => (Setting::Effort(ReasoningEffort::from(effort)), Some(*word)),
        },
        _ => return None,
    };
    let slug = (word.map(|word| format!("-{word}")))
        .filter(|suffix| !key(model.trim()).ends_with(suffix))
        .and_then(|suffix| slug.strip_suffix(&suffix))
        .unwrap_or(slug);
    Some((key(slug), setting))
}

/// A model name as a key that a provider's name and Artificial Analysis's slug share:
/// the last path segment in lower case, with `-` for `.`, `_` and spaces, without
/// OpenRouter's `:free` and OpenCode's `-free`.
fn key(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or(name);
    let key = last.to_lowercase().replace(['.', '_', ' '], "-");
    let key = key
        .strip_suffix(":free")
        .or_else(|| key.strip_suffix("-free"))
        .unwrap_or(&key);
    key.to_owned()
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

/// A provider's model that Artificial Analysis benchmarks, with each setting it measured.
#[derive(Debug, Clone)]
struct Listing {
    provider: Arc<str>,
    /// Whether the provider is paid by a subscription.
    plan: bool,
    /// The cost multiplier that applies to its requests.
    multiplier: f64,
    offer: Offer,
    /// The model's name at every provider.
    name: String,
    /// The effort it runs at for requests that name none: the default its provider's list
    /// names, else one that another provider's list names for the model, else medium;
    /// never `none`.
    default: ReasoningEffort,
    measured: Vec<(Benchmark, Setting)>,
}

/// The providers' models that Artificial Analysis benchmarks and that take 350,000 tokens.
fn catalog(benchmarks: &[Benchmark], sellers: &[Seller]) -> Vec<Listing> {
    let scored = by_model(benchmarks);
    let reasons = |effort: &ReasoningEffort| level(effort).is_some_and(|at| at > 0);
    let mut defaults = HashMap::new();
    for offer in sellers.iter().flat_map(|seller| &seller.offers) {
        if let Some(effort) = offer.default_effort.clone().filter(reasons) {
            defaults.entry(key(&offer.model)).or_insert(effort);
        }
    }
    let mut listings = Vec::new();
    for seller in sellers {
        for offer in &seller.offers {
            let name = key(&offer.model);
            match scored.get(&name) {
                Some(measured) if offer.context.is_none_or(|context| context >= MAX_INPUT_TOKENS) => {
                    listings.push(Listing {
                        provider: seller.provider.clone(),
                        plan: seller.plan,
                        multiplier: seller.multiplier,
                        offer: offer.clone(),
                        default: (offer.default_effort.clone().filter(reasons))
                            .or_else(|| defaults.get(&name).cloned())
                            .unwrap_or(ReasoningEffort::Medium),
                        name,
                        measured: measured.clone(),
                    });
                }
                _ => {}
            }
        }
    }
    listings
}

impl Listing {
    /// The model as a candidate for a request that asks for an effort, or for none, if it
    /// scores over 40 there.
    fn candidate(&self, asked: Option<&ReasoningEffort>, curve: &Curve) -> Option<Candidate> {
        let (effort, benchmark) = self.setting(asked, curve)?;
        (score(&benchmark) > MIN_INTELLIGENCE).then(|| self.priced(effort, &benchmark))
    }

    /// The effort to send and how the model does at it: the effort asked for, else the
    /// model's default; the nearest its provider lists, the lower of two, if it lists
    /// others.
    fn setting(&self, asked: Option<&ReasoningEffort>, curve: &Curve) -> Option<(ReasoningEffort, Benchmark)> {
        let asked = asked.unwrap_or(&self.default);
        let wanted = level(asked)?;
        let efforts = self.offer.efforts.as_ref();
        let listed = (efforts.into_iter().flatten()).filter_map(|effort| Some((effort, level(effort)?)));
        let sent = match efforts.is_some_and(|efforts| !efforts.contains(asked)) {
            true => (listed.min_by_key(|(_, at)| (at.abs_diff(wanted), *at))).map_or(asked, |(effort, _)| effort),
            false => asked,
        };
        Some((sent.clone(), self.at(sent, curve)?))
    }

    /// How the model does at an effort, from what Artificial Analysis measured at the
    /// efforts it did, its default setting counting as the model's default effort. A score
    /// below that of a lower effort counts as that one, so that flukes do not dip. Other
    /// efforts are estimated along the curve.
    fn at(&self, effort: &ReasoningEffort, curve: &Curve) -> Option<Benchmark> {
        let wanted = level(effort)?;
        let mut points: Vec<(usize, &Benchmark)> = (self.measured.iter())
            .filter_map(|(benchmark, setting)| match setting {
                Setting::Effort(effort) => Some((level(effort)?, benchmark)),
                Setting::Default => Some((level(&self.default)?, benchmark)),
            })
            .collect();
        points.sort_by_key(|(at, _)| *at);
        let mut top = f64::NEG_INFINITY;
        let scores: Vec<(usize, f64)> = (points.iter())
            .filter_map(|(at, benchmark)| Some((*at, benchmark.intelligence?)))
            .map(|(at, score)| {
                top = top.max(score);
                (at, top)
            })
            .collect();
        let costs: Vec<(usize, f64)> = (points.iter())
            .filter_map(|(at, benchmark)| Some((*at, benchmark.cost_per_task.filter(|usd| *usd > 0.0)?.ln())))
            .collect();
        let (_, nearest) = points.iter().min_by_key(|(at, _)| at.abs_diff(wanted))?;
        let name = match points.iter().any(|(at, _)| *at == wanted) {
            true => nearest.name.clone(),
            false => format!(
                "{} (estimated)",
                nearest
                    .name
                    .rsplit_once(" (")
                    .map_or(&*nearest.name, |(model, _)| model)
            ),
        };
        Some(Benchmark {
            name,
            intelligence: infer(&scores, |at| curve.rise(at).0, wanted),
            cost_per_task: infer(&costs, |at| curve.rise(at).1, wanted).map(f64::exp),
            ..(*nearest).clone()
        })
    }

    /// The candidate at an effort, priced.
    fn priced(&self, effort: ReasoningEffort, benchmark: &Benchmark) -> Candidate {
        let offer = &self.offer;
        let tier = match offer.price {
            Some((input, output)) if input == 0.0 && output == 0.0 => Tier::Free,
            _ if self.plan || offer.plan_share.is_some() => Tier::Plan,
            _ => Tier::Usage,
        };
        // Artificial Analysis prices a task at its own price; the provider's may differ.
        let blend = |(input, output): (f64, f64)| 3.0 * input + output;
        let ratio = (offer.price.zip(benchmark.price))
            .map(|(price, reference)| blend(price) / blend(reference))
            .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
            .unwrap_or(1.0);
        let cost = match tier {
            Tier::Free => Some(0.0),
            _ => benchmark
                .cost_per_task
                .map(|usd| usd * ratio * offer.plan_share.unwrap_or(1.0) * self.multiplier),
        };
        let price = (benchmark.price.into_iter().chain(offer.price))
            .find(|(input, output)| input + output > 0.0)
            .map(|(input, output)| Price {
                input,
                output,
                cached_input: Some(input * CACHED),
            });
        Candidate {
            provider: self.provider.clone(),
            model: offer.model.clone(),
            effort,
            tier,
            cost,
            intelligence: benchmark.intelligence.unwrap_or_default(),
            benchmark: benchmark.name.clone(),
            name: self.name.clone(),
            price,
            lacks: offer.lacks.clone(),
        }
    }
}

/// Lower costs first; an unknown cost after every known one.
fn by_cost(a: Option<f64>, b: Option<f64>) -> Ordering {
    a.unwrap_or(f64::INFINITY).total_cmp(&b.unwrap_or(f64::INFINITY))
}

/// Whether a candidate can answer now, and if not, why and until when.
#[derive(Debug, Clone, PartialEq)]
pub enum Usability {
    Usable,
    Unusable { until: Option<SystemTime>, reason: String },
}

/// Every candidate with whether it can answer now: those that can, best first; then the
/// others, so that the last is the one that can answer again soonest. One that does not
/// say when counts as the latest.
fn order(candidates: &[Candidate], usability: impl Fn(&Candidate) -> Usability) -> Vec<(&Candidate, Usability)> {
    let better = |a: &Candidate, b: &Candidate| {
        (a.tier.cmp(&b.tier))
            .then(by_cost(a.cost, b.cost))
            .then(b.intelligence.total_cmp(&a.intelligence))
            .then_with(|| a.target().cmp(&b.target()))
    };
    let mut ordered: Vec<_> = candidates.iter().map(|c| (c, usability(c))).collect();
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

/// How many of the ordered candidates are the best: those that can answer, of the best
/// tier, that cost at most 1.5 times the cheapest; of free ones, those with the top score.
fn best(ordered: &[(&Candidate, Usability)]) -> usize {
    let Some((first, Usability::Usable)) = ordered.first() else {
        return 0;
    };
    let limit = first.cost.map(|cost| cost * BEST);
    let within = |(c, usability): &&(&Candidate, Usability)| {
        *usability == Usability::Usable
            && c.tier == first.tier
            && match (first.tier, c.cost, limit) {
                (Tier::Free, ..) => c.intelligence == first.intelligence,
                (_, Some(cost), Some(limit)) => cost <= limit,
                (_, cost, limit) => cost.is_none() && limit.is_none(),
            }
    };
    ordered.iter().take_while(within).count()
}

/// The candidates to try in order: the pinned one while it can answer and no cheaper tier
/// can, else a random one of the best; then the others as [`order`] has them.
fn rank<'a>(
    candidates: &'a [Candidate],
    usability: impl Fn(&Candidate) -> Usability,
    pinned: Option<&str>,
    random: u64,
) -> Vec<&'a Candidate> {
    let ordered = order(candidates, usability);
    let best = best(&ordered);
    let mut ranked: Vec<&Candidate> = ordered.iter().map(|(c, _)| *c).collect();
    let kept = (ordered.iter().take_while(|(_, u)| *u == Usability::Usable))
        .position(|(c, _)| pinned == Some(c.target().as_str()) && c.tier == ranked[0].tier);
    if let Some(at) = kept.or_else(|| (best > 0).then(|| (random % best as u64) as usize)) {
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
    fn lock(&self) -> MutexGuard<'_, HashMap<u64, (String, SystemTime)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, conversation: u64, now: SystemTime) -> Option<String> {
        let pins = self.lock();
        let (target, since) = pins.get(&conversation)?;
        (now.duration_since(*since).unwrap_or_default() < PINNED).then(|| target.clone())
    }

    fn set(&self, conversation: u64, target: String, now: SystemTime) {
        let mut pins = self.lock();
        pins.retain(|_, (_, since)| now.duration_since(*since).unwrap_or_default() < PINNED);
        pins.insert(conversation, (target, now));
    }

    /// How many conversations keep each target now.
    fn count(&self, now: SystemTime) -> HashMap<String, usize> {
        let mut count = HashMap::new();
        for (target, since) in self.lock().values() {
            if now.duration_since(*since).unwrap_or_default() < PINNED {
                *count.entry(target.clone()).or_default() += 1;
            }
        }
        count
    }
}

/// The routing model, for the gateway and the dashboard.
#[derive(Debug, Clone)]
pub struct Recommender(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    providers: Vec<Arc<Provider>>,
    prices: Prices,
    benchmarks: Benchmarks,
    quotas: Arc<Quotas>,
    budgets: Arc<Budgets>,
    cooldowns: Arc<Cooldowns>,
    /// Where the budgets' spending from before the start is.
    store: Store,
    catalog: Mutex<Catalog>,
    /// Held while the catalog is built, so that only one build runs.
    building: tokio::sync::Mutex<()>,
    pins: Pins,
}

#[derive(Debug, Default)]
struct Catalog {
    listings: Arc<Vec<Listing>>,
    curve: Curve,
    built: Option<SystemTime>,
    /// Why providers' lists or the benchmarks could not be read.
    errors: Vec<String>,
}

/// The routing model as it stands.
#[derive(Debug, Clone)]
pub struct RecommendedStatus {
    /// When the candidates were worked out.
    pub built: Option<SystemTime>,
    /// Why providers' lists or the benchmarks could not be read.
    pub errors: Vec<String>,
    /// Every candidate in the order a new conversation would try them.
    pub candidates: Vec<CandidateStatus>,
    /// The steps that estimates go along.
    pub curve: Curve,
}

#[derive(Debug, Clone)]
pub struct CandidateStatus {
    pub candidate: Candidate,
    pub usability: Usability,
    /// Whether a new conversation may get it.
    pub best: bool,
    /// How many conversations keep it now.
    pub conversations: usize,
}

impl Recommender {
    pub(crate) fn new(
        providers: Vec<Arc<Provider>>,
        prices: Prices,
        benchmarks: Benchmarks,
        quotas: Arc<Quotas>,
        budgets: Arc<Budgets>,
        cooldowns: Arc<Cooldowns>,
        store: Store,
    ) -> Self {
        Self(Arc::new(Inner {
            providers,
            prices,
            benchmarks,
            quotas,
            budgets,
            cooldowns,
            store,
            catalog: Mutex::default(),
            building: tokio::sync::Mutex::new(()),
            pins: Pins::default(),
        }))
    }

    /// The targets to try for a request that asks for an effort, or for none, in order.
    pub(crate) async fn route(
        &self,
        request: &impl Wire,
        asked: Option<ReasoningEffort>,
    ) -> Result<Vec<Target>, Error> {
        let tokens = input_tokens(request);
        if tokens > MAX_INPUT_TOKENS {
            let mut error = Error::bad_request(format!(
                "the input takes about {tokens} tokens; {RECOMMENDED} takes at most {MAX_INPUT_TOKENS}"
            ));
            error.body.code = Some("context_length_exceeded".into());
            error.body.param = Some("messages".into());
            return Err(error);
        }
        // An effort that slopfarm does not know counts as none.
        let asked = asked.filter(|effort| level(effort).is_some());
        let candidates = (self.candidates(asked.as_ref()).await)
            .map_err(|e| internal(format!("cannot read the spending of the budgets: {e}")))?;
        let now = SystemTime::now();
        let conversation = request.conversation();
        let pinned = conversation.and_then(|c| self.0.pins.get(c, now));
        let ranked = rank(
            &candidates,
            |c| self.usability(c, now),
            pinned.as_deref(),
            getrandom::u64().unwrap_or_default(),
        );
        let Some(first) = ranked.first() else {
            let errors = self.0.lock().errors.join("; ");
            let at = asked.map_or(String::new(), |effort| format!(" at the effort {effort}"));
            let mut error = Error::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                format!(
                    "no model for {RECOMMENDED} scores over {MIN_INTELLIGENCE}{at} and takes {MAX_INPUT_TOKENS} tokens. {errors}"
                ),
            );
            error.body.code = Some("no_model_available".into());
            return Err(error);
        };
        if let Some(conversation) = conversation {
            self.0.pins.set(conversation, first.target(), now);
        }
        let provider = |name: &str| self.0.providers.iter().find(|p| &*p.name == name).cloned();
        Ok(ranked
            .into_iter()
            .filter_map(|c| {
                Some(Target {
                    provider: provider(&c.provider)?,
                    model: c.model.clone(),
                    lacks: c.lacks.clone(),
                    routed: Some(Routed {
                        effort: c.effort.clone(),
                        name: c.name.clone(),
                        price: c.price,
                    }),
                })
            })
            .collect())
    }

    /// The routing model as it stands for requests that ask for no effort, for the
    /// dashboard.
    pub async fn status(&self) -> Result<RecommendedStatus, turso::Error> {
        let candidates = self.candidates(None).await?;
        let now = SystemTime::now();
        let ordered = order(&candidates, |c| self.usability(c, now));
        let best = best(&ordered);
        let pins = self.0.pins.count(now);
        let catalog = self.0.lock();
        Ok(RecommendedStatus {
            built: catalog.built,
            errors: catalog.errors.clone(),
            candidates: (ordered.into_iter().enumerate())
                .map(|(at, (c, usability))| CandidateStatus {
                    usability,
                    best: at < best,
                    conversations: pins.get(&c.target()).copied().unwrap_or_default(),
                    candidate: c.clone(),
                })
                .collect(),
            curve: catalog.curve,
        })
    }

    /// Whether a candidate can answer now: not past a limit its provider reports, nor
    /// past an upstream budget, nor cooling down.
    fn usability(&self, candidate: &Candidate, now: SystemTime) -> Usability {
        let target = candidate.target();
        let provider = self.0.providers.iter().find(|p| p.name == candidate.provider);
        if let Some(window) = provider.and_then(|p| self.0.quotas.used_up(p, &candidate.model)) {
            return Usability::Unusable {
                until: window.resets_at,
                reason: format!("limit used up: {}", window.name),
            };
        }
        if let Err(exceeded) = self.0.budgets.admit(Layer::Upstream, &target, now) {
            return Usability::Unusable {
                until: Some(now + exceeded.retry),
                reason: format!("budget used up: {}", exceeded.pattern),
            };
        }
        match self.0.cooldowns.of(&target, now) {
            Some(cooldown) => Usability::Unusable {
                until: Some(cooldown.until),
                reason: format!("failed recently: {}", cooldown.reason),
            },
            None => Usability::Usable,
        }
    }

    /// The candidates for a request that asks for an effort, or for none. The catalog is
    /// built again in the background once it is 10 minutes old. At first it comes from the
    /// model lists stored last, else the first build is waited for. Loads the budgets'
    /// spending, which usability needs.
    async fn candidates(&self, asked: Option<&ReasoningEffort>) -> Result<Vec<Candidate>, turso::Error> {
        self.0.budgets.load(&self.0.store).await?;
        let built = self.0.lock().built;
        match built {
            None if self.restore().await => self.refresh(),
            None => self.build().await,
            Some(at) if !current(at) => self.refresh(),
            Some(_) => {}
        }
        let (listings, curve) = {
            let catalog = self.0.lock();
            (catalog.listings.clone(), catalog.curve)
        };
        // A budget of the routing model charges list prices; a model without is no candidate.
        let budgeted = self.0.budgets.limit(Layer::Downstream, RECOMMENDED);
        Ok((listings.iter())
            .filter_map(|listing| listing.candidate(asked, &curve))
            .filter(|candidate| candidate.price.is_some() || !budgeted)
            .collect())
    }

    /// Builds the catalog again in the background.
    fn refresh(&self) {
        let this = self.clone();
        tokio::spawn(async move { this.build().await });
    }

    /// Fetches every provider's model list, stores it, and works out the candidates, unless
    /// another build just did. A list that cannot be fetched is the one stored last.
    async fn build(&self) {
        let _building = self.0.building.lock().await;
        if self.0.lock().built.is_some_and(current) {
            return;
        }
        let lists = join_all(
            self.0
                .providers
                .iter()
                .map(|p| async move { (p, list_models(p).await) }),
        )
        .await;
        let now = SystemTime::now();
        let mut errors = Vec::new();
        let mut stored = (stored_lists(&self.0.store).await)
            .inspect_err(|e| errors.push(format!("cannot read the stored model lists: {e}")))
            .unwrap_or_default();
        let mut models = Vec::new();
        for (provider, list) in lists {
            let name = &*provider.name;
            match list {
                Ok(list) => {
                    if let Err(e) = store_list(&self.0.store, name, now, &list).await {
                        errors.push(format!("cannot store the model list of {name}: {e}"));
                    }
                    models.push(list);
                }
                Err(error) => {
                    errors.push(format!("{name}: {}", error.body.message));
                    models.push(stored.remove(name).map(|(_, list)| list).unwrap_or_default());
                }
            }
        }
        self.assemble(models, errors, now).await;
    }

    /// Works out the candidates from the model lists stored last, if any are, so that the
    /// routing model answers at start before the lists are fetched again. They count as
    /// built when the oldest was fetched.
    async fn restore(&self) -> bool {
        let _building = self.0.building.lock().await;
        if self.0.lock().built.is_some() {
            return true;
        }
        let Some(mut stored) = (stored_lists(&self.0.store).await.ok()).filter(|lists| !lists.is_empty()) else {
            return false;
        };
        let oldest = stored
            .values()
            .map(|(fetched, _)| *fetched)
            .min()
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let models = (self.0.providers.iter())
            .map(|p| stored.remove(&*p.name).map(|(_, list)| list).unwrap_or_default())
            .collect();
        self.assemble(models, Vec::new(), oldest).await;
        true
    }

    /// Works out the candidates from the benchmarks and each provider's model list, in the
    /// order of the providers.
    async fn assemble(&self, models: Vec<Vec<Model>>, errors: Vec<String>, built: SystemTime) {
        let benchmarks = self.0.benchmarks.status().await;
        let sellers: Vec<Seller> = (self.0.providers.iter().zip(models))
            .map(|(provider, models)| {
                let offers = models.iter().filter_map(|model| {
                    let mut offer = provider.dialect.offer(model);
                    let price = self.0.prices.of(&provider.name, provider.dialect, &offer.model);
                    // The gateway refuses a request when a budget counts a target whose
                    // cost it cannot tell, so such a model is no candidate.
                    let target = format!("{}/{}", provider.name, offer.model);
                    let counted = self.0.budgets.limit(Layer::Upstream, &target);
                    if counted && price.is_none() && !provider.dialect.reports_costs() {
                        return None;
                    }
                    offer.price = price.map(|p| (p.input, p.output)).or(offer.price);
                    Some(offer)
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
        let listings = Arc::new(catalog(&benchmarks.models, &sellers));
        let mut catalog = self.0.lock();
        catalog.errors = (benchmarks.error.iter().map(|e| format!("benchmarks: {e}")))
            .chain(errors)
            .collect();
        catalog.listings = listings;
        catalog.curve = Curve::learn(&benchmarks.models);
        catalog.built = Some(built);
    }
}

/// Each provider's model list as stored last, with when it was fetched.
async fn stored_lists(store: &Store) -> Result<HashMap<String, (SystemTime, Vec<Model>)>, turso::Error> {
    let conn = store.connect()?;
    let mut rows = conn
        .query("SELECT provider, fetched, models FROM model_lists", ())
        .await?;
    let mut lists = HashMap::new();
    while let Some(row) = rows.next().await? {
        let models = serde_json::from_str(&row.get::<String>(2)?)
            .map_err(|e| turso::Error::Error(format!("a stored model list is not valid: {e}")))?;
        lists.insert(row.get::<String>(0)?, (time(row.get(1)?), models));
    }
    Ok(lists)
}

/// Stores a provider's model list in place of the one before.
async fn store_list(store: &Store, provider: &str, fetched: SystemTime, models: &[Model]) -> Result<(), turso::Error> {
    let models = serde_json::to_string(models).map_err(|e| turso::Error::Error(e.to_string()))?;
    (store.connect()?)
        .execute(
            "INSERT OR REPLACE INTO model_lists (provider, fetched, models) VALUES (?1, ?2, ?3)",
            (provider, millis(fetched), models),
        )
        .await?;
    Ok(())
}

/// Whether candidates built at `at` are current.
fn current(at: SystemTime) -> bool {
    SystemTime::now().duration_since(at).unwrap_or_default() < CURRENT
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Catalog> {
        self.catalog.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn benchmark(name: &str, slug: &str, intelligence: f64, cost: f64, price: (f64, f64)) -> Benchmark {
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
            price: Some(price),
        }
    }

    fn offer(model: &str, price: Option<(f64, f64)>, efforts: Option<&[&str]>, plan_share: Option<f64>) -> Offer {
        Offer {
            model: model.into(),
            context: Some(1_000_000),
            price,
            efforts: efforts.map(|e| e.iter().map(|e| ReasoningEffort::from(*e)).collect()),
            default_effort: None,
            plan_share,
            lacks: Vec::new(),
        }
    }

    /// The candidates of the catalog for a request that asks for an effort, or for none.
    fn candidates(benchmarks: &[Benchmark], sellers: &[Seller], asked: Option<&str>) -> Vec<Candidate> {
        let asked = asked.map(ReasoningEffort::from);
        let curve = Curve::learn(benchmarks);
        (catalog(benchmarks, sellers).iter())
            .filter_map(|listing| listing.candidate(asked.as_ref(), &curve))
            .collect()
    }

    /// Candidates as their model's name, effort, score, cost per task and benchmark.
    fn runs(candidates: Vec<Candidate>) -> Vec<(String, String, f64, f64, String)> {
        let round = |value: f64, digits: i32| (value * 10f64.powi(digits)).round() / 10f64.powi(digits);
        (candidates.into_iter())
            .map(|c| {
                let cost = c.cost.unwrap();
                (
                    c.name,
                    c.effort.to_string(),
                    round(c.intelligence, 1),
                    round(cost, 2),
                    c.benchmark,
                )
            })
            .collect()
    }

    #[test]
    fn benchmarks_name_their_setting() {
        let cases = [
            (
                "Gemini 4 Argon (High)",
                "gemini-4-argon",
                "gemini-4-argon",
                Some(Setting::Effort(ReasoningEffort::High)),
            ),
            (
                "Gemini 4 Argon (Medium)",
                "gemini-4-argon-medium",
                "gemini-4-argon",
                Some(Setting::Effort(ReasoningEffort::Medium)),
            ),
            (
                "Claude Fable 5.2 (Max, Default Fallback)",
                "claude-fable-5-2",
                "claude-fable-5-2",
                Some(Setting::Effort(ReasoningEffort::Max)),
            ),
            (
                "GPT-6.1 Terra (Non-reasoning)",
                "gpt-6-1-terra-non-reasoning",
                "gpt-6-1-terra",
                Some(Setting::Effort(ReasoningEffort::None)),
            ),
            ("Qwen4 Max", "qwen4-max", "qwen4-max", Some(Setting::Default)),
            ("MiniMax-M4", "minimax-m4", "minimax-m4", Some(Setting::Default)),
            (
                "Kimi K3.1 Pro",
                "kimi-k3-1-pro",
                "kimi-k3-1-pro",
                Some(Setting::Default),
            ),
            (
                "Qwen4 Max (Max)",
                "qwen4-max",
                "qwen4-max",
                Some(Setting::Effort(ReasoningEffort::Max)),
            ),
            (
                "Qwen4 Max (High)",
                "qwen4-max-high",
                "qwen4-max",
                Some(Setting::Effort(ReasoningEffort::High)),
            ),
            ("Claude Sonnet 4.6 (Non-reasoning, High)", "claude-sonnet-4-6", "", None),
            ("DeepSeek V4 (Reasoning)", "deepseek-v4-reasoning", "", None),
        ];
        for (name, slug, key, setting) in cases {
            assert_eq!(measured(name, slug), setting.map(|s| (key.to_owned(), s)), "{name}");
        }
        assert_eq!(key("moonshotai/kimi-k3.1-pro"), "kimi-k3-1-pro");
        assert_eq!(key("nvidia/nemotron-3.5-lightning:free"), "nemotron-3-5-lightning");
        assert_eq!(key("hy4-flash-free"), "hy4-flash", "OpenCode's free models");
        assert_eq!(key("MiniMax-M4"), "minimax-m4");
        assert_eq!(key("openai/gpt-6:batch"), "gpt-6:batch", "never matches");
    }

    /// The candidates as on 2026-12-06: Go's prices are Artificial Analysis's.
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
            // Cheaper than at high effort, and over 40, but not the highest effort.
            benchmark("Gemini 4 Argon (Low)", "gemini-4-argon-low", 42.0, 3.0, (4.0, 20.0)),
            benchmark("Kimi K3.1 Pro", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0)),
            benchmark("MiniMax-M4", "minimax-m4", 47.0, 1.74, (0.8, 3.1)),
            benchmark("Step 5", "step-5", 40.0, 1.0, (1.0, 2.7)),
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
                    default_effort: Some(ReasoningEffort::Max),
                    ..offer(
                        "kimi-k3.1-pro",
                        Some((2.0, 10.0)),
                        Some(&["low", "high", "max"]),
                        Some(10.0 / 60.0),
                    )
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
        candidates(&benchmarks, &[go, minimax, router], None)
    }

    #[test]
    fn each_model_runs_at_its_default_priced_by_how_it_is_paid() {
        let today = today();
        let seen: Vec<_> = (today.iter())
            .map(|c| {
                (
                    c.target(),
                    c.tier,
                    c.effort.clone(),
                    c.cost.map(|cost| (cost * 100.0).round() / 100.0),
                )
            })
            .collect();
        use ReasoningEffort::{Low, Max, Medium};
        assert_eq!(
            seen,
            [
                // No list names its default.
                ("go/gemini-4-argon".into(), Tier::Plan, Medium, Some(5.75)),
                ("go/kimi-k3.1-pro".into(), Tier::Plan, Max, Some(0.61)),
                ("go/minimax-m4".into(), Tier::Plan, Medium, Some(1.16)),
                ("minimax/MiniMax-M4".into(), Tier::Plan, Medium, Some(0.35)),
                // Cheaper on OpenRouter than at Artificial Analysis's price, and at the
                // default that Go's list names.
                ("router/moonshotai/kimi-k3.1-pro".into(), Tier::Usage, Max, Some(2.04)),
                // The only effort it takes.
                ("router/lab/free-one:free".into(), Tier::Free, Low, Some(0.0)),
                ("router/lab/free-two:free".into(), Tier::Free, Medium, Some(0.0)),
            ],
            "Step 5 scores 40, not over it"
        );
        let free = &today[5];
        let price = Price {
            input: 1.0,
            output: 1.0,
            cached_input: Some(0.1),
        };
        assert_eq!(
            (free.name.as_str(), free.price),
            ("free-one", Some(price)),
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
        assert!(catalog(&benchmarks, &[go]).is_empty());
    }

    #[test]
    fn a_model_runs_at_the_effort_asked_for_else_at_its_default() {
        let sol = |name: &str, slug: &str, intelligence, cost| benchmark(name, slug, intelligence, cost, (1.25, 10.0));
        let benchmarks = [
            sol("GPT-6.2 Sol (Low)", "gpt-6-2-sol-low", 41.0, 0.18),
            sol("GPT-6.2 Sol (Medium)", "gpt-6-2-sol-medium", 52.0, 0.41),
            sol("GPT-6.2 Sol (High)", "gpt-6-2-sol-high", 55.0, 0.56),
            sol("GPT-6.2 Sol (Max)", "gpt-6-2-sol", 57.0, 1.01),
            benchmark("Kimi K3.1 Pro", "kimi-k3-1-pro", 47.0, 3.68, (2.0, 10.0)),
            benchmark("Gemini 4 Argon (Low)", "gemini-4-argon-low", 38.0, 5.0, (4.0, 20.0)),
            benchmark(
                "Gemini 4 Argon (Medium)",
                "gemini-4-argon-medium",
                48.0,
                8.63,
                (4.0, 20.0),
            ),
            benchmark("Gemini 4 Argon (High)", "gemini-4-argon", 51.0, 7.06, (4.0, 20.0)),
            benchmark("MiniMax-M4", "minimax-m4", 47.0, 1.74, (0.8, 3.1)),
            benchmark(
                "GPT-6.1 Terra (Non-reasoning)",
                "gpt-6-1-terra-non-reasoning",
                30.0,
                0.23,
                (0.4, 1.6),
            ),
            benchmark("GPT-6.1 Terra (High)", "gpt-6-1-terra-high", 43.0, 0.26, (0.4, 1.6)),
        ];
        let defaulting = |offer: Offer, default: &str| Offer {
            default_effort: Some(default.into()),
            ..offer
        };
        let seller = Seller {
            provider: "p".into(),
            plan: false,
            multiplier: 1.0,
            offers: vec![
                defaulting(
                    offer(
                        "openai/gpt-6.2-sol",
                        Some((1.25, 10.0)),
                        Some(&["max", "xhigh", "high", "medium", "low"]),
                        None,
                    ),
                    "medium",
                ),
                defaulting(
                    offer("kimi-k3.1-pro", Some((2.0, 10.0)), Some(&["low", "high", "max"]), None),
                    "max",
                ),
                offer(
                    "gemini-4-argon",
                    Some((4.0, 20.0)),
                    Some(&["low", "medium", "high"]),
                    None,
                ),
                offer("MiniMax-M4", Some((0.8, 3.1)), None, None),
                defaulting(
                    offer("openai/gpt-6.1-terra", Some((0.4, 1.6)), Some(&["high", "none"]), None),
                    "none",
                ),
            ],
        };
        // Another provider names Gemini 4 Argon's default, though it takes too little input.
        let other = Seller {
            provider: "q".into(),
            plan: false,
            multiplier: 1.0,
            offers: vec![Offer {
                context: Some(200_000),
                ..defaulting(offer("google/gemini-4-argon", None, None, None), "high")
            }],
        };
        let sellers = [seller, other];
        let at = |asked| runs(candidates(&benchmarks, &sellers, asked));
        let run = |name: &str, effort: &str, score, cost, benchmark: &str| {
            (name.to_owned(), effort.to_owned(), score, cost, benchmark.to_owned())
        };
        assert_eq!(
            at(None),
            [
                run("gpt-6-2-sol", "medium", 52.0, 0.41, "GPT-6.2 Sol (Medium)"),
                run("kimi-k3-1-pro", "max", 47.0, 3.68, "Kimi K3.1 Pro"),
                run("gemini-4-argon", "high", 51.0, 7.06, "Gemini 4 Argon (High)"),
                // No list names its default.
                run("minimax-m4", "medium", 47.0, 1.74, "MiniMax-M4"),
                // Its list's default is no reasoning; it takes high, not medium.
                run("gpt-6-1-terra", "high", 43.0, 0.26, "GPT-6.1 Terra (High)"),
            ]
        );
        // Kimi's default setting is at max: two steps lower at high; MiniMax-M4's at
        // medium: one step higher.
        assert_eq!(
            at(Some("high")),
            [
                run("gpt-6-2-sol", "high", 55.0, 0.56, "GPT-6.2 Sol (High)"),
                run("kimi-k3-1-pro", "high", 43.0, 1.64, "Kimi K3.1 Pro (estimated)"),
                run("gemini-4-argon", "high", 51.0, 7.06, "Gemini 4 Argon (High)"),
                run("minimax-m4", "high", 50.0, 2.44, "MiniMax-M4 (estimated)"),
                run("gpt-6-1-terra", "high", 43.0, 0.26, "GPT-6.1 Terra (High)"),
            ]
        );
        assert_eq!(
            at(Some("medium")),
            [
                run("gpt-6-2-sol", "medium", 52.0, 0.41, "GPT-6.2 Sol (Medium)"),
                run("gemini-4-argon", "medium", 48.0, 8.63, "Gemini 4 Argon (Medium)"),
                run("minimax-m4", "medium", 47.0, 1.74, "MiniMax-M4"),
                run("gpt-6-1-terra", "high", 43.0, 0.26, "GPT-6.1 Terra (High)"),
            ],
            "Kimi takes low, not medium, and scores 33 there"
        );
        assert_eq!(
            at(Some("none")),
            [run("gpt-6-2-sol", "low", 41.0, 0.18, "GPT-6.2 Sol (Low)")],
            "Sol and Kimi take nothing lower than low, Kimi estimated at 33 there; GPT-6.1 Terra scores 30 without reasoning"
        );
    }

    #[test]
    fn unmeasured_efforts_are_estimated_and_scores_rise_with_the_effort() {
        let fable = |label: &str, slug: &str, intelligence, cost| {
            benchmark(
                &format!("Claude Fable 5.1 ({label})"),
                slug,
                intelligence,
                cost,
                (5.0, 25.0),
            )
        };
        let benchmarks = [
            fable("Low", "claude-fable-5-1-low", 40.0, 1.0),
            fable("High", "claude-fable-5-1-high", 48.0, 2.0),
            fable("Xhigh", "claude-fable-5-1-xhigh", 51.0, 3.0),
            // A fluke: lower than at xhigh.
            fable("Max", "claude-fable-5-1", 49.0, 2.5),
        ];
        let seller = Seller {
            provider: "p".into(),
            plan: false,
            multiplier: 1.0,
            offers: vec![offer("anthropic/claude-fable-5.1", Some((5.0, 25.0)), None, None)],
        };
        let at = |asked| runs(candidates(&benchmarks, std::slice::from_ref(&seller), asked));
        let fable = |effort: &str, score, cost, benchmark: &str| {
            vec![(
                "claude-fable-5-1".to_owned(),
                effort.to_owned(),
                score,
                cost,
                benchmark.to_owned(),
            )]
        };
        // Between low and high along the curve: 7 of the 10 points it gains from low to
        // high, and the cost in the same proportion.
        assert_eq!(at(None), fable("medium", 45.6, 1.58, "Claude Fable 5.1 (estimated)"));
        assert_eq!(at(Some("max")), fable("max", 51.0, 2.5, "Claude Fable 5.1 (Max)"));
        assert_eq!(at(Some("minimal")), [], "38: 2 below low");
    }

    #[test]
    fn estimates_follow_the_curve_between_and_beyond_what_was_measured() {
        let rise = |at: usize| [0.0, 2.0, 4.0, 11.0, 14.0, 16.0, 18.0][at];
        let measured = [(2, 40.0), (4, 50.0)];
        let at = |level| infer(&measured, rise, level);
        assert_eq!(
            [1, 2, 3, 4, 6].map(at),
            [Some(38.0), Some(40.0), Some(47.0), Some(50.0), Some(54.0)]
        );
        assert_eq!(infer(&[], rise, 3), None);
    }

    #[test]
    fn the_curve_takes_the_median_step_where_enough_models_tell() {
        // Five models measured at low, medium and high, with what they gain at each step.
        let mut benchmarks = Vec::new();
        let gains = [(-3.0, 1.0), (-2.0, 2.0), (-1.0, 3.0), (4.0, 4.0), (5.0, -5.0)];
        for (model, (to_medium, to_high)) in gains.into_iter().enumerate() {
            let at = |label: &str, slug: &str, intelligence, cost| {
                benchmark(
                    &format!("M{model} ({label})"),
                    &format!("m{model}{slug}"),
                    intelligence,
                    cost,
                    (1.0, 1.0),
                )
            };
            benchmarks.extend([
                at("Low", "-low", 40.0, 1.0),
                at("Medium", "-medium", 40.0 + to_medium, 2.0),
                at("High", "", 40.0 + to_medium + to_high, 3.0),
            ]);
        }
        let curve = Curve::learn(&benchmarks);
        let steps: Vec<_> = (curve.steps())
            .map(|(from, to, step)| {
                (
                    format!("{from} → {to}"),
                    step.score,
                    (step.cost * 100.0).round() / 100.0,
                    step.models,
                )
            })
            .collect();
        let step = |efforts: &str, score, cost, models| (efforts.to_owned(), score, cost, models);
        assert_eq!(
            steps,
            [
                step("none → minimal", 2.0, 1.2, 0),
                step("minimal → low", 2.0, 1.2, 0),
                // A median of -1 points: never down.
                step("low → medium", 0.0, 2.0, 5),
                step("medium → high", 2.0, 1.5, 5),
                step("high → xhigh", 2.0, 1.4, 0),
                step("xhigh → max", 2.0, 1.6, 0),
            ]
        );
    }

    #[test]
    fn free_comes_first_then_plans_then_usage_cheapest_first() {
        let candidates = today();
        let all_usable = |_: &Candidate| Usability::Usable;
        let targets = |ranked: Vec<&Candidate>| ranked.iter().map(|c| c.target()).collect::<Vec<_>>();
        assert_eq!(
            targets(rank(&candidates, all_usable, None, 0)),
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

        // Free tiers limit requests, not tokens: the free model that scores best is the best.
        let picks: Vec<_> = (0..4)
            .map(|random| rank(&candidates, all_usable, None, random)[0].target())
            .collect();
        assert!(picks.iter().all(|t| t == "router/lab/free-two:free"), "{picks:?}");

        // Without the free models, the best are the plans within 1.5 times the cheapest.
        let paid: Vec<Candidate> = candidates.into_iter().filter(|c| c.tier != Tier::Free).collect();
        let ordered = order(&paid, all_usable);
        let best: Vec<String> = ordered[..best(&ordered)].iter().map(|(c, _)| c.target()).collect();
        assert_eq!(best, ["minimax/MiniMax-M4"], "0.61 is more than 1.5 times 0.35");
        let picks: Vec<_> = (0..4)
            .map(|random| rank(&paid, all_usable, None, random)[0].target())
            .collect();
        assert!(picks.iter().all(|t| t == "minimax/MiniMax-M4"));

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
        let firsts: Vec<_> = (0..2)
            .map(|random| rank(&two, used_up, None, random)[0].target())
            .collect();
        assert_eq!(
            firsts,
            ["go-2/kimi-k3.1-pro", "go/kimi-k3.1-pro"],
            "a random one of the best"
        );
        let ranked = targets(rank(&two, used_up, Some("go/gemini-4-argon"), 0));
        assert_eq!(ranked[0], "go/gemini-4-argon", "a conversation keeps its model");
        assert_eq!(
            ranked[ranked.len() - 2..],
            ["router/moonshotai/kimi-k3.1-pro", "minimax/MiniMax-M4"],
            "what cannot answer comes last, what can again soonest at the end"
        );
        let ranked = targets(rank(&two, used_up, Some("minimax/MiniMax-M4"), 0));
        assert_eq!(ranked[0], "go-2/kimi-k3.1-pro", "unless its model cannot answer");
        let ranked = targets(rank(&paid, all_usable, Some("router/moonshotai/kimi-k3.1-pro"), 0));
        assert_eq!(ranked[0], "minimax/MiniMax-M4", "or a cheaper tier can");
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
