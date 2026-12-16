//! The routing model `slopfarm/recommended-option`. It picks among the models of the
//! providers that name it, for each endpoint from candidates of its own, which a benchmark
//! of the endpoint scores at least a floor. Chats go to the models that Artificial
//! Analysis scores at least 29 by default at their best setting; a model that Artificial
//! Analysis does not list counts if it is rated like one it lists. Decisions go to the
//! decision models whose context is known that DecisionBench scores at least 60 by
//! default, if it is configured.
//! A request goes to the model whose provider has the longest start of it cached, of those
//! that can answer. Where several have it, or none has any, it gets a pick: one of them at
//! random. A model's chance falls with how far it is from the best value: what a request
//! is expected to cost on it, as [`cost`](crate::cost) works it out, with 5 points of
//! score worth twice the cost. The chance falls again with how far the model is from its
//! provider's frontier of score and cost, and grows towards a preferred score if one is
//! set, for chats alone so far.
//! A model's best setting is the one that Artificial Analysis measured with the highest
//! score, the cheaper of two, of those its provider can run. A model runs there, at the
//! nearest effort its provider takes, unless the consumer asks for an effort: then at that
//! one, or the nearest its provider takes.
//! Chats take at most 350,000 tokens of input, decisions at most 100,000 and only as many
//! as their models take, and requests go only to models that take their images, audio and
//! files. Answers name the
//! model the same whichever provider answers, and count against the budgets of the routing
//! model and of the client what they cost; a free model's at its list price.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::{OptionFuture, join_all};
use serde::Deserialize;
use slopfarm_downstream::Error;
use slopfarm_types::{ChatRequest, DecisionRequest, Endpoint, Model, ReasoningEffort};
use slopfarm_upstream::{Capabilities, Feature, Offer, Price, Uncensored};

use crate::benchmarks::{Benchmark, BenchmarkStatus, Benchmarks};
use crate::blobs::Blobs;
use crate::budget::{Budgets, Layer};
use crate::cache::{Cache, Fetch, Latest, RETRY};
use crate::config::Rating;
use crate::cooldown::Cooldowns;
use crate::cost::{Prices, Pricing, Quote, Tier};
use crate::decisionbench::{DecisionBench, DecisionScore};
use crate::gateway::{Provider, Routed, Serve, Target, advertise, input, retain_serving};
use crate::journal::Store;
use crate::lists::Lists;
use crate::lock;
use crate::prefixes::{Prefixes, Start};
use crate::quota::Quotas;

/// A routing model: a name below `slopfarm/` that picks a provider's model for each
/// request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum RoutingModel {
    /// The best models for the money.
    #[serde(rename = "slopfarm/recommended-option")]
    Recommended,
}

impl RoutingModel {
    pub const ALL: [Self; 1] = [Self::Recommended];

    pub fn name(self) -> &'static str {
        match self {
            Self::Recommended => "slopfarm/recommended-option",
        }
    }
}

/// Why a routing model sent a request to the target that it tried first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// The target had the longest start of the request cached. Where it took that start
    /// only because others refused it: which message of the user from now on ends the
    /// grace, 1 for the next.
    Cache(Option<u32>),
    /// A pick: no target had a start of it cached.
    Pick,
    /// A pick, as the start that a target had cached began prompts more than twice as
    /// long, as before an agent compacted the conversation.
    Compacted,
    /// A pick, as the grace after a refusal is over and no other target has a start.
    GraceOver,
}

impl Route {
    pub fn name(self) -> &'static str {
        match self {
            Self::Cache(_) => "cache",
            Self::Pick => "pick",
            Self::Compacted => "compacted",
            Self::GraceOver => "grace_over",
        }
    }

    /// Which message of the user from now on ends the grace, if a refusal sent the
    /// conversation to the target.
    pub fn grace(self) -> Option<u32> {
        match self {
            Self::Cache(grace) => grace,
            _ => None,
        }
    }

    /// The route of this name, with the grace left.
    pub fn parse(name: &str, grace: Option<u32>) -> Option<Self> {
        [Self::Cache(grace), Self::Pick, Self::Compacted, Self::GraceOver]
            .into_iter()
            .find(|route| route.name() == name)
    }
}

/// The most tokens of input a chat may take; chat models must be known to take at least
/// as many.
const MAX_CHAT_TOKENS: u64 = 350_000;
/// The most tokens of input a decision may take, which goes only to the decision models
/// known to take its tokens.
const MAX_DECISION_TOKENS: u64 = 100_000;
/// What few models give, or what means something else at each model, such as biases of
/// tokens by their IDs: routing models take none of it.
const RARE: [Feature; 6] = [
    Feature::Logprobs,
    Feature::LogitBias,
    Feature::Store,
    Feature::Moderation,
    Feature::WebSearch,
    Feature::AudioOutput,
];
/// The endpoints that routing models serve, each from candidates of their own: chats and
/// decisions. Text completions go to none.
const ENDPOINTS: [Feature; 2] = [Feature::ChatCompletions, Feature::Decisions];
/// How many points below the preferred score a model's chance starts to grow.
const NEAR: f64 = 5.0;
/// How many points of score count as much as twice the cost.
const POINTS: f64 = 5.0;
/// How old the catalog may get before it is built again; while a provider's model list
/// or a benchmark is missing, it is built again after a minute.
const CURRENT: Duration = Duration::from_secs(10 * 60);
/// How long the start waits for the first catalog.
const BUILD: Duration = Duration::from_secs(60);
/// How far back answers count for how long a model's answers are.
const ANSWERS: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How many answers what Artificial Analysis says of a model's answers counts as, next to
/// the model's own: a model with few answers is expected to answer mostly as it says.
const ESTIMATED: f64 = 10.0;
/// How many tokens an answer takes per token of output that a task of Artificial
/// Analysis's index takes the model, before answers say: 0.0009 over the 2,400 answers to
/// chats on slopfarm.de in the week to 2026-12-16.
const PER_TASK_TOKEN: f64 = 0.001;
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

/// A provider's model that a routing model may pick.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub provider: Arc<str>,
    pub model: String,
    /// The endpoint it is a candidate for, one of [`ENDPOINTS`].
    pub endpoint: Feature,
    /// The most tokens of input that it gets: a chat model the 350,000 of every chat model,
    /// so that a conversation can go on with any of them; a decision model as many as it
    /// takes, up to the 100,000 of a decision.
    pub context: u64,
    /// The effort its best setting runs at, or its rating's, sent unless the consumer asks
    /// for one; `None` for the model's default, which sends none.
    pub effort: Option<ReasoningEffort>,
    /// The efforts its provider takes, if it says.
    pub efforts: Option<Vec<ReasoningEffort>>,
    /// How its requests are paid; a chat model's with Artificial Analysis's price as the
    /// guess.
    pub pricing: Pricing,
    /// How many tokens its answers are expected to take: see [`expect_answers`].
    pub answer: f64,
    /// How many of its answers of the last 7 days that rests on.
    pub answers: u64,
    /// How many tokens of output a task of Artificial Analysis's index takes the model: its
    /// cost per task over its price of output there, how much it writes whatever its
    /// price. `None` for a decision model, and where Artificial Analysis states neither.
    pub task_tokens: Option<f64>,
    /// Its score at the benchmark of its endpoint: a chat model's Intelligence Index of
    /// Artificial Analysis, with a rating's points; a decision model's score at
    /// DecisionBench.
    pub score: f64,
    /// The benchmark's name of the model: Artificial Analysis's with its best setting,
    /// such as `Gemini 4 Argon (High)`, and for a rated model with the rating's points,
    /// such as `GLM-5.3 (Max) -2` for one rated like GLM-5.3; DecisionBench's, such as
    /// `Decider V1.3`.
    pub benchmark: String,
    /// The model's name at every provider, spelled like Artificial Analysis's slugs, such
    /// as `kimi-k3-1-pro`.
    pub name: String,
    /// For a free model, the list price that its answers count at against the budgets of
    /// the routing model and of the client: Artificial Analysis's for a chat model, the
    /// least that a provider asks for the same decision model. Other models count what
    /// their answers cost.
    pub price: Option<Price>,
    /// What the model lacks beyond what its provider lacks, and what routing models take
    /// from no model.
    pub lacks: Vec<Feature>,
    /// What it answers that most models refuse.
    pub uncensored: BTreeSet<Uncensored>,
}

impl Candidate {
    pub fn target(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }

