//! What models cost, and the price lists that some providers publish for a key, in one
//! shape for every provider. See `docs/providers.md`.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use slopfarm_types::Usage;

use crate::stream::parse;
use crate::{Dialect, Error};

/// What one month of OpenCode Go costs, and how much allowance it gives (seen live on
/// 2026-12-05).
pub(crate) const GO_PRICE: f64 = 10.0;
pub(crate) const GO_ALLOWANCE: f64 = 60.0;

/// What a request to a model counts against a MiniMax plan, in USD of the plan per USD of
/// its API price. MiniMax publishes no allowance; seen live on 2026-12-08 and again on
/// 2026-12-09, a week of Explore, 55 USD a month, held 131 USD of MiniMax-M3.1-Flash at
/// API prices and 28 of MiniMax-M4, and a week is 0.23 of a month.
const MINIMAX_PLAN: [(&str, f64); 2] = [("MiniMax-M4", 0.45), ("MiniMax-M3.1-Flash", 0.097)];

/// What a request to any model is estimated to count against a ChatGPT plan, in USD of the
/// plan per USD of its API price. OpenAI publishes no allowance. On slopfarm.de on
/// 2026-12-16, a point of a week of Pro 500, 1.15 USD of the plan, took 53 to 55 USD of
/// uncached input at API prices. Pro 500 is said to hold 50 times Plus, whose week Wokey
/// measured at 137 USD at API prices: 0.017. Wokey measured Pro 200 at 0.05.
const CODEX_PLAN: f64 = 0.021;

impl Dialect {
    /// What a request to each model counts against the provider's plans, in USD of the
    /// plan per USD of its API price, where the provider publishes no allowance: as seen
    /// live.
    pub fn plan_shares(self) -> &'static [(&'static str, f64)] {
        match self {
            Self::MiniMax => &MINIMAX_PLAN,
            _ => &[],
        }
    }

    /// What a request to any model is estimated to count against the provider's plans, in
    /// USD of the plan per USD of its API price, where the provider publishes no allowance
    /// and the share is not known: as others measured it.
    pub fn estimated_share(self) -> Option<f64> {
        match self {
            Self::Codex => Some(CODEX_PLAN),
            _ => None,
        }
    }
}

/// What a model costs, in USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    /// Input tokens from the provider's cache; the input price if not given.
    pub cached_input: Option<f64>,
}

impl Price {
    /// Whether tokens cost nothing at this price.
    pub fn free(&self) -> bool {
        self.input == 0.0 && self.output == 0.0
    }

    /// The price of input tokens from the provider's cache.
    pub fn cached(&self) -> f64 {
        self.cached_input.unwrap_or(self.input)
    }

    /// What the tokens of a request cost at this price, in USD.
    pub fn estimate(&self, usage: &Usage) -> f64 {
        let cached = usage
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens)
            .unwrap_or(0)
            .min(usage.prompt_tokens);
        let usd = |per_million: f64, tokens: u64| per_million * tokens as f64 / 1e6;
        usd(self.input, usage.prompt_tokens - cached)
            + usd(self.cached(), cached)
            + usd(self.output, usage.completion_tokens)
    }
}

/// USD per million tokens at a model ratio of 1, where new-api counts a token as one unit
/// of spending: 0.002 USD per 1,000 tokens.
const RATIO_USD: f64 = 1e6 / crate::quota::QUOTA_PER_USD;

/// OpenLux's prices for the models of a key, from its public price list and the key's
/// groups. A model costs its list price times the ratio of the group that serves the
/// request, which OpenLux picks among the key's groups that serve the model; this is the
/// highest of their ratios. A key in auto mode may use every group. Models priced per
/// call, models that no group of the key serves, and models that a group of the key
/// serves without a ratio in the list have no price.
pub(crate) fn openlux(pricing: &[u8], subscription: &[u8]) -> Result<BTreeMap<String, Price>, Error> {
    let List { data, group_ratio } = parse(pricing)?;
    let Subscription { group } = parse(subscription)?;
    let groups: Vec<&str> = group.split(',').map(str::trim).filter(|g| !g.is_empty()).collect();
    let any = groups.is_empty() || groups.contains(&"auto");
    let prices = data.into_iter().filter(|m| m.quota_type == 0).filter_map(|m| {
        let ratios = (m.enable_groups.iter())
            .filter(|g| any || groups.contains(&g.as_str()))
            .map(|g| group_ratio.get(g).copied());
        let ratio = ratios.collect::<Option<Vec<_>>>()?.into_iter().reduce(f64::max)?;
        let input = m.model_ratio? * RATIO_USD * ratio;
        let price = Price {
            input,
            output: input * m.completion_ratio?,
            cached_input: m.cache_ratio.map(|c| input * c),
        };
        Some((m.model_name, price))
    });
    Ok(prices.collect())
}

/// `/api/pricing`: every model with its ratios and the groups that serve it, and the
/// ratio of each group.
#[derive(Deserialize)]
struct List {
    data: Vec<Listed>,
    group_ratio: HashMap<String, f64>,
}

