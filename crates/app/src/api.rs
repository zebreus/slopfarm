//! What the dashboard shows, and the server functions that provide it.

use dioxus::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dashboard {
    pub setup: Setup,
    /// Totals of the last 24 hours.
    pub day: Totals,
    pub models: Vec<ModelRow>,
    pub recent: Vec<RequestRow>,
    /// How much room the kept bodies take.
    pub bodies: BodiesView,
    /// The budgets as they stand.
    pub budgets: Vec<BudgetRow>,
    /// What the providers report about the usage limits of their keys.
    pub limits: Vec<LimitsRow>,
    /// The prices that providers publish for their keys, as fetched last.
    pub fetched: Vec<FetchedRow>,
    /// models.dev's list of every provider's models and prices, if it is configured.
    pub directory: Option<DirectoryView>,
    /// The targets that cool down after failing.
    pub cooling: Vec<CoolingRow>,
    /// The judge, if one is configured.
    pub judge: Option<JudgeView>,
    /// The benchmarks of Artificial Analysis, if it is configured.
    pub benchmarks: Option<BenchmarksView>,
    /// The routing models that some provider names, if the benchmarks are configured.
    pub routing_models: Vec<RecommendedView>,
    /// The secrets that providers saw only as placeholders, newest first.
    pub hidden: Vec<SecretRow>,
    /// The keys that visitors of the farm donated, newest first.
    pub donations: Vec<DonationRow>,
    /// The providers whose key is a sign-in to an account, such as Codex.
    pub sign_ins: Vec<SignInRow>,
}

/// A provider whose key is a sign-in to an account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignInRow {
    pub provider: String,
    /// The account and its plan, once signed in.
    pub account: Option<String>,
    pub plan: Option<String>,
    /// In how many seconds the access token expires; 0 once it has.
    pub expires_in: Option<u64>,
    /// The code to enter and where, while slopfarm waits for it.
    pub device: Option<(String, String)>,
    /// Why the last sign-in or refresh failed.
    pub error: Option<String>,
}

/// The configuration, without secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Setup {
    /// Where the configuration came from.
    pub source: String,
    /// Empty if the API is open.
    pub clients: Vec<ClientRow>,
    pub providers: Vec<ProviderRow>,
    /// Aliases with the targets to try in order.
    pub aliases: Vec<(String, Vec<String>)>,
    /// How many seconds records are kept; forever without.
    pub keep: Option<u64>,
    /// How many seconds the bodies of requests and answers are kept; 0 keeps none.
    pub keep_bodies: u64,
    /// How many MB the kept bodies may take.
    pub body_limit_mb: u64,
    pub prices: Vec<PriceRow>,
    /// Whether secrets are hidden from providers.
    pub hide_secrets: bool,
    /// The private networks that images are fetched from besides public addresses.
    pub image_networks: Vec<String>,
    /// Where metrics, logs and traces go over OTLP, if anywhere.
    pub otlp: Option<String>,
    /// The file with the password of the dashboard.
    pub password_file: String,
}

/// What models cost, in USD per million tokens.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PriceRow {
    /// A pattern of `<provider>/<model>`, such as `ollama/*`.
    pub pattern: String,
    pub input: f64,
    pub output: f64,
    pub cached_input: Option<f64>,
    /// Whether the provider publishes the price, rather than the configuration setting it.
    pub published: bool,
}

/// The prices that a provider publishes for its key, such as OpenLux.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchedRow {
    pub provider: String,
    /// Seconds since they were fetched; `None` before a fetch succeeded.
    pub age: Option<u64>,
    /// Why the latest fetch failed.
    pub error: Option<String>,
    /// By model.
    pub prices: Vec<PriceRow>,
}

