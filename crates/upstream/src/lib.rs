//! Client for OpenAI-compatible endpoints.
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
mod sse;
mod stream;
mod tape;

pub use client::Client;
pub use dialect::{Dialect, flatten_text};
pub use error::Error;
pub use features::{Capabilities, Feature, Wire};
pub use http::Method;
pub use normalize::Normalize;
pub use offer::Offer;
pub use price::Price;
pub use quota::{ModelLeft, Quota, Window};
pub use stream::Chunks;
pub use tape::{Exchange, Tape};