#[derive(Deserialize)]
struct Listed {
    model_name: String,
    /// 0 for prices per token, 1 for a price per call.
    #[serde(default)]
    quota_type: u8,
    model_ratio: Option<f64>,
    completion_ratio: Option<f64>,
    cache_ratio: Option<f64>,
    #[serde(default)]
    enable_groups: Vec<String>,
}

/// `/v1/dashboard/billing/subscription`: the key's groups, separated by commas.
#[derive(Deserialize)]
struct Subscription {
    group: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// From `/api/pricing` as seen live on 2026-12-06, trimmed.
    fn list() -> serde_json::Value {
        let codex = ["Azure-Gpt-3", "Codex-Gpt-1", "Codex-Gpt-2", "Openai-Gpt-2"];
        json!({"success": true, "data": [
            {"model_name": "gpt-6.1-terra", "quota_type": 0, "model_ratio": 0.5, "model_price": 0,
             "completion_ratio": 5, "cache_ratio": 0.05, "enable_groups": codex,
             "step_ratios": [{"step_size": 272000, "prompt_step_ratio": 1}]},
            {"model_name": "gpt-4.1-mini-2025-04-14", "quota_type": 0, "model_ratio": 0.2,
             "completion_ratio": 4, "enable_groups": ["Azure-Gpt-1", "Azure-Gpt-2"]},
            {"model_name": "gpt-4.1-mini", "quota_type": 0, "model_ratio": 0.2,
             "completion_ratio": 4, "enable_groups": ["Azure-Gpt-2"]},
            {"model_name": "gpt-image-2-c", "quota_type": 1, "model_price": 0.04, "enable_groups": ["Codex-Gpt-2"]},
            // Codex-Gpt-3 has no ratio in the list.
            {"model_name": "gpt-6.1-luna", "quota_type": 0, "model_ratio": 0.5, "completion_ratio": 5,
             "enable_groups": ["Codex-Gpt-1", "Codex-Gpt-3"]}
        ], "group_ratio": {"Azure-Gpt-1": 0.044, "Azure-Gpt-2": 0.1, "Azure-Gpt-3": 0.2,
                           "Codex-Gpt-1": 0.03677, "Codex-Gpt-2": 0.05883, "Openai-Gpt-2": 0.7353}})
    }

    fn prices(groups: &str) -> BTreeMap<String, Price> {
        let subscription = json!({"object": "billing_subscription", "token_name": "slopfarm", "group": groups});
        openlux(list().to_string().as_bytes(), subscription.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn openlux_prices_a_model_at_the_dearest_group_of_the_key() {
        let prices = prices("Azure-Gpt-1,Codex-Gpt-2,Codex-Gpt-1");
        let names: Vec<_> = prices.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            ["gpt-4.1-mini-2025-04-14", "gpt-6.1-luna", "gpt-6.1-terra"],
            "only models of the key's groups, priced per token"
        );
        let terra = prices["gpt-6.1-terra"];
        assert!((terra.input - 0.05883).abs() < 1e-12, "{terra:?}");
        assert!((terra.output - 5.0 * 0.05883).abs() < 1e-12, "{terra:?}");
        assert!(
            (terra.cached_input.unwrap() - 0.05 * 0.05883).abs() < 1e-12,
            "{terra:?}"
        );
        let mini = prices["gpt-4.1-mini-2025-04-14"];
        assert!((mini.input - 0.4 * 0.044).abs() < 1e-12, "{mini:?}");
        assert_eq!(mini.cached_input, None, "no cache ratio: the input price");

        // Seen live: "Say hi" took 4091 prompt tokens, 3968 of them cached, and 8 completion
        // tokens at Codex-Gpt-2, and was charged 11 quota: 22 millionths of a USD.
        let usage: Usage = serde_json::from_value(json!({
            "prompt_tokens": 4091, "completion_tokens": 8, "total_tokens": 4099,
            "prompt_tokens_details": {"cached_tokens": 3968}
        }))
        .unwrap();
        let usd = terra.estimate(&usage);
        assert!((usd * 500_000.0 - 10.63).abs() < 0.01, "{usd}");
    }

    #[test]
    fn a_key_in_auto_mode_may_use_every_group() {
        for groups in ["auto", ""] {
            let terra = prices(groups)["gpt-6.1-terra"];
            assert!((terra.input - 0.7353).abs() < 1e-12, "{groups:?}: {terra:?}");
        }
        let unknown = openlux(list().to_string().as_bytes(), b"{}");
        assert!(unknown.is_err(), "an answer without groups is not auto mode");
    }

    /// new-api leaves the ratios of groups that an anonymous caller may not use out of the
    /// list, and such a group may bill any ratio.
    #[test]
    fn a_group_of_the_key_without_a_ratio_leaves_its_models_unpriced() {
        for groups in ["Codex-Gpt-1,Codex-Gpt-3", "auto"] {
            assert_eq!(prices(groups).get("gpt-6.1-luna"), None, "{groups:?}");
        }
        let luna = prices("Codex-Gpt-1")["gpt-6.1-luna"];
        assert!((luna.input - 0.03677).abs() < 1e-12, "{luna:?}");
    }
}
