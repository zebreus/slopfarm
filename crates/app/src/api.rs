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
}

/// The configuration, without secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Setup {
    /// Where the configuration came from.
    pub source: String,
    /// The base URL of the API, as the browser reached it.
    pub base_url: String,
    /// Empty if the API is open.
    pub clients: Vec<ClientRow>,
    pub providers: Vec<ProviderRow>,
    /// Aliases with the targets to try in order.
    pub aliases: Vec<(String, Vec<String>)>,
    /// How many days records are kept; forever without.
    pub keep_days: Option<u32>,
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
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub requests: u64,
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub mean_ttft_ms: Option<u64>,
    pub mean_duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelRow {
    pub model: String,
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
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
}

#[get("/api/dashboard", state: axum::Extension<std::sync::Arc<crate::server::State>>, headers: axum::http::HeaderMap)]
pub async fn dashboard() -> Result<Dashboard> {
    Ok(state.dashboard(&headers).await?)
}