    /// Whether a budget that counts what the routing model's answers are charged can count
    /// this one's: a free one's at its list price, another's at what it costs.
    fn countable(&self) -> bool {
        match self.pricing.tier() {
            Tier::Free => self.price.is_some(),
            _ => !self.pricing.costless(),
        }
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
/// the latest list, else those listed before. A version's also count for the model
/// without its date.
fn by_model(benchmarks: &[Benchmark]) -> HashMap<String, Vec<(&Benchmark, Option<ReasoningEffort>)>> {
    let mut models: HashMap<_, Vec<_>> = HashMap::new();
    for b in benchmarks {
        if let Some((key, effort)) = measured(&b.name, &b.slug) {
            if undated(&key) != key {
                models
                    .entry(undated(&key).to_owned())
                    .or_default()
                    .push((b, effort.clone()));
            }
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
/// OpenRouter's `:free`, OpenCode's `-free` and the `-contributor` of variants that train
/// on requests.
pub(crate) fn key(name: &str) -> String {
    let last = name.rsplit('/').next().unwrap_or(name);
    let key = last.to_lowercase().replace(['.', '_', ' '], "-");
    let key = key
        .strip_suffix(":free")
        .or_else(|| key.strip_suffix("-free"))
        .unwrap_or(&key);
    key.strip_suffix("-contributor").unwrap_or(key).to_owned()
}

/// A key without the date that Artificial Analysis gives some versions of a model, such as
/// the `1017` of `deepseek-v4-1-flash-1017`.
fn undated(key: &str) -> &str {
    match key.rsplit_once('-') {
        Some((model, date)) if date.len() == 4 && date.bytes().all(|b| b.is_ascii_digit()) => model,
        _ => key,
    }
}

/// The benchmarks of a model by its key: of its version alone if the key has a date that
/// Artificial Analysis lists, else of every version.
fn measures<'a, V>(scored: &'a HashMap<String, V>, key: &str) -> Option<&'a V> {
    scored.get(key).or_else(|| scored.get(undated(key)))
}

/// A provider's models, with how its requests count against budgets.
#[derive(Debug)]
struct Seller {
    provider: Arc<str>,
    /// Its models, with how their requests are paid.
    offers: Vec<(Offer, Pricing)>,
}

/// The providers' models known to take 350,000 tokens that Artificial Analysis scores
/// at least `floor` at their best setting: of the settings it measured that the provider
/// can run, the one with the highest score, the cheaper of two. A setting runs at the nearest
/// effort that the provider's list names, at any effort if the list names none, and for a
/// model that takes no effort only if it is the model's default. A rated model that
/// Artificial Analysis does not score has the settings of the model it is rated like,
/// with its points added; a rating that names no model adds them to the model's own.
/// The `ratings` of the configuration replace the [`RATINGS`] of the same models.
fn catalog(
    benchmarks: &[Benchmark],
    ratings: &BTreeMap<String, Rating>,
    floor: f64,
    sellers: &[Seller],
) -> Vec<Candidate> {
    let scored = by_model(benchmarks);
    let ratings: HashMap<_, _> = (RATINGS.iter().map(|(model, rating)| (key(model), rating)))
        .chain(ratings.iter().map(|(model, rating)| (key(model), rating)))
        .collect();
    let mut candidates = Vec::new();
    for seller in sellers {
        for (offer, pricing) in &seller.offers {
            let name = key(&offer.model);
            let rating = ratings.get(&name).copied();
            let like = rating.and_then(|r| r.like.as_deref());
            // A model's own scores count before those of one it is rated like, with the
            // points of a rating that names none.
            let Some((measured, rating)) = (match (measures(&scored, &name), like) {
                (Some(own), Some(_)) => Some((own, None)),
                (Some(own), None) => Some((own, rating)),
                (None, like) => like
                    .and_then(|like| measures(&scored, &key(like)))
                    .map(|like| (like, rating)),
            }) else {
                continue;
            };
            // A model whose context neither its list nor the configuration states may take
            // less, and the provider's error would reach the consumer. One that takes no
            // chats is none either.
            if offer.context.is_none_or(|context| context < MAX_CHAT_TOKENS)
                || offer.lacks.contains(&Feature::ChatCompletions)
            {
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
            let over = |score: f64| score + points >= floor;
            if let Some((benchmark, effort)) = best.filter(|(benchmark, _)| benchmark.intelligence.is_some_and(over)) {
                // A rating's effort runs like a measured one.
                let rated = rating
                    .and_then(|r| r.effort.clone())
                    .and_then(|effort| runs(&Some(effort)));
                let effort = rated.unwrap_or(effort);
                candidates.push(seller.priced(offer, *pricing, name, benchmark, effort, rating));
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
        pricing: Pricing,
        name: String,
        benchmark: &Benchmark,
        effort: Option<ReasoningEffort>,
        rating: Option<&Rating>,
    ) -> Candidate {
        let pricing = Pricing {
            guess: benchmark.price,
            ..pricing
        };
        // A model rated like another has no list price of its own at Artificial Analysis.
        let own = rating.is_none_or(|r| r.like.is_none());
        let price = (benchmark.price).filter(|p| pricing.tier() == Tier::Free && own && !p.free());
        let points = rating.map_or(0.0, |r| r.points);
        Candidate {
            provider: self.provider.clone(),
            model: offer.model.clone(),
            endpoint: Feature::ChatCompletions,
            context: MAX_CHAT_TOKENS,
            effort,
            efforts: offer.efforts.clone(),
            pricing,
            answer: 0.0,
            answers: 0,
            task_tokens: (benchmark.cost_per_task.zip(benchmark.price))
                .filter(|(cost, price)| *cost > 0.0 && price.output > 0.0)
                .map(|(cost, price)| cost / price.output * 1e6),
            score: benchmark.intelligence.unwrap_or_default() + points,
            benchmark: match rating {
                Some(_) => format!("{} {points:+}", benchmark.name),
                None => benchmark.name.clone(),
            },
            name,
            price,
            lacks: offer.lacks.iter().copied().chain(RARE).collect(),
            uncensored: offer.uncensored.clone(),
        }
    }
}

/// The providers' decision models, those that take decisions and no chats, that
/// DecisionBench scores at least `floor` and whose context is known: by their name at
/// every provider, as DecisionBench names them by OpenRouter's IDs. A free one counts
/// against budgets at a list price, as other free models do: the least that a provider
/// asks for the same model.
fn deciders(scores: &[DecisionScore], floor: f64, sellers: &[Seller]) -> Vec<Candidate> {
    // Of the scores of one name, the best.
    let mut scored: HashMap<String, &DecisionScore> = HashMap::new();
    for score in scores {
        let best = scored.entry(key(&score.slug)).or_insert(score);
        if score.score > best.score {
            *best = score;
        }
    }
    let decides =
        |offer: &Offer| offer.lacks.contains(&Feature::ChatCompletions) && !offer.lacks.contains(&Feature::Decisions);
    let offers: Vec<_> = (sellers.iter())
        .flat_map(|seller| (seller.offers.iter()).map(move |(offer, pricing)| (&seller.provider, offer, pricing)))
        .filter(|(_, offer, _)| decides(offer))
        .collect();
    let mut listed: HashMap<String, Price> = HashMap::new();
    for (_, offer, pricing) in &offers {
        if let Some(price) = pricing.price.filter(|price| !price.free()) {
            let least = listed.entry(key(&offer.model)).or_insert(price);
            if price.input + price.output < least.input + least.output {
                *least = price;
            }
        }
    }
    let candidate = |(provider, offer, pricing): (&Arc<str>, &Offer, &Pricing)| {
        let name = key(&offer.model);
        let scored = scored.get(&name).filter(|s| s.score >= floor)?;
        Some(Candidate {
            provider: provider.clone(),
            model: offer.model.clone(),
            endpoint: Feature::Decisions,
            context: offer.context?.min(MAX_DECISION_TOKENS),
            effort: None,
            efforts: None,
            pricing: *pricing,
            answer: 0.0,
            answers: 0,
            task_tokens: None,
            score: scored.score,
            benchmark: scored.label.clone(),
            price: listed.get(&name).copied().filter(|_| pricing.tier() == Tier::Free),
            name,
            lacks: offer.lacks.clone(),
            uncensored: offer.uncensored.clone(),
        })
    };
    offers.into_iter().filter_map(candidate).collect()
}

/// Lower costs first; an unknown cost after every known one.
fn by_cost(a: Option<f64>, b: Option<f64>) -> Ordering {
    a.unwrap_or(f64::INFINITY).total_cmp(&b.unwrap_or(f64::INFINITY))
}

/// The path of an endpoint of [`ENDPOINTS`].
fn path(endpoint: Feature) -> &'static str {
    match endpoint {
        Feature::Decisions => DecisionRequest::PATH,
        _ => ChatRequest::PATH,
    }
}

/// How many tokens each candidate's answers are expected to take, from the completion
/// tokens of the routing model's answers, summed by endpoint and the provider's name of
/// the model that answered, with how many there were. A model's are what its answers to
/// the endpoint took at every provider, together with an estimate counted as [`ESTIMATED`]
/// answers: its task tokens times how many tokens an answer takes per task token. That
/// is the geometric mean of what the answers of each of the endpoint's models with task
/// tokens say, each model weighed as its answers count against its estimate, from nothing
/// to 1, and [`PER_TASK_TOKEN`] as one more: so a model used much does not decide it for
/// all. A model without task tokens counts as the endpoint's median one; where none has
/// any, as with decisions, the estimate is the endpoint's average answer.
fn expect_answers(candidates: &mut [Candidate], answers: &[(String, String, u64, u64)]) {
    for endpoint in ENDPOINTS {
        let mut sums: HashMap<String, (u64, u64)> = HashMap::new();
        for (_, model, tokens, count) in answers.iter().filter(|a| a.0 == path(endpoint)) {
            let sum = sums.entry(key(model)).or_default();
            *sum = (sum.0 + tokens, sum.1 + count);
        }
        let (median, per_task_token, average) = {
            let task_tokens: HashMap<&str, f64> = (candidates.iter())
                .filter(|c| c.endpoint == endpoint)
                .filter_map(|c| Some((c.name.as_str(), c.task_tokens?)))
                .collect();
            let mut sorted: Vec<f64> = task_tokens.values().copied().collect();
            sorted.sort_by(f64::total_cmp);
            // What each model's answers say, in logs, weighed as its answers count against
            // its estimate; PER_TASK_TOKEN counts as one model.
            let (logs, weight) = (task_tokens.iter())
                .filter_map(|(name, task)| sums.get(*name).map(|(tokens, count)| (*tokens, *count, task)))
                .fold((PER_TASK_TOKEN.ln(), 1.0), |(logs, weight), (tokens, count, task)| {
                    let (count, per_task_token) = (count as f64, tokens as f64 / count as f64 / task);
                    let counts = count / (count + ESTIMATED);
                    (logs + counts * per_task_token.ln(), weight + counts)
                });
            let (all, answered) = (sums.values()).fold((0, 0), |sum, (tokens, count)| (sum.0 + tokens, sum.1 + count));
            (
                sorted.get(sorted.len() / 2).copied(),
                (logs / weight).exp(),
                all as f64 / answered.max(1) as f64,
            )
        };
        for candidate in candidates.iter_mut().filter(|c| c.endpoint == endpoint) {
            let estimate = (candidate.task_tokens.or(median)).map_or(average, |task| task * per_task_token);
            let (tokens, count) = sums.get(&candidate.name).copied().unwrap_or_default();
            candidate.answers = count;
            candidate.answer = (tokens as f64 + ESTIMATED * estimate) / (count as f64 + ESTIMATED);
        }
    }
}

/// Whether a candidate can answer now, and if not, why and until when.
#[derive(Debug, Clone, PartialEq)]
pub enum Usability {
    Usable,
    Unusable { until: Option<SystemTime>, reason: String },
}

/// A candidate as a request finds it: whether it can answer now, and what the request is
/// expected to cost there.
#[derive(Debug)]
struct Standing<'a> {
    candidate: &'a Candidate,
    usability: Usability,
    quote: Quote,
}

impl Standing<'_> {
    fn usable(&self) -> bool {
        self.usability == Usability::Usable
    }
}

/// Every candidate as a request finds it: those that can answer, the cheapest first at the
/// pace of their plans; then the others, so that the last is the one that can answer again
/// soonest. One that does not say when counts as the latest.
fn order<'a>(
    candidates: impl IntoIterator<Item = &'a Candidate>,
    usability: impl Fn(&Candidate) -> Usability,
    quote: impl Fn(&Candidate) -> Quote,
) -> Vec<Standing<'a>> {
    let better = |a: &Standing, b: &Standing| {
        (by_cost(a.quote.paced(), b.quote.paced()))
            .then(b.candidate.score.total_cmp(&a.candidate.score))
            .then_with(|| a.candidate.target().cmp(&b.candidate.target()))
    };
    let mut ordered: Vec<_> = (candidates.into_iter())
        .map(|candidate| Standing {
            candidate,
            usability: usability(candidate),
            quote: quote(candidate),
        })
        .collect();
    ordered.sort_by(|a, b| match (&a.usability, &b.usability) {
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

/// The chance of each ordered candidate that a pick gives it: of those that can answer, by
/// what the request is expected to cost at the pace of their plans. A model's chance
/// falls with how far it is from the best value, in doublings of cost, where 5 points of
/// score count as twice the cost; and again with how far it is from its provider's
/// frontier of score and cost, since models off it waste the provider's limits: with how
/// many doublings it costs more than the cheapest of its provider's that scores as high,
/// and with how many points it scores less than the best of its provider's that costs no
/// more. It grows towards the `preference`. A model that costs nothing counts at half the
/// cheapest that costs something, rather than infinitely cheap.
fn chances(ordered: &[Standing], preference: Option<f64>) -> Vec<f64> {
    let group: Vec<&Standing> = ordered.iter().filter(|s| s.usable()).collect();
    if group.is_empty() {
        return vec![0.0; ordered.len()];
    }
    let least = (group.iter())
        .filter_map(|s| s.quote.paced())
        .filter(|cost| *cost > 0.0)
        .reduce(f64::min);
    let cost = |s: &Standing| {
        let cost = s.quote.paced()?;
        Some(least.filter(|_| cost == 0.0).map_or(cost, |least| least / 2.0))
    };
    // Doublings of cost; costs are all 0 or none is.
    let log = |cost: f64| if cost > 0.0 { cost.log2() } else { 0.0 };
    let value = |c: &Candidate, cost: f64| log(cost) - c.score / POINTS;
    let best = (group.iter())
        .filter_map(|s| Some(value(s.candidate, cost(s)?)))
        .reduce(f64::min);
    let weight = |s: &Standing| {
        let c = s.candidate;
        let (Some(own), Some(best)) = (cost(s), best) else {
            // Without a price, it has a chance only if no model has one.
            return if best.is_none() {
                preferred(c.score, preference)
            } else {
                0.0
            };
        };
        let peers = || {
            (group.iter())
                .filter(|o| o.candidate.provider == c.provider)
                .filter_map(|o| Some((o.candidate.score, cost(o)?)))
        };
        let frontier_cost = (peers().filter(|(score, _)| *score >= c.score)).fold(own, |low, (_, cost)| low.min(cost));
        let frontier_score =
            (peers().filter(|(_, cost)| *cost <= own)).fold(c.score, |high, (score, _)| high.max(score));
        falloff(value(c, own) - best)
            * falloff(log(own) - log(frontier_cost))
            * falloff((frontier_score - c.score) / POINTS)
            * preferred(c.score, preference)
    };
    let weights: Vec<f64> = (ordered.iter())
        .map(|s| if s.usable() { weight(s) } else { 0.0 })
        .collect();
    let total: f64 = weights.iter().sum();
    weights.into_iter().map(|w| w / total).collect()
}

/// The candidates to try in order for a request, and why the first: of those that can
/// answer, one at random by [`chances`] of those that have the most of it cached, as
/// `cached` tells with the route that this makes, or of all if none has any of it; then
/// the others as [`order`] has them.
fn rank<'a>(
    candidates: impl IntoIterator<Item = &'a Candidate>,
    usability: impl Fn(&Candidate) -> Usability,
    quote: impl Fn(&Candidate) -> Quote,
    cached: impl Fn(&Candidate) -> (u64, Route),
    preference: Option<f64>,
    random: u64,
) -> (Vec<&'a Candidate>, Route) {
    let ordered = order(candidates, usability, quote);
    let (warmth, routes): (Vec<u64>, Vec<Route>) = (ordered.iter())
        .map(|s| {
            if s.usable() {
                cached(s.candidate)
            } else {
                (0, Route::Pick)
            }
        })
        .unzip();
    let warmest = warmth.iter().copied().max().unwrap_or_default();
    let chances: Vec<f64> = (chances(&ordered, preference).into_iter().zip(&warmth))
        .map(|(chance, warmth)| if *warmth == warmest { chance } else { 0.0 })
        .collect();
    let mut left = random as f64 / u64::MAX as f64 * chances.iter().sum::<f64>();
    let picked = chances.iter().position(|chance| {
        left -= chance;
        left < 0.0
    });
    // Of the warmest, one without a chance, such as one without a price, if only such.
    let warm = warmth.iter().position(|warmth| warmest > 0 && *warmth == warmest);
    // A pick, where a target had a start that no longer decides, says why.
    let mut route = (routes.iter().copied())
        .find(|route| *route != Route::Pick)
        .unwrap_or(Route::Pick);
    let mut ranked: Vec<&Candidate> = ordered.iter().map(|s| s.candidate).collect();
    if let Some(at) = picked.or(warm) {
        let chosen = ranked.remove(at);
        ranked.insert(0, chosen);
        if warmth[at] > 0 {
            route = routes[at];
        }
    }
    (ranked, route)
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
    /// How the routing models weigh Artificial Analysis's scores of chat models.
    pub(crate) chats: Scoring,
    /// DecisionBench's scores of decision models, if it is configured, with how the
    /// routing models weigh them.
    pub(crate) decisions: Option<(DecisionBench, Scoring)>,
    pub(crate) quotas: Arc<Quotas>,
    /// The model list of each provider.
    pub(crate) models: Arc<Lists<Vec<Model>>>,
    pub(crate) budgets: Arc<Budgets>,
    pub(crate) cooldowns: Arc<Cooldowns>,
    /// What the providers likely have in their prompt caches.
    pub(crate) prefixes: Arc<Prefixes>,
    /// The blobs of encrypted reasoning that slopfarm delivered.
    pub(crate) blobs: Arc<Blobs>,
    /// The journal, for how long answers are.
    pub(crate) store: Store,
}

#[derive(Debug)]
struct Inner {
    model: RoutingModel,
    /// The providers that name it.
    providers: Vec<Arc<Provider>>,
    shared: Shared,
    catalog: Arc<Cache<Arc<Catalog>>>,
    /// The input tokens of the latest request to each endpoint, for the dashboard; until
    /// the first since the start, those of the latest in the journal, as its provider
    /// counted them.
    latest: Mutex<BTreeMap<Feature, u64>>,
}

#[derive(Debug, Default)]
struct Catalog {
    candidates: Vec<Candidate>,
    /// Why the benchmarks, DecisionBench's scores or how long answers are could not be
    /// read, and the ratings that name no benchmark.
    errors: Vec<String>,
}

impl Catalog {
    /// The candidates of a client: with a budget, those whose cost the budget can count.
    fn candidates(&self, budgeted: bool) -> impl Iterator<Item = &Candidate> {
        (self.candidates.iter()).filter(move |c| !budgeted || c.countable())
    }
}

/// A routing model as it stands.
#[derive(Debug, Clone)]
pub struct RecommendedStatus {
    /// When the candidates were worked out.
    pub built: Option<SystemTime>,
    /// Why the benchmarks, DecisionBench's scores, how long answers are or providers'
    /// lists could not be read, and the ratings that name no benchmark.
    pub errors: Vec<String>,
    /// The candidates of each endpoint that it serves, in the order of [`ENDPOINTS`].
    pub pools: Vec<Pool>,
}

/// How a routing model weighs the scores of an endpoint's benchmark.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Scoring {
    /// The score that its candidates have at least.
    pub floor: f64,
    /// A score that the pick prefers, if set.
    pub preference: Option<f64>,
}

/// The candidates of an endpoint.
#[derive(Debug, Clone)]
pub struct Pool {
    pub endpoint: Feature,
    pub scoring: Scoring,
    /// The most tokens of input that a request to it may take.
    pub most: u64,
    /// The input tokens of the latest request to it, which the order is for.
    pub tokens: u64,
    /// Every candidate in the order that a request with that input tries them after the
    /// pick.
    pub candidates: Vec<CandidateStatus>,
}

#[derive(Debug, Clone)]
pub struct CandidateStatus {
    pub candidate: Candidate,
    /// The input it takes, as model lists name it: text, and media such as `image`.
    pub input: Vec<&'static str>,
    pub usability: Usability,
    /// What a request with that input is expected to cost.
    pub quote: Quote,
    /// The chance that a pick gets it.
    pub chance: f64,
    /// How many prompts it likely has cached now that no later one went on from.
    pub prompts: usize,
    /// How long its prompt cache likely keeps a prompt after the last one that had it.
    pub cache: Duration,
    /// How many blobs of encrypted reasoning that slopfarm knows it wrote, which it alone
    /// gets back.
    pub blobs: usize,
}

impl Recommender {
    /// The routing model `model` over the providers that name it.
    pub(crate) fn new(model: RoutingModel, providers: Vec<Arc<Provider>>, shared: Shared) -> Self {
        Self(Arc::new(Inner {
            model,
            providers,
            shared,
            catalog: Cache::new(None, UNIX_EPOCH),
            latest: Mutex::default(),
        }))
    }

    pub fn model(&self) -> RoutingModel {
        self.0.model
    }

    /// Whether it routes to the models of the provider.
    pub fn routes_to(&self, provider: &str) -> bool {
        self.0.providers.iter().any(|p| *p.name == *provider)
    }

    /// How it weighs the scores of an endpoint's candidates; `None` for an endpoint that
    /// it does not serve, such as decisions without DecisionBench.
    fn scoring(&self, endpoint: Feature) -> Option<Scoring> {
        match endpoint {
            Feature::ChatCompletions => Some(self.0.shared.chats),
            Feature::Decisions => self.0.shared.decisions.as_ref().map(|(_, scoring)| *scoring),
            _ => None,
        }
    }

    /// Its entry in the model list of a client with a budget or without, with what a chat
    /// takes: the tokens, and the media that some of the client's chat candidates take; the
    /// most tokens that its decision models take, in a field of slopfarm's own; and what it
    /// answers, as OpenRouter's list names it: `text` for chats, `decisions`.
    pub(crate) fn listed(&self, budgeted: bool) -> Model {
        let mut model = Model::new(self.0.model.name(), "slopfarm");
        model.extra.insert("context_length".into(), MAX_CHAT_TOKENS.into());
        let (_, catalog) = self.catalog();
        let candidates: Vec<_> = catalog.candidates(budgeted).collect();
        let decisions = candidates.iter().filter(|c| c.endpoint == Feature::Decisions);
        if let Some(most) = decisions.map(|c| c.context).max() {
            model.extra.insert("decision_context_length".into(), most.into());
        }
        let chats = candidates.iter().filter(|c| c.endpoint == Feature::ChatCompletions);
        advertise(&mut model, &chats.map(|c| self.capabilities(c)).collect::<Vec<_>>());
        let answers = (ENDPOINTS.into_iter())
            .filter(|endpoint| candidates.iter().any(|c| c.endpoint == *endpoint))
            .map(|endpoint| {
                if endpoint == Feature::Decisions {
                    "decisions"
                } else {
                    "text"
                }
            });
        model.extra["architecture"]["output_modalities"] = answers.collect::<Vec<_>>().into();
        model
    }

    /// The targets to try for a request of about `tokens` of input with these starts that
    /// asks for an effort, or for none, in order, and why the first; and the abliterated
    /// ones by name, in the order of a pick among them alone, to try first once a target
    /// refused the request.
    pub(crate) fn route<E: Serve>(
        &self,
        request: &E,
        stream: bool,
        tokens: u64,
        starts: &[Start],
        asked: Option<ReasoningEffort>,
        budgeted: bool,
    ) -> Result<(Vec<Target>, Route, Vec<String>), Error> {
        let name = self.0.model.name();
        let unsupported =
            |feature: Feature| Error::unsupported(feature, format!("no model for {name} takes {feature}"));
        let Some(scoring) = self.scoring(E::ENDPOINT) else {
            return Err(unsupported(E::ENDPOINT));
        };
        let floor = scoring.floor;
        let (_, catalog) = self.catalog();
        let mut candidates: Vec<_> = (catalog.candidates(budgeted))
            .filter(|c| c.endpoint == E::ENDPOINT)
            .collect();
        if candidates.is_empty() {
            let errors = self.errors(&catalog).join("; ");
            let left_out = match budgeted {
                true => " Models whose cost the client's budget cannot count are left out.",
                false => "",
            };
            let which = match E::ENDPOINT {
                Feature::Decisions => {
                    format!("takes decisions, scores at least {floor} at DecisionBench and states its context")
                }
                _ => format!("has a score of at least {floor} and takes {MAX_CHAT_TOKENS} tokens"),
            };
            let message = format!("no model for {name} {which}.{left_out} {errors}");
            return Err(Error::unavailable(message).with_code("no_model_available"));
        }
        // A request goes only to the models that can serve it, such as one with images to
        // those that take images, even where another has its start cached, and that take
        // its input.
        retain_serving(&mut candidates, |c| self.capabilities(c), request, stream).map_err(unsupported)?;
        let most = (candidates.iter()).map(|c| c.context).max().unwrap_or_default();
        if tokens > most {
            let field = if E::ENDPOINT == Feature::Decisions {
                "state"
            } else {
                "messages"
            };
            let message = format!("the input takes about {tokens} tokens; {name} takes at most {most}");
            return Err(Error::bad_request(message)
                .with_code("context_length_exceeded")
                .with_param(field));
        }
        candidates.retain(|c| c.context >= tokens);
        lock(&self.0.latest).insert(E::ENDPOINT, tokens);
        let now = SystemTime::now();
        let pick = |candidates| {
            rank(
                candidates,
                |c| self.usability(c, now),
                |c| self.quote(c, tokens, now),
                |c| self.0.shared.prefixes.cached(&c.target(), starts, now),
                scoring.preference,
                getrandom::u64().unwrap_or_default(),
            )
        };
        let abliterated: Vec<_> = (candidates.iter().copied())
            .filter(|c| c.uncensored.contains(&Uncensored::Abliterated))
            .collect();
        let uncensored = pick(abliterated).0.iter().map(|c| c.target()).collect();
        let (ranked, route) = pick(candidates);
        let targets = (ranked.into_iter())
            .map(|c| Target {
                provider: self.provider(&c.provider).clone(),
                model: c.model.clone(),
                lacks: c.lacks.clone(),
                routed: Some(Routed {
                    // An effort that slopfarm does not know counts as none asked for.
                    effort: (asked.as_ref().and_then(|asked| nearest(c.efforts.as_deref(), asked)))
                        .or_else(|| c.effort.clone()),
                    name: c.name.clone(),
                    price: c.price,
                    tokens,
                }),
            })
            .collect();
        Ok((targets, route, uncensored))
    }

    /// The routing model as it stands, for the dashboard.
    pub fn status(&self) -> RecommendedStatus {
        let (built, catalog) = self.catalog();
        let now = SystemTime::now();
        let latest = lock(&self.0.latest).clone();
        let (prompts, written) = (self.0.shared.prefixes.prompts(now), self.0.shared.blobs.written());
        let pool = |endpoint, scoring: Scoring| {
            let tokens = latest.get(&endpoint).copied().unwrap_or_default();
            let ordered = order(
                catalog.candidates.iter().filter(|c| c.endpoint == endpoint),
                |c| self.usability(c, now),
                |c| self.quote(c, tokens, now),
            );
            let chances = chances(&ordered, scoring.preference);
            let candidates = (ordered.into_iter().zip(chances)).map(
                |(
                    Standing {
                        candidate: c,
                        usability,
                        quote,
                    },
                    chance,
                )| CandidateStatus {
                    input: input(&[self.capabilities(c)]),
                    usability,
                    quote,
                    chance,
                    prompts: prompts.get(&c.target()).copied().unwrap_or_default(),
                    cache: self.0.shared.prefixes.life(&c.target()),
                    blobs: written.get(&c.target()).copied().unwrap_or_default(),
                    candidate: c.clone(),
                },
            );
            Pool {
                endpoint,
                scoring,
                most: match endpoint {
                    Feature::Decisions => MAX_DECISION_TOKENS,
                    _ => MAX_CHAT_TOKENS,
                },
                tokens,
                candidates: candidates.collect(),
            }
        };
        RecommendedStatus {
            built,
            errors: self.errors(&catalog),
            pools: (ENDPOINTS.into_iter())
                .filter_map(|endpoint| Some(pool(endpoint, self.scoring(endpoint)?)))
                .collect(),
        }
    }

    /// The provider of a candidate: one of those that name the routing model, as every
    /// candidate comes from their model lists.
    fn provider(&self, name: &str) -> &Arc<Provider> {
        (self.0.providers.iter())
            .find(|p| &*p.name == name)
            .expect("candidates come from the routing model's providers")
    }

    /// What a candidate supports.
    fn capabilities(&self, candidate: &Candidate) -> Capabilities {
        self.provider(&candidate.provider).capabilities(&candidate.lacks)
    }

    /// Whether a candidate can answer now: not past a limit its provider reports, nor
    /// past an upstream budget, nor cooling down.
    fn usability(&self, candidate: &Candidate, now: SystemTime) -> Usability {
        let target = candidate.target();
        if let Some(window) = (self.0.shared.quotas).used_up(self.provider(&candidate.provider), &candidate.model) {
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

    /// What a request with `tokens` of input is expected to cost on a candidate, with the
    /// limits of its provider as they stand `now`.
    fn quote(&self, candidate: &Candidate, tokens: u64, now: SystemTime) -> Quote {
        let provider = self.provider(&candidate.provider);
        let windows = self.0.shared.quotas.windows(provider, &candidate.model);
        (candidate.pricing).quote(tokens, candidate.answer, &windows, now)
    }

    /// The catalog, and when it was built: again in the background once it is 10 minutes
    /// old, or a minute while a provider's model list or a benchmark is missing.
    fn catalog(&self) -> (Option<SystemTime>, Arc<Catalog>) {
        let latest = self.0.catalog.get(|| self.clone().build());
        let unbuilt = || Catalog {
            errors: vec!["the candidates are not worked out yet".into()],
            ..Catalog::default()
        };
        (latest.value).map_or_else(|| (None, Arc::new(unbuilt())), |(at, catalog)| (Some(at), catalog))
    }

    /// Waits up to a minute for the first catalog, as at start.
    pub(crate) async fn ready(&self) {
        self.0.catalog.wait(|| self.clone().build(), BUILD).await;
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
            decisions,
            ..
        } = &self.0.shared;
        let lists = join_all(self.0.providers.iter().map(|p| async move {
            let ((), models) = tokio::join!(prices.fetched().ready(p), models.wait(p));
            models.value.map(|(_, list)| list)
        }));
        let decisions = OptionFuture::from(decisions.as_ref().map(|(bench, _)| bench.scores()));
        let (lists, benchmarks, decisions) = tokio::join!(lists, benchmarks.status(), decisions);
        let scored = benchmarks.fetched.is_some() && decisions.as_ref().is_none_or(|d| d.value.is_some());
        let next = match lists.iter().all(Option::is_some) && scored {
            true => CURRENT,
            false => RETRY,
        };
        let lists = lists.into_iter().map(Option::unwrap_or_default).collect();
        Fetch {
            value: Ok(Arc::new(self.assemble(lists, benchmarks, decisions).await)),
            next,
        }
    }

    /// Works out the candidates from the benchmarks, with DecisionBench's scores if it is
    /// configured, and each provider's model list, in the order of the providers.
    async fn assemble(
        &self,
        models: Vec<Arc<Vec<Model>>>,
        benchmarks: BenchmarkStatus,
        decisions: Option<Latest<Vec<DecisionScore>>>,
    ) -> Catalog {
        let Shared {
            prices,
            ratings,
            chats,
            decisions: bench,
            budgets,
            store,
            ..
        } = &self.0.shared;
        let budgeted = budgets.limit(Layer::Downstream, self.0.model.name());
        let sellers: Vec<Seller> = (self.0.providers.iter().zip(models))
            .map(|(provider, models)| {
                let offers = models.iter().filter_map(|model| {
                    let mut offer = provider.offer(model);
                    let capabilities = provider.capabilities(&offer.lacks);
                    // A model that takes no effort runs at its default.
                    if !capabilities.supports(Feature::ReasoningEffort) {
                        offer.efforts = Some(Vec::new());
                    }
                    // A model lacks the endpoints its provider lacks, such as chats at a
                    // provider of decision models alone.
                    let lacked = ENDPOINTS
                        .into_iter()
                        .filter(|e| !capabilities.supports(*e) && !offer.lacks.contains(e));
                    offer.lacks.extend(lacked.collect::<Vec<_>>());
                    let pricing = prices.pricing(provider, &offer);
                    // The gateway refuses a request when an upstream budget counts a target
                    // whose cost it cannot tell, so such a model is no candidate.
                    let target = format!("{}/{}", provider.name, offer.model);
                    (!budgets.limit(Layer::Upstream, &target) || !pricing.costless()).then_some((offer, pricing))
                });
                Seller {
                    provider: provider.name.clone(),
                    offers: offers.collect(),
                }
            })
            .collect();
        let mut candidates = catalog(&benchmarks.models, ratings, chats.floor, &sellers);
        if let (
            Some((_, scoring)),
            Some(Latest {
                value: Some((_, scores)),
                ..
            }),
        ) = (bench, &decisions)
        {
            candidates.extend(deciders(scores, scoring.floor, &sellers));
        }
        // Nor is one whose cost the routing model's budget cannot count; a client's budget
        // counts the same, so routing leaves those out for a client with one.
        candidates.retain(|c| !budgeted || c.countable());
        let mut errors = Vec::new();
        let answers = (store.answers(self.0.model.name(), SystemTime::now() - ANSWERS).await)
            .inspect_err(|e| errors.push(format!("cannot read how long answers are: {e}")))
            .unwrap_or_default();
        expect_answers(&mut candidates, &answers);
        // Before the first request since the start, the dashboard shows the order for the
        // latest one in the journal.
        for endpoint in ENDPOINTS {
            if let Ok(Some(tokens)) = store.latest_prompt(self.0.model.name(), path(endpoint)).await {
                lock(&self.0.latest).entry(endpoint).or_insert(tokens);
            }
        }
        let scored = by_model(&benchmarks.models);
        let unrated = (ratings.iter())
            .filter(|(model, rating)| {
                !scored.is_empty() && measures(&scored, &key(rating.like.as_deref().unwrap_or(model))).is_none()
            })
            .map(|(model, rating)| match &rating.like {
                Some(like) => format!("{model} is rated like {like}, which Artificial Analysis does not list"),
                None => format!("{model} is rated, but Artificial Analysis does not list it"),
            });
        Catalog {
            candidates,
            errors: (benchmarks.error.iter().map(|e| format!("benchmarks: {e}")))
                .chain((decisions.and_then(|scores| scores.error)).map(|e| format!("DecisionBench: {e}")))
                .chain(unrated)
                .chain(errors)
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CostMultiplier;

    fn price((input, output): (f64, f64)) -> Price {
        Price {
            input,
            output,
            cached_input: None,
        }
    }

    fn benchmark(name: &str, slug: &str, intelligence: f64, cost: f64, (input, output): (f64, f64)) -> Benchmark {
        Benchmark {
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

    /// A provider's models, on a plan or not, whose costs count `multiplier` times.
    fn seller(provider: &str, plan: bool, multiplier: f64, offers: Vec<Offer>) -> Seller {
        let multiplier = CostMultiplier {
            estimated: multiplier,
            reported: multiplier,
        };
        let priced = |offer: Offer| {
            let pricing = Pricing {
                price: offer.price,
                share: offer.plan_share,
                plan,
                multiplier,
                ..Pricing::default()
            };
            (offer, pricing)
        };
        Seller {
            provider: provider.into(),
            offers: offers.into_iter().map(priced).collect(),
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
            uncensored: BTreeSet::new(),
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
                "deepseek-v4-1-flash-1017",
                Some(Some(High)),
            ),
            (
                "DeepSeek V4.1 Flash 1017 (Max)",
                "deepseek-v4-1-flash-1017",
                "deepseek-v4-1-flash-1017",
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
        assert_eq!(key("deepseek-ai/DeepSeek-V4.1-Flash-1017"), "deepseek-v4-1-flash-1017");
        assert_eq!(undated("deepseek-v4-1-flash-1017"), "deepseek-v4-1-flash");
        assert_eq!(undated("deepseek-v4-1-flash"), "deepseek-v4-1-flash");
        assert_eq!(
            undated("gpt-4-1-mini-2025-04-14"),
            "gpt-4-1-mini-2025-04-14",
            "not a version's date"
        );
    }

    /// Artificial Analysis's versions of DeepSeek V4.1 Flash as listed on 2026-12-15: the
    /// newest has the slug without a date, and the first, which it does not score, a date
    /// in its slug alone.
    #[test]
    fn a_name_with_a_date_takes_the_scores_of_its_version() {
        let unscored = Benchmark {
            intelligence: None,
            ..benchmark(
                "DeepSeek V4.1 Flash (Max)",
                "deepseek-v4-1-flash-0910",
                0.0,
                1.0,
                (0.2, 0.6),
            )
        };
        let versions = [
            benchmark(
                "DeepSeek V4.1 Flash 1017 (Max)",
                "deepseek-v4-1-flash-1017",
                32.0,
                1.0,
                (0.2, 0.6),
            ),
            benchmark(
                "DeepSeek V4.1 Flash 1017 (High)",
                "deepseek-v4-1-flash-1017-high",
                29.0,
                0.5,
                (0.2, 0.6),
            ),
            unscored,
        ];
        let newest = benchmark(
            "DeepSeek V4.1 Flash 1214 (Max)",
            "deepseek-v4-1-flash",
            41.0,
            1.0,
            (0.2, 0.6),
        );
        let ratings = BTreeMap::from([(
            "DeepSeek-V4.1-Flash-1017-Uncensored".to_owned(),
            Rating {
                like: Some("deepseek-v4.1-flash-1017".into()),
                points: -2.0,
                effort: None,
            },
        )]);
        let seller = seller(
            "p",
            false,
            1.0,
            [
                "deepseek-v4.1-flash",
                "deepseek/deepseek-v4.1-flash-1017",
                "deepseek-v4.1-flash-1214",
                "deepseek-v4.1-flash-0910",
                "DeepSeek-V4.1-Flash-1017-Uncensored",
            ]
            .map(|model| offer(model, Some((0.2, 0.6)), None, None))
            .into(),
        );
        let scores = |benchmarks: &[Benchmark]| {
            (catalog(benchmarks, &ratings, 0.0, std::slice::from_ref(&seller)).into_iter())
                .map(|c| (c.model, c.score))
                .collect::<Vec<_>>()
        };
        let score = |model: &str, score: f64| (model.to_owned(), score);
        let mut listed = versions.to_vec();
        listed.push(newest);
        assert_eq!(
            scores(&listed),
            [
                // Without a date, a model takes the best of every version.
                score("deepseek-v4.1-flash", 41.0),
                score("deepseek/deepseek-v4.1-flash-1017", 32.0),
                // A version that no slug names takes them too.
                score("deepseek-v4.1-flash-1214", 41.0),
                // The unscored version has no score of another.
                score("DeepSeek-V4.1-Flash-1017-Uncensored", 30.0),
            ]
        );
        assert_eq!(
            scores(&versions)[0],
            score("deepseek-v4.1-flash", 32.0),
            "before the newest version, as on 2026-12-08"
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
        let go = seller(
            "go",
            false,
            1.0,
            vec![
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
        );
        let minimax = seller(
            "minimax",
            true,
            0.2,
            vec![offer("MiniMax-M4", Some((0.8, 3.1)), None, None)],
        );
        let router = seller(
            "router",
            false,
            1.0,
            vec![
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
        );
        let mut candidates = catalog(&benchmarks, &BTreeMap::new(), 40.0, &[go, minimax, router]);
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
                    c.pricing.tier(),
                    c.effort.clone(),
                    c.pricing.rates().map(|r| (r.output * 100.0).round() / 100.0),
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
        let cached = today[1].pricing.rates().and_then(|r| r.cached_input).unwrap();
        assert!((cached - 0.2 / 6.0).abs() < 1e-12, "{cached}");
        let free = &today[5];
        assert_eq!(
            (free.name.as_str(), free.price),
            ("free-one", Some(price((1.0, 1.0)))),
            "the list price"
        );

        // A model that takes too little input is no candidate, nor one whose context
        // nobody states.
        let benchmarks = [benchmark(
            "Gemini 4 Argon (High)",
            "gemini-4-argon",
            51.0,
            7.06,
            (4.0, 20.0),
        )];
        for context in [Some(200_000), None] {
            let go = seller(
                "go",
                false,
                1.0,
                vec![Offer {
                    context,
                    ..offer("gemini-4-argon", None, Some(&["high"]), None)
                }],
            );
            let candidates = catalog(&benchmarks, &BTreeMap::new(), 0.0, &[go]);
            assert!(candidates.is_empty(), "{context:?}");
        }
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
                current: false,
                ..benchmark("Kimi K3.1 Pro (Max)", "kimi-k3-1-pro", 48.0, 3.0, (2.0, 10.0))
            },
        ];
        let sellers = [
            seller(
                "p",
                false,
                1.0,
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
                false,
                1.0,
                vec![
                    offer("gemini-4-argon", Some((4.0, 20.0)), Some(&[]), None),
                    offer("kimi-k3.1-pro", Some((2.0, 10.0)), Some(&[]), None),
                ],
            ),
        ];
        let best: Vec<_> = (catalog(&benchmarks, &BTreeMap::new(), 40.0, &sellers).into_iter())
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
        let seller = seller(
            "p",
            true,
            1.0,
            vec![
                offer("glm-5.3", Some((1.4, 4.4)), None, None),
                offer("unscored", Some((1.0, 1.0)), None, None),
            ],
        );
        let targets = |floor| {
            let candidates = catalog(&benchmarks, &BTreeMap::new(), floor, std::slice::from_ref(&seller));
            candidates.iter().map(Candidate::target).collect::<Vec<_>>()
        };
        assert!(targets(40.0).is_empty(), "32 is under 40");
        assert_eq!(targets(32.0), ["p/glm-5.3"], "the floor itself counts");
        assert_eq!(targets(0.0), ["p/glm-5.3"], "not without a score");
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
        let seller = seller(
            "ablitron",
            true,
            1.0,
            vec![
                offer("ablitron-pro", Some((3.9, 6.5)), None, None),
                offer("ablitron-core", Some((1.3, 3.9)), None, None),
                offer("kimi-k3.1-pro", Some((2.0, 10.0)), None, None),
                offer("other", Some((1.0, 1.0)), None, None),
            ],
        );
        let sellers = std::slice::from_ref(&seller);
        let candidates = catalog(&benchmarks, &ratings(-2.0), 0.0, sellers);
        let [pro, kimi] = candidates.as_slice() else {
            panic!("only models scored themselves or through a rating: {candidates:?}")
        };
        assert_eq!(
            (pro.benchmark.as_str(), pro.score, &pro.effort, pro.name.as_str()),
            ("GLM-5.3 (Max) -2", 30.0, &Some(ReasoningEffort::Max), "ablitron-pro")
        );
        assert_eq!(
            pro.pricing.rates(),
            Some(price((3.9, 6.5))),
            "Ablitron's price, not GLM-5.3's"
        );
        assert_eq!(pro.price, None, "its answers count what they cost");
        let mut high = ratings(-2.0);
        high.get_mut("ablitron-pro").unwrap().effort = Some(ReasoningEffort::High);
        assert_eq!(
            (catalog(&benchmarks, &high, 0.0, sellers).into_iter())
                .map(|c| (c.effort, c.score))
                .next(),
            Some((Some(ReasoningEffort::High), 30.0)),
            "a rating's effort runs at the score of the best setting"
        );
        assert_eq!(
            (kimi.benchmark.as_str(), kimi.score),
            ("Kimi K3.1 Pro", 47.0),
            "a model's own scores count before a rating"
        );

        // The points count against the floor: 32 + 9 is over 40.
        let targets = |points| {
            let candidates = catalog(&benchmarks, &ratings(points), 40.0, sellers);
            candidates.iter().map(Candidate::target).collect::<Vec<_>>()
        };
        assert_eq!(targets(-2.0), ["ablitron/kimi-k3.1-pro"]);
        assert_eq!(targets(9.0), ["ablitron/ablitron-pro", "ablitron/kimi-k3.1-pro"]);

        let mut seller = seller;
        seller.offers[0].0.efforts = Some(vec![ReasoningEffort::Low, ReasoningEffort::Medium]);
        assert_eq!(
            catalog(&benchmarks, &high, 0.0, std::slice::from_ref(&seller))[0].effort,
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
        let seller = seller(
            "go",
            false,
            1.0,
            vec![
                offer(
                    "muse-spark-1.3-contributor",
                    Some((0.1, 0.2)),
                    Some(&["minimal", "low", "medium", "high", "xhigh"]),
                    Some(10.0 / 60.0),
                ),
                offer("muse-spark-1.3-free", Some((0.0, 0.0)), None, None),
            ],
        );
        let rated = |ratings: &BTreeMap<String, Rating>, floor| {
            (catalog(&benchmarks, ratings, floor, std::slice::from_ref(&seller)).into_iter())
                .map(|c| (c.target(), c.benchmark, c.score, c.effort, c.price))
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
            rated(&ratings, 30.0),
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
        assert!(rated(&ratings, 35.0).is_empty(), "32 is not over 35");

        // Without a rating in the configuration, the built-in one counts.
        let builtin = rated(&BTreeMap::new(), 30.0);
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
    fn models_are_picked_by_cost_and_score() {
        let candidates = today();
        let randoms = [0, u64::MAX / 2, u64::MAX / 10 * 8, u64::MAX - 1_000_000];
        let all_usable = |_: &Candidate| Usability::Usable;
        // What a request with `tokens` of input costs, on plans without reported limits.
        let quote = |tokens| move |c: &Candidate| c.pricing.quote(tokens, c.answer, &[], SystemTime::UNIX_EPOCH);
        let targets = |(ranked, _): (Vec<&Candidate>, Route)| ranked.iter().map(|c| c.target()).collect::<Vec<_>>();
        // What a target's provider has cached of the request, in tokens, and the route
        // that this makes.
        let warm = |tokens| (tokens, if tokens > 0 { Route::Cache(None) } else { Route::Pick });
        let cold = |_: &Candidate| warm(0);
        let cached =
            |target: &'static str, tokens| move |c: &Candidate| warm(if c.target() == target { tokens } else { 0 });
        // Those that can answer, the cheapest first, however they are paid: OpenRouter's
        // Kimi, paid by use, before Go's Gemini 4 Argon, which costs more.
        assert_eq!(
            targets(rank(&candidates, all_usable, quote(0), cold, None, 0)),
            [
                "router/lab/free-two:free",
                "router/lab/free-one:free",
                "minimax/MiniMax-M4",
                "go/kimi-k3.1-pro",
                "go/minimax-m4",
                "router/moonshotai/kimi-k3.1-pro",
                "go/gemini-4-argon",
            ]
        );

        let chances_for = |candidates: &[Candidate],
                           usability: &dyn Fn(&Candidate) -> Usability,
                           quote: &dyn Fn(&Candidate) -> Quote,
                           preference| {
            let ordered = order(candidates, usability, quote);
            let chances = chances(&ordered, preference);
            assert!((chances.iter().sum::<f64>() - 1.0).abs() < 1e-12);
            (ordered.iter().zip(chances))
                .filter(|(_, chance)| *chance > 0.0)
                .map(|(s, chance)| (s.candidate.target(), (chance * 1000.0).round() / 1000.0))
                .collect::<Vec<_>>()
        };
        let chance = |target: &str, chance: f64| (target.to_owned(), chance);

        // The free ones count at half the cheapest that costs something, MiniMax's 0.00062
        // USD. Free Two, at 50, is the best value; MiniMax, at 47, is one doubling of cost
        // and 3 points from it, 1.6 doublings, for a weight of 0.28. Free One costs as much
        // as Free Two and scores 5 less: one doubling from the best value, and one from its
        // provider's frontier. OpenRouter's Kimi costs 13 times MiniMax at the same score,
        // and its provider has Free Two for less.
        assert_eq!(
            chances_for(&candidates, &all_usable, &quote(0), None),
            [
                chance("router/lab/free-two:free", 0.574),
                chance("router/lab/free-one:free", 0.144),
                chance("minimax/MiniMax-M4", 0.161),
                chance("go/kimi-k3.1-pro", 0.057),
                chance("go/minimax-m4", 0.043),
                chance("router/moonshotai/kimi-k3.1-pro", 0.001),
                chance("go/gemini-4-argon", 0.02),
            ]
        );

        // A plan used too fast costs more: at a pace of 4, MiniMax-M4 costs 0.00248 USD,
        // more than Go's Kimi and MiniMax-M4, and the free models count at half Go's Kimi.
        let fast = |c: &Candidate| {
            let quote = quote(0)(c);
            let pace = quote.pace.map(|_| if &*c.provider == "minimax" { 4.0 } else { 1.0 });
            Quote { pace, ..quote }
        };
        assert_eq!(
            chances_for(&candidates, &all_usable, &fast, None),
            [
                chance("router/lab/free-two:free", 0.507),
                chance("router/lab/free-one:free", 0.127),
                chance("go/kimi-k3.1-pro", 0.143),
                chance("go/minimax-m4", 0.1),
                chance("minimax/MiniMax-M4", 0.089),
                chance("router/moonshotai/kimi-k3.1-pro", 0.002),
                chance("go/gemini-4-argon", 0.033),
            ]
        );

        let ranked = targets(rank(
            &candidates,
            all_usable,
            quote(0),
            cached("go/kimi-k3.1-pro", 2_000),
            None,
            0,
        ));
        assert_eq!(
            ranked[0], "go/kimi-k3.1-pro",
            "free models can answer too, but it has the request cached"
        );

        // Without the free models: the cheaper, the likelier.
        let paid: Vec<Candidate> = candidates
            .into_iter()
            .filter(|c| c.pricing.tier() != Tier::Free)
            .collect();
        // MiniMax costs 0.00062 USD, Go's Kimi 0.00167 at the same score: 1.43 doublings,
        // for a weight of 0.33. Go's MiniMax-M4 costs 0.00207: 1.74 doublings, for 0.25,
        // and 1.24 times Go's Kimi, which scores as high, for 0.91 of that. OpenRouter's
        // Kimi costs 0.0081: 3.7 doublings, for 0.07. Gemini 4 Argon costs 21.5 times the
        // cheapest, 4.4 doublings, less 0.8 for its 4 points more: 0.07.
        assert_eq!(
            chances_for(&paid, &all_usable, &quote(0), None),
            [
                chance("minimax/MiniMax-M4", 0.59),
                chance("go/kimi-k3.1-pro", 0.194),
                chance("go/minimax-m4", 0.134),
                chance("router/moonshotai/kimi-k3.1-pro", 0.04),
                chance("go/gemini-4-argon", 0.042),
            ]
        );
        let picks: Vec<_> = (randoms.iter())
            .map(|random| rank(&paid, all_usable, quote(0), cold, None, *random).0[0].target())
            .collect();
        assert_eq!(
            picks,
            [
                "minimax/MiniMax-M4",
                "minimax/MiniMax-M4",
                "go/minimax-m4",
                "go/gemini-4-argon"
            ]
        );
        // With much input, the cheapest cached input counts most: 300,000 tokens cost 0.01
        // USD on Go's Kimi, 0.048 on MiniMax, 0.076 on OpenRouter's Kimi.
        assert_eq!(
            chances_for(&paid, &all_usable, &quote(300_000), None),
            [
                chance("go/kimi-k3.1-pro", 0.747),
                chance("minimax/MiniMax-M4", 0.143),
                chance("router/moonshotai/kimi-k3.1-pro", 0.082),
                chance("go/minimax-m4", 0.003),
                chance("go/gemini-4-argon", 0.025),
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
            chances_for(&two, &used_up, &quote(0), None),
            [
                chance("go-2/kimi-k3.1-pro", 0.333),
                chance("go/kimi-k3.1-pro", 0.333),
                chance("go/minimax-m4", 0.277),
                chance("go/gemini-4-argon", 0.057),
            ]
        );
        // Preferring 51, Gemini 4 Argon counts 4.36 times, the others 4 points below 1.69.
        assert_eq!(
            chances_for(&two, &used_up, &quote(0), Some(51.0)),
            [
                chance("go-2/kimi-k3.1-pro", 0.305),
                chance("go/kimi-k3.1-pro", 0.305),
                chance("go/minimax-m4", 0.254),
                chance("go/gemini-4-argon", 0.135),
            ]
        );
        // Go's month is nearly over with nothing of it used: its pace is 0.1, which each
        // model counts to the power of its price of input. Kimi, at 2 USD, and Gemini 4
        // Argon, at 4, count at a twentieth, 0.1 to the power of 1.3; MiniMax-M4, at 0.8,
        // at 0.086: it costs 2.1 times Kimi rather than 1.24, and its chance falls to a
        // third.
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_500_000);
        let mut month = slopfarm_upstream::Dialect::Exa.credit(0.0, now).unwrap();
        month.starts_at = now.checked_sub(Duration::from_secs(99 * 60 * 60));
        month.resets_at = Some(now + Duration::from_secs(60 * 60));
        let month = [month];
        let unused = |c: &Candidate| c.pricing.quote(0, c.answer, &month, now);
        assert_eq!(
            chances_for(&two, &used_up, &unused, None),
            [
                chance("go-2/kimi-k3.1-pro", 0.42),
                chance("go/kimi-k3.1-pro", 0.42),
                chance("go/minimax-m4", 0.089),
                chance("go/gemini-4-argon", 0.072),
            ]
        );
        let route = |cached: &dyn Fn(&Candidate) -> (u64, Route)| rank(&two, used_up, quote(0), cached, None, 0).1;
        let rank = |cached: &dyn Fn(&Candidate) -> (u64, Route), random| {
            targets(rank(&two, used_up, quote(0), cached, None, random))
        };
        let ranked = rank(&cached("go/gemini-4-argon", 2_000), 0);
        assert_eq!(ranked[0], "go/gemini-4-argon", "a conversation keeps its model");
        assert_eq!(route(&cached("go/gemini-4-argon", 2_000)), Route::Cache(None));
        assert_eq!(route(&cold), Route::Pick);
        let both = |c: &Candidate| warm(cached("go/gemini-4-argon", 2_000)(c).0 + cached("go/minimax-m4", 3_000)(c).0);
        let ranked = rank(&both, 0);
        assert_eq!(ranked[0], "go/minimax-m4", "the one with the most cached");
        assert_eq!(
            ranked[ranked.len() - 2..],
            ["router/moonshotai/kimi-k3.1-pro", "minimax/MiniMax-M4"],
            "what cannot answer comes last, what can again soonest at the end"
        );
        let ranked = rank(&cached("minimax/MiniMax-M4", 2_000), 0);
        assert_eq!(ranked[0], "go-2/kimi-k3.1-pro", "unless its model cannot answer");
        assert_eq!(route(&cached("minimax/MiniMax-M4", 2_000)), Route::Pick);
        // A pick tells why a start that a target had cached no longer decides, wherever
        // the pick goes.
        let over = |c: &Candidate| {
            (
                0,
                if c.model == "minimax-m4" {
                    Route::GraceOver
                } else {
                    Route::Pick
                },
            )
        };
        assert_eq!(route(&over), Route::GraceOver);
        assert_eq!(route(&|_| (0, Route::Compacted)), Route::Compacted);
        // Both Go accounts have it, from conversations that start the same: either gets it
        // by its chance.
        let shared =
            |c: &Candidate| warm(u64::from(c.model == "kimi-k3.1-pro" && c.provider.starts_with("go")) * 2_000);
        let picks = [0, u64::MAX - 1_000_000].map(|random| rank(&shared, random)[0].clone());
        assert_eq!(picks, ["go-2/kimi-k3.1-pro", "go/kimi-k3.1-pro"]);
        let ranked = targets(super::rank(
            &paid,
            all_usable,
            quote(0),
            cached("router/moonshotai/kimi-k3.1-pro", 2_000),
            None,
            0,
        ));
        assert_eq!(
            ranked[0], "router/moonshotai/kimi-k3.1-pro",
            "paid by use, while plans that cost less can answer"
        );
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

    /// A model's answers count with what Artificial Analysis's cost per task says, as 10
    /// answers. GLM-5.3 spends 1,000,000 tokens of output on a task, Kimi K3.1 Pro 500,000
    /// and Small 100,000; Muse has no cost per task and counts as the median, Kimi. Kimi's
    /// 90 answers took 300 tokens each, 0.0006 per task token, which counts 0.9; GLM's 2
    /// took 30, 0.00003, which counts a sixth; with 0.001 as one more, 0.000603 per task
    /// token. Decision models have no task tokens, and count with their endpoint's average
    /// answer.
    #[test]
    fn answers_are_expected_as_they_were_and_as_the_benchmark_says() {
        let benchmarks = [
            benchmark("GLM-5.3", "glm-5-3", 50.0, 4.0, (1.0, 4.0)),
            benchmark("Kimi K3.1 Pro", "kimi-k3-1-pro", 50.0, 5.0, (1.0, 10.0)),
            benchmark("Small", "small", 50.0, 0.1, (0.1, 1.0)),
            Benchmark {
                cost_per_task: None,
                ..benchmark("Muse", "muse", 50.0, 0.0, (1.0, 1.0))
            },
        ];
        let models = ["glm-5.3", "kimi-k3.1-pro", "small", "muse"].map(|m| offer(m, Some((1.0, 1.0)), None, None));
        let go = seller("go", false, 1.0, models.to_vec());
        let router = seller(
            "router",
            false,
            1.0,
            vec![offer("moonshotai/kimi-k3.1-pro", Some((1.0, 1.0)), None, None)],
        );
        let mut candidates = catalog(&benchmarks, &BTreeMap::new(), 40.0, &[go, router]);
        let decider = Candidate {
            endpoint: Feature::Decisions,
            model: "perplexity/pplx-decider-v1.3".into(),
            name: "pplx-decider-v1-3".into(),
            task_tokens: None,
            ..candidates[0].clone()
        };
        candidates.push(decider);
        let expected = |candidates: &[Candidate]| {
            (candidates.iter())
                .map(|c| (c.target(), (c.answer.round(), c.answers)))
                .collect::<BTreeMap<_, _>>()
        };
        expect_answers(&mut candidates, &[]);
        let before = expected(&candidates);
        let before = ["go/glm-5.3", "go/small", "go/muse", "go/perplexity/pplx-decider-v1.3"].map(|t| before[t].0);
        assert_eq!(before, [1000.0, 100.0, 500.0, 0.0], "0.001 per task token");

        let (chats, decisions) = (ChatRequest::PATH, DecisionRequest::PATH);
        let answers = [
            (chats, "moonshotai/kimi-k3.1-pro", 18_000, 60),
            (chats, "kimi-k3.1-pro", 9_000, 30),
            (chats, "glm-5.3", 60, 2),
            (decisions, "perplexity/pplx-decider-v1.3", 6, 2),
            (decisions, "other-decider", 33, 1),
        ];
        let answers = answers.map(|(endpoint, model, tokens, count)| (endpoint.into(), model.into(), tokens, count));
        expect_answers(&mut candidates, &answers);
        let wanted = [
            ("go/glm-5.3", (508.0, 2)),
            ("go/kimi-k3.1-pro", (300.0, 90)),
            ("go/muse", (302.0, 0)),
            ("go/perplexity/pplx-decider-v1.3", (11.0, 2)),
            ("go/small", (60.0, 0)),
            ("router/moonshotai/kimi-k3.1-pro", (300.0, 90)),
        ];
        let wanted = wanted.map(|(target, expected)| (target.to_owned(), expected)).into();
        assert_eq!(expected(&candidates), wanted);
    }

    #[test]
    fn decision_models_that_decisionbench_scores_take_decisions() {
        // As OpenRouter listed them on 2026-12-12, in USD per million tokens.
        let decides = |model: &str, input: f64, context: Option<u64>| Offer {
            context,
            lacks: vec![Feature::ChatCompletions, Feature::TextCompletions],
            ..offer(model, Some((input, 0.0)), None, None)
        };
        let router = seller(
            "router",
            false,
            1.0,
            vec![
                offer("lab/chat", Some((1.0, 2.0)), None, None),
                decides("perplexity/pplx-decider-v1.3:free", 0.0, Some(262_144)),
                decides("perplexity/pplx-decider-v1.3", 0.02, Some(262_144)),
                decides("liquid/d1.3-ultra:free", 0.0, Some(32_768)),
                decides("baseten/joey-1", 0.01, Some(32_768)),
                decides("antdigital/lingdt-decision-fast-1.0:free", 0.0, Some(32_768)),
                decides("respan/span-02", 0.02, None),
            ],
        );
        let other = seller(
            "other",
            false,
            1.0,
            vec![decides("perplexity/pplx-decider-v1.3", 0.01, Some(131_072))],
        );
        // As DecisionBench scored them on 2026-12-11; it scores no model without every result,
        // such as Ant's.
        let scored = |slug: &str, label: &str, score: f64| DecisionScore {
            slug: slug.into(),
            label: label.into(),
            score,
        };
        let scores = [
            scored("liquid/d1.3-ultra", "d1.3-ultra", 87.6),
            scored("perplexity/pplx-decider-v1.3", "Decider V1.3", 79.6),
            scored("respan/span-02", "Span 02", 60.0),
            scored("baseten/joey-1", "Joey 1", 27.7),
        ];
        let candidates = deciders(&scores, 60.0, &[router, other]);
        let seen: Vec<_> = (candidates.iter())
            .map(|c| {
                (
                    c.target(),
                    c.benchmark.as_str(),
                    c.score,
                    c.context,
                    c.price.map(|p| p.input),
                )
            })
            .collect();
        // Joey scores less than the floor, and Span's context is unknown. A model gets at
        // most the 100,000 tokens of a decision. A free one counts at the least price of the
        // same model; one without is free only.
        let target = |model: &str| model.to_owned();
        assert_eq!(
            seen,
            [
                (
                    target("router/perplexity/pplx-decider-v1.3:free"),
                    "Decider V1.3",
                    79.6,
                    100_000,
                    Some(0.01)
                ),
                (
                    target("router/perplexity/pplx-decider-v1.3"),
                    "Decider V1.3",
                    79.6,
                    100_000,
                    None
                ),
                (
                    target("router/liquid/d1.3-ultra:free"),
                    "d1.3-ultra",
                    87.6,
                    32_768,
                    None
                ),
                (
                    target("other/perplexity/pplx-decider-v1.3"),
                    "Decider V1.3",
                    79.6,
                    100_000,
                    None
                ),
            ]
        );
        assert_eq!(candidates[0].name, "pplx-decider-v1-3");
        assert!((candidates.iter()).all(|c| c.endpoint == Feature::Decisions));
        assert!(!candidates[2].countable(), "no budget can count it");
    }
}
