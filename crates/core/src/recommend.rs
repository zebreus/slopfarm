//! The routing models `slopfarm/recommended-option` and
//! `slopfarm/dangerously-skip-refusals`. Each picks among the models of the providers
//! that name it, of those that Artificial Analysis scores at their best setting: over 40
//! for the recommended option, whatever the score for the other. It picks a free one
//! before one on a plan before one paid by use. Free ones go by score, since free tiers
//! limit requests, not tokens; the others by what one task of the Intelligence Index
//! would cost. A model that Artificial Analysis does not list counts if it is rated like
//! one it lists.
//! A model's best setting is the one that Artificial Analysis measured and its provider
//! takes with the highest score, the cheaper of two. A model runs there, unless the
//! consumer asks for an effort: then at that one, or the nearest its provider takes.
//! A conversation keeps its model while the provider's prompt cache lasts; after
//! that it gets a new random pick among the best. Requests take at most 350,000 tokens of
//! input. Answers name the model and count against the routing model's budgets the same
//! whichever provider answers: by its name at every provider, at its list price. Each
//! routing model has its own catalog and pins.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use slopfarm_downstream::{Error, StatusCode};
use slopfarm_types::{Model, ReasoningEffort, Value};
use slopfarm_upstream::{Feature, Offer, Price, Wire};

use crate::benchmarks::{Benchmark, Benchmarks};
use crate::budget::{Budgets, Layer};
use crate::config::Rating;
use crate::cooldown::Cooldowns;
use crate::gateway::{Provider, Routed, Target, internal, list_models};
use crate::journal::{Store, millis, time};
use crate::pricing::Prices;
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

    /// The Intelligence Index that its models must score more than; `None` for any score.
    pub fn floor(self) -> Option<f64> {
        match self {
            Self::Recommended => Some(40.0),
            Self::SkipRefusals => None,
        }
    }
}

