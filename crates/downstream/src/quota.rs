//! What a key may still use: the limits of the key and of each model that it may use, at
//! `/v1/quotas`, and those that a request counted against in the `RateLimit-Policy` and
//! `RateLimit` headers of its answer, as draft 12 of the IETF's RateLimit header fields
//! has them.

use axum::http::{HeaderName, HeaderValue};
use serde::Serialize;
use serde_with::skip_serializing_none;

/// What a key may still use.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Quotas {
    /// The client's name, where the gateway has clients.
    pub name: Option<String>,
    /// When the key stops working, in Unix seconds.
    pub expires_at: Option<u64>,
    /// The limits of the key, whatever model it asks for.
    pub limits: Vec<Limit>,
    /// The models that the key may use and that have limits of their own.
    pub models: Vec<ModelLimits>,
}

/// The limits of a model.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModelLimits {
    pub id: String,
    pub limits: Vec<Limit>,
}

/// A limit of a key or of a model, as it stands.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Limit {
    /// The window it counts in, such as `5h`, or as a provider names it, such as `5 hours`.
    pub window: String,
    /// The window's length in seconds, where known.
    pub seconds: Option<u64>,
    /// How much of it is used, from 0 to 1.
    pub used: f64,
    /// Whether requests are refused, or answered slowly, until more of it is free.
    pub used_up: bool,
    /// In how many seconds more of it is free, where known: when the oldest spending in a
    /// budget's window is older than the window, or once the window is used up, when it
    /// takes requests again; when a provider's window resets.
    pub resets_in: Option<u64>,
    /// What a budget allows in its window, in USD.
    pub limit_usd: Option<f64>,
    /// What is left of that to spend, in USD: nothing while the window is used up.
    pub left_usd: Option<f64>,
    /// The pace that a budget past its limit answers at, in characters per second, where
    /// it does not refuse.
    pub chars_per_second: Option<f64>,
}

/// The limits that a request counts against: those of its key and those of its model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Limits {
    pub key: Vec<Limit>,
    pub model: Vec<Limit>,
}

impl Limits {
    /// The `RateLimit-Policy` and `RateLimit` headers of the limits; none without limits.
    /// A policy is named by what it limits and its window, such as `"key 5h"`. Budgets
    /// count in millionths of a USD, other limits in percent of their window.
    pub(crate) fn headers(&self) -> Vec<(HeaderName, HeaderValue)> {
        let (mut names, mut policies, mut states) = (Vec::<String>::new(), Vec::new(), Vec::new());
        let scoped =
            (self.key.iter().map(|limit| ("key", limit))).chain(self.model.iter().map(|limit| ("model", limit)));
        for (scope, limit) in scoped {
            let name = format!("{scope} {}", limit.window);
            // Names that are the same, whatever their case, name one policy.
            let same = names.iter().filter(|other| other.eq_ignore_ascii_case(&name)).count();
            let unique = match same {
                0 => string(&name),
                n => string(&format!("{name} {}", n + 1)),
            };
            names.push(name);
            let (quota, available, unit) = match (limit.limit_usd, limit.left_usd) {
                (Some(usd), Some(left)) => (micros(usd), micros(left), "usd-micros"),
                _ if limit.used_up => (100, 0, "percent"),
                _ => (100, ((1.0 - limit.used) * 100.0).floor() as u64, "percent"),
            };
            let window = |seconds: Option<u64>| seconds.map_or(String::new(), |w| format!(";w={w}"));
            policies.push(format!("{unique};q={quota};qu=\"{unit}\"{}", window(limit.seconds)));
            states.push(format!("{unique};a={available}{}", window(limit.resets_in)));
        }
        if policies.is_empty() {
            return Vec::new();
        }
        [("ratelimit-policy", policies), ("ratelimit", states)]
            .into_iter()
            .filter_map(|(name, items)| {
                Some((
                    HeaderName::from_static(name),
                    HeaderValue::try_from(items.join(", ")).ok()?,
                ))
            })
            .collect()
    }
}

/// Millionths of a USD.
fn micros(usd: f64) -> u64 {
    (usd * 1e6).round() as u64
}

/// A string of a structured header field: printable ASCII in quotes.
fn string(text: &str) -> String {
    let mut quoted = String::from('"');
    for c in text.chars().filter(|c| matches!(c, ' '..='~')) {
        if matches!(c, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}
