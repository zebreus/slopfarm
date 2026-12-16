//! Client for OpenAI-compatible endpoints and for the web search of providers that search;
//! readers of the usage limits and prices that providers report; and the web client for
//! everything else slopfarm fetches, such as images, benchmarks and models.dev.
//!
//! ```no_run
//! # async fn run() -> Result<(), slopfarm_upstream::Error> {
//! use futures_util::StreamExt;
//! use slopfarm_types::{ChatRequest, Message};
//!
//! let client = slopfarm_upstream::Client::new("https://openrouter.ai/api/v1")?.api_key("sk-...")?;
//! let mut request = ChatRequest::new("openai/gpt-5-mini", vec![Message::user("Hi!")]);
//! let mut chunks = client.stream(&mut request).await?;
//! while let Some(chunk) = chunks.next().await {
//!     for choice in chunk?.choices {
//!         print!("{}", choice.delta.content.unwrap_or_default());
//!     }
//! }
//! # Ok(()) }
//! ```

mod client;
mod dialect;
mod error;
mod features;
mod normalize;
mod offer;
mod price;
mod quota;
mod reach;
mod responses;
mod search;
mod signin;
mod sse;
mod stream;
mod tape;

pub use client::{Client, Web};
pub use dialect::Dialect;
pub use error::{Error, about_minors, may_refuse, refusal};
pub use features::{Capabilities, Feature, Wire};
pub use normalize::Normalize;
pub use offer::{Offer, Uncensored};
pub use price::Price;
pub use quota::Window;
pub use responses::ENCRYPTED;
pub use search::{Found, Page, Search};
pub use signin::{Device, ISSUER, Tokens};
pub use stream::Chunks;
pub use tape::{Exchange, Tape};

/// Writes a value by its serde name, such as a variant as configuration files spell it.
fn serde_name(value: &impl serde::Serialize, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let name = serde_json::to_value(value).map_err(|_| std::fmt::Error)?;
    f.write_str(name.as_str().ok_or(std::fmt::Error)?)
}