/// The most tokens of input a request may take; models must take at least as many.
const MAX_INPUT_TOKENS: u64 = 350_000;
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
    /// The effort of its best setting, or its rating's, sent unless the consumer asks for
    /// one; `None` for the model's default, which sends none.
    pub effort: Option<ReasoningEffort>,
    /// The efforts its provider takes, if it says.
    pub efforts: Option<Vec<ReasoningEffort>>,
    pub tier: Tier,
    /// What one task of the Intelligence Index counts against budgets on this target, in
    /// USD; `None` if Artificial Analysis does not say.
    pub cost: Option<f64>,
    pub intelligence: f64,
    /// Artificial Analysis's name of the model and its best setting, such as
    /// `Gemini 4 Argon (High)`; for a rated model, that of the model it is rated like with
    /// the points, such as `GLM-5.3 (Max) -2`.
    pub benchmark: String,
    /// The model's name at every provider: Artificial Analysis's slug without the setting,
    /// such as `kimi-k3-1-pro`.
    pub name: String,
    /// The list price that its answers are charged at, for the budgets of the routing model:
    /// Artificial Analysis's, else and for a rated model the provider's; cached input at a
    /// tenth of input.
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
/// OpenRouter's `:free`, OpenCode's `-free` and the `-contributor` of variants that
/// train on requests.
fn key(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or(name);
    let key = last.to_lowercase().replace(['.', '_', ' '], "-");
    let key = key
        .strip_suffix(":free")
        .or_else(|| key.strip_suffix("-free"))
        .unwrap_or(&key);
    key.strip_suffix("-contributor").unwrap_or(key).to_owned()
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
/// over `floor` at their best setting: of the settings it measured and the provider takes,
/// the one with the highest score, the cheaper of two. A provider takes the model's
/// default, and the efforts its list names, or every effort if the list names none. A
/// rated model that Artificial Analysis does not score has the settings of the model it is
/// rated like, with its points added.
fn catalog(
    benchmarks: &[Benchmark],
    ratings: &BTreeMap<String, Rating>,
    floor: Option<f64>,
    sellers: &[Seller],
) -> Vec<Candidate> {
    let scored = by_model(benchmarks);
    let ratings: HashMap<_, _> = ratings.iter().map(|(model, rating)| (key(model), rating)).collect();
    let mut candidates = Vec::new();
    for seller in sellers {
        for offer in &seller.offers {
            let name = key(&offer.model);
            let rated = || {
                let rating = *ratings.get(&name)?;
                Some((scored.get(&key(&rating.like))?, Some(rating)))
            };
            let Some((measured, rating)) = scored.get(&name).map(|own| (own, None)).or_else(rated) else {
                continue;
            };
            if offer.context.is_some_and(|context| context < MAX_INPUT_TOKENS) {
                continue;
            }
            let takes = |effort: &Option<ReasoningEffort>| {
                (offer.efforts.as_ref().zip(effort.as_ref())).is_none_or(|(efforts, effort)| efforts.contains(effort))
            };
            let best = (measured.iter().filter(|(_, effort)| takes(effort))).max_by(|(a, _), (b, _)| {
                score(a)
                    .total_cmp(&score(b))
                    .then(by_cost(b.cost_per_task, a.cost_per_task))
            });
            let (floor, points) = (floor.unwrap_or(f64::NEG_INFINITY), rating.map_or(0.0, |r| r.points));
            if let Some((benchmark, effort)) = best.filter(|(benchmark, _)| score(benchmark) + points > floor) {
                candidates.push(seller.priced(offer, name, benchmark, effort.clone(), rating));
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
            Some((input, output)) if input == 0.0 && output == 0.0 => Tier::Free,
            _ if self.plan || offer.plan_share.is_some() => Tier::Plan,
            _ => Tier::Usage,
        };
        // Artificial Analysis prices a task at its own price; the provider's may differ, and
        // a rated model's task takes the tokens of the model it is rated like at its own.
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
        // A rated model's list price is its own, not that of the model it is rated like.
        let listed = benchmark.price.filter(|_| rating.is_none());
        let price = (listed.into_iter().chain(offer.price))
            .find(|(input, output)| input + output > 0.0)
            .map(|(input, output)| Price {
                input,
                output,
                cached_input: Some(input * CACHED),
            });
        let points = rating.map_or(0.0, |r| r.points);
        Candidate {
            provider: self.provider.clone(),
            model: offer.model.clone(),
            effort: rating.and_then(|r| r.effort.clone()).or(effort),
            efforts: offer.efforts.clone(),
            tier,
            cost,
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

/// A routing model, for the gateway and the dashboard.
#[derive(Debug, Clone)]
pub struct Recommender(Arc<Inner>);

/// What every routing model reads, shared with the gateway.
#[derive(Debug, Clone)]
pub(crate) struct Shared {
    pub(crate) prices: Prices,
    pub(crate) benchmarks: Benchmarks,
    /// Ratings of models that Artificial Analysis does not score, by model name.
    pub(crate) ratings: BTreeMap<String, Rating>,
    pub(crate) quotas: Arc<Quotas>,
    pub(crate) budgets: Arc<Budgets>,
    pub(crate) cooldowns: Arc<Cooldowns>,
    /// Where the budgets' spending from before the start is, and the model lists.
    pub(crate) store: Store,
}

#[derive(Debug)]
struct Inner {
    model: RoutingModel,
    /// The providers that name it.
    providers: Vec<Arc<Provider>>,
    shared: Shared,
    catalog: Mutex<Catalog>,
    /// Held while the catalog is built, so that only one build runs.
    building: tokio::sync::Mutex<()>,
    pins: Pins,
}

#[derive(Debug, Default)]
struct Catalog {
    candidates: Arc<Vec<Candidate>>,
    built: Option<SystemTime>,
    /// Why providers' lists or the benchmarks could not be read.
    errors: Vec<String>,
}

/// A routing model as it stands.
#[derive(Debug, Clone)]
pub struct RecommendedStatus {
    /// When the candidates were worked out.
    pub built: Option<SystemTime>,
    /// Why providers' lists or the benchmarks could not be read.
    pub errors: Vec<String>,
    /// Every candidate in the order a new conversation would try them.
    pub candidates: Vec<CandidateStatus>,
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
    /// The routing model `model` over the providers that name it.
    pub(crate) fn new(model: RoutingModel, providers: Vec<Arc<Provider>>, shared: Shared) -> Self {
        Self(Arc::new(Inner {
            model,
            providers,
            shared,
            catalog: Mutex::default(),
            building: tokio::sync::Mutex::new(()),
            pins: Pins::default(),
        }))
    }

    pub fn model(&self) -> RoutingModel {
        self.0.model
    }

    /// Its entry in the model list, with the input it takes.
    pub(crate) fn listed(&self) -> Model {
        let mut model = Model::new(self.0.model.name(), "slopfarm");
        model.extra.insert("context_length".into(), MAX_INPUT_TOKENS.into());
        model
    }

    /// The targets to try for a request that asks for an effort, or for none, in order.
    pub(crate) async fn route(
        &self,
        request: &impl Wire,
        asked: Option<ReasoningEffort>,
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
        let candidates =
            (self.candidates().await).map_err(|e| internal(format!("cannot read the spending of the budgets: {e}")))?;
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
            let over = (self.0.model.floor()).map_or(String::new(), |floor| format!(" over {floor}"));
            let message =
                format!("no model for {name} has a score{over} and takes {MAX_INPUT_TOKENS} tokens. {errors}");
            return Err(
                Error::new(StatusCode::SERVICE_UNAVAILABLE, "server_error", message).with_code("no_model_available")
            );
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

    /// The routing model as it stands, for the dashboard.
    pub async fn status(&self) -> Result<RecommendedStatus, turso::Error> {
        let candidates = self.candidates().await?;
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
        })
    }

    /// Whether a candidate can answer now: not past a limit its provider reports, nor
    /// past an upstream budget, nor cooling down.
    fn usability(&self, candidate: &Candidate, now: SystemTime) -> Usability {
        let target = candidate.target();
        let provider = self.0.providers.iter().find(|p| p.name == candidate.provider);
        if let Some(window) = provider.and_then(|p| self.0.shared.quotas.used_up(p, &candidate.model)) {
            return Usability::Unusable {
                until: window.resets_at,
                reason: format!("limit used up: {}", window.name),
            };
        }
        if let Err(exceeded) = self.0.shared.budgets.admit(Layer::Upstream, &target, now) {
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

    /// The candidates. The catalog is built again in the background once it is 10 minutes
    /// old. At first it comes from the model lists stored last, else the first build is
    /// waited for. Loads the budgets' spending, which usability needs.
    async fn candidates(&self) -> Result<Vec<Candidate>, turso::Error> {
        let Shared { budgets, store, .. } = &self.0.shared;
        budgets.load(store).await?;
        let built = self.0.lock().built;
        match built {
            None if self.restore().await => self.refresh(),
            None => self.build().await,
            Some(at) if !current(at) => self.refresh(),
            Some(_) => {}
        }
        let candidates = self.0.lock().candidates.clone();
        // A budget of the routing model charges list prices; a model without is no candidate.
        let budgeted = budgets.limit(Layer::Downstream, self.0.model.name());
        Ok((candidates.iter())
            .filter(|candidate| candidate.price.is_some() || !budgeted)
            .cloned()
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
        let lists = join_all(self.0.providers.iter().map(|p| async move {
            self.0.shared.prices.fetched().ready(p).await;
            (p, list_models(p).await)
        }))
        .await;
        let now = SystemTime::now();
        let mut errors = Vec::new();
        let mut stored = (stored_lists(&self.0.shared.store).await)
            .inspect_err(|e| errors.push(format!("cannot read the stored model lists: {e}")))
            .unwrap_or_default();
        let mut models = Vec::new();
        for (provider, list) in lists {
            let name = &*provider.name;
            match list {
                Ok(list) => {
                    if let Err(e) = store_list(&self.0.shared.store, name, now, &list).await {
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

    /// Works out the candidates from the model lists of its providers stored last, if any
    /// are, so that the routing model answers at start before the lists are fetched again,
    /// and from the prices that providers publish. They count as built when the oldest list
    /// was fetched.
    async fn restore(&self) -> bool {
        let _building = self.0.building.lock().await;
        if self.0.lock().built.is_some() {
            return true;
        }
        let mut stored = stored_lists(&self.0.shared.store).await.unwrap_or_default();
        let lists: Vec<_> = (self.0.providers.iter()).map(|p| stored.remove(&*p.name)).collect();
        let Some(oldest) = lists.iter().flatten().map(|(fetched, _)| *fetched).min() else {
            return false;
        };
        let fetched = self.0.shared.prices.fetched();
        join_all(self.0.providers.iter().map(|p| fetched.ready(p))).await;
        let models = (lists.into_iter())
            .map(|list| list.map(|(_, models)| models).unwrap_or_default())
            .collect();
        self.assemble(models, Vec::new(), oldest).await;
        true
    }

    /// Works out the candidates from the benchmarks and each provider's model list, in the
    /// order of the providers.
    async fn assemble(&self, models: Vec<Vec<Model>>, errors: Vec<String>, built: SystemTime) {
        let Shared {
            prices,
            benchmarks,
            ratings,
            budgets,
            ..
        } = &self.0.shared;
        let benchmarks = benchmarks.status().await;
        let sellers: Vec<Seller> = (self.0.providers.iter().zip(models))
            .map(|(provider, models)| {
                let efforts = (provider.client.get().capabilities()).supports(Feature::ReasoningEffort);
                let offers = models.iter().filter_map(|model| {
                    let mut offer = provider.dialect.offer(model);
                    // A provider that takes no effort runs every model at its default.
                    if !efforts {
                        offer.efforts = Some(Vec::new());
                    }
                    let price = prices.of(&provider.name, provider.dialect, &offer.model);
                    // The gateway refuses a request when a budget counts a target whose
                    // cost it cannot tell, so such a model is no candidate.
                    let target = format!("{}/{}", provider.name, offer.model);
                    let counted = budgets.limit(Layer::Upstream, &target);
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
        let candidates = Arc::new(catalog(&benchmarks.models, ratings, self.0.model.floor(), &sellers));
        let scored = by_model(&benchmarks.models);
        let unrated = (ratings.iter())
            .filter(|(_, rating)| !scored.is_empty() && !scored.contains_key(&key(&rating.like)))
            .map(|(model, rating)| {
                format!(
                    "{model} is rated like {}, which Artificial Analysis does not list",
                    rating.like
                )
            });
        let mut catalog = self.0.lock();
        catalog.errors = (benchmarks.error.iter().map(|e| format!("benchmarks: {e}")))
            .chain(unrated)
            .chain(errors)
            .collect();
        catalog.candidates = candidates;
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
            // Cheaper than at high effort, and over 40, but it scores lower.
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
                offer(
                    "kimi-k3.1-pro",
                    Some((2.0, 10.0)),
                    Some(&["low", "high", "max"]),
                    Some(10.0 / 60.0),
                ),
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
        catalog(
            &benchmarks,
            &BTreeMap::new(),
            RoutingModel::Recommended.floor(),
            &[go, minimax, router],
        )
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
                    c.cost.map(|cost| (cost * 100.0).round() / 100.0),
                )
            })
            .collect();
        use ReasoningEffort::{High, Low};
        assert_eq!(
            seen,
            [
                ("go/gemini-4-argon".into(), Tier::Plan, Some(High), Some(4.71)),
                // Measured at its default only: no effort is sent.
                ("go/kimi-k3.1-pro".into(), Tier::Plan, None, Some(0.61)),
                ("go/minimax-m4".into(), Tier::Plan, None, Some(1.16)),
                ("minimax/MiniMax-M4".into(), Tier::Plan, None, Some(0.35)),
                // Cheaper on OpenRouter than at Artificial Analysis's price.
                ("router/moonshotai/kimi-k3.1-pro".into(), Tier::Usage, None, Some(2.04)),
                ("router/lab/free-one:free".into(), Tier::Free, Some(Low), Some(0.0)),
                ("router/lab/free-two:free".into(), Tier::Free, None, Some(0.0)),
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
        assert!(catalog(&benchmarks, &BTreeMap::new(), None, &[go]).is_empty());
    }

    #[test]
    fn the_best_setting_scores_highest_and_costs_least_of_those_the_provider_takes() {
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
            benchmark("GPT-6.1 Terra (High)", "gpt-6-1-terra-high", 40.0, 0.26, (0.4, 1.6)),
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
                    // Takes no high.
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
        let best: Vec<_> = (catalog(
            &benchmarks,
            &BTreeMap::new(),
            RoutingModel::Recommended.floor(),
            &sellers,
        )
        .into_iter())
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
                setting("p/gemini-4-argon", Some("medium"), "Gemini 4 Argon (Medium)"),
                setting("p/kimi-k3.1-pro", None, "Kimi K3.1 Pro"),
                setting("q/kimi-k3.1-pro", None, "Kimi K3.1 Pro"),
            ],
            "GPT-6.1 Terra scores 40 at best"
        );
    }

    #[test]
    fn each_routing_model_takes_the_scores_over_its_floor() {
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
        let targets = |model: RoutingModel| {
            let candidates = catalog(
                &benchmarks,
                &BTreeMap::new(),
                model.floor(),
                std::slice::from_ref(&seller),
            );
            candidates.iter().map(Candidate::target).collect::<Vec<_>>()
        };
        assert!(targets(RoutingModel::Recommended).is_empty(), "32 is not over 40");
        assert_eq!(
            targets(RoutingModel::SkipRefusals),
            ["p/glm-5.3"],
            "whatever the score, but not without one"
        );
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
                like: like.into(),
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
        // GLM-5.3's tokens for a task, at Ablitron's price rather than GLM-5.3's.
        let cost = 5.01 * (3.0 * 3.9 + 6.5) / (3.0 * 1.4 + 4.4);
        assert!((pro.cost.unwrap() - cost).abs() < 1e-9, "{:?}", pro.cost);
        assert_eq!(pro.price.map(|p| (p.input, p.output)), Some((3.9, 6.5)));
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