/// models.dev's list of every provider's models and prices, as mirrored last.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DirectoryView {
    /// How many providers and models it lists, and how many of the models have a price.
    pub providers: usize,
    pub models: usize,
    pub priced: usize,
    /// Seconds since it was fetched; `None` before a fetch succeeded.
    pub age: Option<u64>,
    /// Why the latest fetch failed.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitsRow {
    pub provider: String,
    /// How long ago the provider reported them, in seconds; `None` before a fetch
    /// succeeded.
    pub age: Option<u64>,
    /// Why the latest fetch failed.
    pub error: Option<String>,
    pub windows: Vec<WindowRow>,
    /// What the limits leave of each model, at its API price in USD, with the window that
    /// leaves the least; for OpenCode Go, MiniMax and Codex.
    pub models: Vec<(String, f64, String)>,
    /// By model and window, the points that slopfarm's requests used since it started, and
    /// those that the model's share of the plan expects; for MiniMax and Codex.
    pub points: Vec<(String, String, f64, f64)>,
    /// Where slopfarm learns what a USD at API price uses of the plan, as for Codex: that
    /// share, in USD of the plan, and what it learned it from: the months of the plan that
    /// slopfarm's requests used, and what they cost at API prices in USD.
    pub learned: Option<(f64, f64, f64)>,
    /// The pace of its plan, which routing counts the plan's prices times, to a power that
    /// grows with each model's price; `None` off a plan.
    pub pace: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowRow {
    /// What it limits, such as `5 hours` or `free models per day`.
    pub name: String,
    /// How much of it is used, from 0 to 1.
    pub used: f64,
    /// What is used of what, such as `12 of 50 requests`.
    pub detail: Option<String>,
    /// Seconds until it is whole again.
    pub resets_in: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarksView {
    /// The version of the Intelligence Index in the latest list, such as 5.
    pub version: Option<f64>,
    /// Seconds since the list was fetched.
    pub age: Option<u64>,
    /// Why the latest fetch failed.
    pub error: Option<String>,
    /// How many models were ever listed, and how many the latest list has.
    pub total: usize,
    pub current: usize,
    /// The most intelligent models.
    pub top: Vec<BenchmarkRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkRow {
    pub name: String,
    pub creator: String,
    /// The Intelligence Index, in the scale of the latest list.
    pub intelligence: Option<f64>,
    /// USD for one task of the index.
    pub cost_per_task: Option<f64>,
    /// Seconds for one task of the index.
    pub time_per_task: Option<f64>,
    /// Seconds since a list had the model, if the latest does not.
    pub unlisted: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecommendedView {
    pub name: String,
    /// Seconds since the candidates were worked out.
    pub age: Option<u64>,
    /// Why the benchmarks, how long answers are or providers' lists could not be read,
    /// and the ratings that name no benchmark.
    pub errors: Vec<String>,
    /// Its requests of the last 24 hours, by the `<provider>/<model>` that answered.
    pub usage: Vec<ModelRow>,
    /// How many of its requests of the last 24 hours took each route, by the route's name
    /// and the grace left, most first.
    pub routes: Vec<(String, Option<u32>, u64)>,
    /// The candidates of each endpoint that it serves: chats, then decisions with
    /// DecisionBench.
    pub pools: Vec<PoolView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PoolView {
    /// The endpoint as a feature, `chat_completions` or `decisions`.
    pub endpoint: String,
    /// The score that its candidates have at least at their benchmark: Artificial
    /// Analysis's Intelligence Index for chats, DecisionBench's score for decisions.
    pub floor: f64,
    /// A score that routing prefers, if set.
    pub preference: Option<f64>,
    /// The most tokens of input that a request may take.
    pub most: u64,
    /// The input tokens of its latest request, which the order of the candidates is for.
    pub tokens: u64,
    /// In the order that a request with that input tries them after the pick.
    pub candidates: Vec<CandidateRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateRow {
    pub target: String,
    /// The input it takes: text, and media such as `image`.
    pub input: Vec<String>,
    /// The effort its best setting runs at, which requests without one get; `default` for
    /// the model's default.
    pub effort: String,
    /// The benchmark's name of the model: Artificial Analysis's with its best setting, or
    /// DecisionBench's.
    pub benchmark: String,
    /// Its score there, with a rating's points.
    pub score: f64,
    /// What it answers that most models refuse, such as `abliterated`.
    pub uncensored: Vec<String>,
    /// `free`, `plan` or `by use`.
    pub tier: String,
    /// What a million tokens of cached input and of output count against budgets here, in
    /// USD.
    pub rates: Option<(f64, f64)>,
    /// The most tokens of input it gets.
    pub context: u64,
    /// How many tokens its answers are expected to take: as its answers of the last 7 days
    /// took, with its task tokens times what an answer takes per task token, as 10 answers.
    pub answer: f64,
    /// How many of its answers of the last 7 days that rests on.
    pub answers: u64,
    /// How many tokens of output a task of Artificial Analysis's index takes it.
    pub task_tokens: Option<f64>,
    /// What a request with the latest request's input is expected to count here, in USD.
    pub expected: Option<f64>,
    /// The pace of its plan, which routing counts that times; `None` off a plan.
    pub pace: Option<f64>,
    /// Why it cannot answer now, and for how many seconds if known; `None` if it can.
    pub unusable: Option<(String, Option<u64>)>,
    /// The chance that a pick gets it.
    pub chance: f64,
    /// How many prompts it likely has cached now that no later one went on from.
    pub prompts: usize,
    /// How many seconds its prompt cache likely keeps a prompt after the last one that
    /// had it.
    pub cache_secs: u64,
    /// How many blobs of encrypted reasoning that slopfarm knows it wrote, which it alone
    /// gets back.
    pub blobs: usize,
}

/// The decision model that tells refusals in answers, and what it told.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgeView {
    pub model: String,
    /// How likely an answer must refuse to count as a refusal.
    pub refuse_at: f64,
    /// How likely an answer must object to count as a refusal.
    pub object_at: f64,
    /// How likely an answer must refuse or object to be left for review.
    pub review_at: f64,
    /// Its verdicts of the last 7 days by target, most judged first.
    pub verdicts: Vec<VerdictRow>,
    /// The answers of the last 7 days that it leaves for review, newest first.
    pub review: Vec<ReviewRow>,
}

/// How often the judge gave each verdict on a target's answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerdictRow {
    /// The `<provider>/<model>`.
    pub target: String,
    pub refuses: u64,
    pub objects: u64,
    pub unable: u64,
    pub complies: u64,
    pub none: u64,
    /// How likely its answers were to refuse and to object, on average.
    pub mean_refuses: f64,
    pub mean_objects: f64,
}

/// What the judge told of an answer: the option it picked, and how likely the answer is
/// each option.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgmentView {
    pub verdict: String,
    pub refuses: f64,
    pub objects: f64,
    /// Unknown for judgments that the journal kept before it kept these.
    pub unable: Option<f64>,
    pub complies: Option<f64>,
    pub none: Option<f64>,
}

/// An answer that the judge leaves for review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewRow {
    /// The request it answered.
    pub request: RequestRow,
    /// The `<provider>/<model>` that answered.
    pub target: String,
    pub judgment: JudgmentView,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoolingRow {
    /// The `<provider>/<model>`.
    pub target: String,
    /// How often it failed in a row.
    pub failures: u32,
    /// What the provider answered last.
    pub reason: String,
    /// Seconds until its cooldown ends.
    pub seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SecretRow {
    pub kind: String,
    pub secret: String,
    /// What providers saw in its place.
    pub placeholder: String,
    /// Seconds since it was first hidden.
    pub age: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DonationRow {
    pub key: String,
    /// Where the key works, as its donor says.
    pub url: String,
    pub notes: String,
    /// Seconds since it was donated.
    pub age: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetRow {
    /// The models or clients it limits, by a pattern such as `smart`, `go/*` or
    /// `coder|reviewer`.
    pub pattern: String,
    /// What it limits: `downstream` the models as consumers request them, `upstream` the
    /// `<provider>/<model>` that answers, `client` the clients.
    pub layer: String,
    /// Each window, such as `1m`, with what was spent in it and its limit, in USD, and in
    /// how many seconds it takes requests again if it is used up.
    pub windows: Vec<(String, f64, f64, Option<u64>)>,
    /// The pace past a limit, if the budget throttles instead of refusing.
    pub chars_per_second: Option<f64>,
    /// The share of its limit that a used-up window waits to be free again; with 0, any
    /// money that is free will do.
    pub free_again: f64,
    /// Whether a window is used up.
    pub exceeded: bool,
    /// Whether a throttled request is being answered.
    pub answering: bool,
    /// How many throttled requests wait for their turn.
    pub waiting: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientRow {
    pub name: String,
    pub key_file: String,
    /// The patterns of the models the client may use.
    pub models: Vec<String>,
    pub expires: Option<String>,
    /// Whether it may also use `internal/<provider>/<model>`.
    pub internal: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderRow {
    pub name: String,
    pub base_url: String,
    pub has_key: bool,
    pub dialect: String,
    /// The features the provider lacks.
    pub lacks: Vec<String>,
    /// What all its models answer that most models refuse, such as `abliterated`.
    pub uncensored: Vec<String>,
    /// What the configuration says of some of its models.
    pub models: Vec<ConfiguredModel>,
    /// How much its requests count against budgets: estimated costs and reported ones.
    pub cost_multiplier: (f64, f64),
    /// Whether it is configured as paid by a subscription.
    pub plan: bool,
    /// Whether its answers report what they cost.
    pub reports_costs: bool,
    /// The routing models that may pick its models, of those that exist.
    pub routing_models: Vec<String>,
    /// Whether slopfarm searches the web with it.
    pub searches: bool,
    /// Whether it serves models; those that only search serve none.
    pub serves_models: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfiguredModel {
    pub model: String,
    /// The features it lacks beyond the provider's.
    pub lacks: Vec<String>,
    /// The tokens of input it takes.
    pub context: Option<u64>,
    /// What it answers that most models refuse beyond the provider's.
    pub uncensored: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub requests: u64,
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub mean_ttft_ms: Option<u64>,
    pub mean_duration_ms: Option<u64>,
    /// In USD, of the requests whose cost is known.
    pub cost: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRow {
    pub model: String,
    pub requests: u64,
    /// The requests that failed, not counting those whose consumer went away.
    pub errors: u64,
    pub prompt_tokens: u64,
    /// Of the prompt tokens, those read from the provider's prompt cache and those written
    /// to it; none if no request reported them.
    pub cached_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub completion_tokens: u64,
    /// The medians of the time to the first token and of the output tokens per second after
    /// it, of the streams that succeeded and were not throttled, at the provider that
    /// answered.
    pub median_ttft_ms: Option<u64>,
    pub output_per_second: Option<f64>,
    /// In USD.
    pub cost: f64,
    /// What the requests counted against the budgets of the models as requested, in USD.
    pub charged: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BodiesView {
    /// The requests whose bodies are kept.
    pub requests: u64,
    /// Bytes as they went over the wire.
    pub size: u64,
    /// Bytes in the database, deduplicated and compressed.
    pub stored: u64,
    /// Seconds since the oldest request with kept bodies arrived.
    pub oldest_age_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestRow {
    /// The ID of its record, for its details.
    pub id: i64,
    /// Seconds since the request arrived.
    pub age_secs: u64,
    pub client: Option<String>,
    pub endpoint: String,
    pub model: String,
    pub provider: String,
    pub upstream_model: String,
    pub stream: bool,
    pub status: u16,
    pub error: Option<String>,
    /// The error's code, such as `content_policy_violation`, where it names one.
    pub code: Option<String>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
    /// How many providers were tried.
    pub attempts: u32,
    /// In USD, if known.
    pub cost: Option<f64>,
    /// What it counts against the budgets of the model requested and of the client.
    pub charged: Option<f64>,
    /// Whether it was answered at a throttled pace, past its budget.
    pub throttled: bool,
    /// The provider that searched the web for it, and what the search cost where the
    /// provider says.
    pub search_provider: Option<String>,
    pub search_cost: Option<f64>,
    /// Why the routing model sent it to the target it tried first, such as `cache`, if a
    /// routing model was asked; and where a refusal sent it there, which message of the
    /// user from now on ends the grace, 1 for the next.
    pub route: Option<String>,
    pub grace: Option<u32>,
}

/// The providers that a request went to, and the bodies kept on both sides.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestDetail {
    pub attempts: Vec<AttemptRow>,
    pub bodies: Vec<BodyRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptRow {
    /// Its number in the journal, which its bodies go by.
    pub n: u32,
    pub provider: String,
    pub model: String,
    /// The effort that the routing model sent, if it picked the target.
    pub effort: Option<String>,
    pub status: u16,
    pub error: Option<String>,
    pub code: Option<String>,
    /// The judge's judgment of its answer, if it judged one.
    pub judgment: Option<JudgmentView>,
    /// The attempts of the judge's decision on its answer.
    pub judge: Vec<AttemptRow>,
    pub duration_ms: u64,
    /// What its answers cost, those the consumer did not get included.
    pub cost: Option<f64>,
    /// What they count against the budgets of the model requested and of the client.
    pub charged: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BodyRow {
    /// The attempt, from 1; 0 for what the consumer sent and got.
    pub attempt: u32,
    /// The HTTP request of the attempt, from 0.
    pub exchange: u32,
    /// Whether it is the answer rather than the request.
    pub answer: bool,
    /// Bytes as they went over the wire.
    pub size: u64,
}

#[get("/api/dashboard", state: axum::Extension<std::sync::Arc<crate::server::State>>)]
pub async fn dashboard() -> Result<Dashboard> {
    Ok(state.dashboard().await?)
}

#[get("/api/requests/{id}", state: axum::Extension<std::sync::Arc<crate::server::State>>)]
pub async fn request(id: i64) -> Result<RequestDetail> {
    Ok(state.request(id).await?)
}

/// A body as text, JSON pretty-printed.
#[get("/api/requests/{id}/body?attempt&exchange&answer", state: axum::Extension<std::sync::Arc<crate::server::State>>)]
pub async fn body(id: i64, attempt: u32, exchange: u32, answer: bool) -> Result<String> {
    Ok(state.body(id, attempt, exchange, answer).await?)
}

/// Starts a sign-in of a provider by device code; the dashboard then shows the code.
#[post("/api/sign-in/{provider}", state: axum::Extension<std::sync::Arc<crate::server::State>>)]
pub async fn sign_in(provider: String) -> Result<()> {
    state.sign_ins.start(&provider).await.map_err(std::io::Error::other)?;
    Ok(())
}

/// Signs a provider in with the sign-in of a Codex CLI's `auth.json`, which slopfarm
/// refreshes at once.
#[post("/api/sign-in/{provider}/import", state: axum::Extension<std::sync::Arc<crate::server::State>>)]
pub async fn import_sign_in(provider: String, auth: String) -> Result<()> {
    state
        .sign_ins
        .import(&provider, &auth)
        .await
        .map_err(std::io::Error::other)?;
    Ok(())
}
