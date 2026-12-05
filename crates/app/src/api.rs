//! What the dashboard shows, and the server function that provides it.

use dioxus::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Dashboard {
    pub setup: Setup,
    /// Totals of the last 24 hours.
    pub day: Totals,
    pub models: Vec<ModelRow>,
    pub recent: Vec<RequestRow>,
    /// The budgets as they stand.
    pub budgets: Vec<BudgetRow>,
    /// How many secrets of each kind were hidden from providers.
    pub hidden: Vec<(String, u64)>,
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
    /// How many days records are kept; forever without.
    pub keep_days: Option<u32>,
    pub prices: Vec<PriceRow>,
    /// Whether secrets are hidden from providers.
    pub hide_secrets: bool,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetRow {
    /// The models it limits, by a pattern such as `smart`, `go/*` or `coder|reviewer`.
    pub pattern: String,
    /// Whether it limits the `<provider>/<model>` that answers, rather than the models
    /// as consumers request them.
    pub upstream: bool,
    /// Each window, such as `1m`, with what was spent in it and its limit, in USD.
    pub windows: Vec<(String, f64, f64)>,
    /// The pace past a limit, if the budget throttles instead of refusing.
    pub chars_per_second: Option<f64>,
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
    /// The models the client may use; all without.
    pub models: Option<Vec<String>>,
    pub expires: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderRow {
    pub name: String,
    pub base_url: String,
    pub has_key: bool,
    pub dialect: String,
    /// The features the provider lacks.
    pub lacks: Vec<String>,
    /// How much its requests count against budgets: estimated costs and reported ones.
    pub cost_multiplier: (f64, f64),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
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
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// In USD.
    pub cost: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestRow {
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
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
    /// How many providers were tried.
    pub attempts: u32,
    /// In USD, if known.
    pub cost: Option<f64>,
    /// Whether it was answered at a throttled pace, past its budget.
    pub throttled: bool,
}

#[get("/api/dashboard", state: axum::Extension<std::sync::Arc<crate::server::State>>)]
pub async fn dashboard() -> Result<Dashboard> {
    Ok(state.dashboard().await?)
}
