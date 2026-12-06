//! What a provider's model list says about each model, in one shape for every provider.

use slopfarm_types::{Model, ReasoningEffort, Value};

use crate::{Dialect, Feature};

/// What one month of OpenCode Go costs, and how much allowance it gives (seen live on
/// 2026-12-05).
pub(crate) const GO_PRICE: f64 = 10.0;
pub(crate) const GO_ALLOWANCE: f64 = 60.0;

/// A model as its provider's model list describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    pub model: String,
    /// The most tokens of input it takes, if the list says: the input limit where the list
    /// has one, else the context.
    pub context: Option<u64>,
    /// USD per million input and output tokens, as the list prices it.
    pub price: Option<(f64, f64)>,
    /// The effort levels it takes, if the list says.
    pub efforts: Option<Vec<ReasoningEffort>>,
    /// The effort it runs at when a request names none, if the list says; `none` if it
    /// does not reason unless asked to.
    pub default_effort: Option<ReasoningEffort>,
    /// What a request counts against a subscription, in USD per USD of its API price,
    /// for a model that a subscription covers: for OpenCode Go, its share of the plan.
    pub plan_share: Option<f64>,
    /// What the model lacks beyond what its provider lacks.
    pub lacks: Vec<Feature>,
}

impl Dialect {
    /// What the provider's model list says about a model.
    pub fn offer(self, model: &Model) -> Offer {
        let extra = &model.extra;
        let number = |value: &Value| value.as_f64().or_else(|| value.as_str()?.parse().ok());
        let efforts = |value: &Value| {
            let list = value.as_array()?.iter().filter_map(Value::as_str);
            Some(list.map(ReasoningEffort::from).collect())
        };
        let mut offer = Offer {
            model: model.id.clone(),
            context: None,
            price: None,
            efforts: None,
            default_effort: None,
            plan_share: None,
            lacks: Vec::new(),
        };
        match self {
            Self::OpenCode => {
                let text = &extra.get("cost").unwrap_or(&Value::Null)["text"];
                // Seen live: Zen's GPT-5 models take 272,000 tokens of input within a context of 400,000.
                offer.context = extra
                    .get("limit")
                    .and_then(|l| l["input"].as_u64().or(l["context"].as_u64()));
                offer.price = number(&text["input"]["price"]).zip(number(&text["output"]["price"]));
                let reasoning = extra.get("capabilities").map(|c| &c["reasoning"]);
                offer.efforts = reasoning.and_then(|r| efforts(&r["effort"]));
                offer.default_effort = (reasoning.map(|r| &r["default"]))
                    .filter(|default| default["type"] == "effort")
                    .and_then(|default| default["value"].as_str())
                    .map(ReasoningEffort::from);
                offer.plan_share = (extra.get("go"))
                    .and_then(|go| number(&go["monthly_usage"]["go"]))
                    .filter(|limit| *limit > 0.0)
                    .map(|limit| GO_PRICE / limit);
                // A model whose every API takes only some tool choices cannot be made to
                // call a tool; seen live: glm-5.4 ignored a required call.
                let apis = extra.get("api").and_then(Value::as_object);
                let choices = apis
                    .into_iter()
                    .flatten()
                    .map(|(_, api)| &api["capabilities"]["tools"]["choice"]);
                let forced = |choice: &Value| {
                    let list = choice
                        .as_array()
                        .map(|l| l.iter().filter_map(Value::as_str).collect::<Vec<_>>());
                    list.is_none_or(|l| l.contains(&"required") && l.contains(&"tool"))
                };
                if apis.is_some_and(|apis| !apis.is_empty()) && !choices.clone().any(forced) {
                    offer.lacks.push(Feature::ToolChoice);
                }
            }
            Self::OpenRouter => {
                let pricing = extra.get("pricing");
                let per_million = |name: &str| pricing.and_then(|p| number(&p[name])).map(|usd| usd * 1e6);
                offer.context = extra.get("context_length").and_then(Value::as_u64);
                offer.price = per_million("prompt").zip(per_million("completion"));
                let reasoning = extra.get("reasoning");
                offer.efforts = reasoning.and_then(|r| efforts(&r["supported_efforts"]));
                offer.default_effort = match reasoning.map(|r| &r["default_enabled"]) {
                    Some(Value::Bool(false)) => Some(ReasoningEffort::None),
                    _ => (reasoning.and_then(|r| r["default_effort"].as_str())).map(ReasoningEffort::from),
                };
                let supported = extra.get("supported_parameters").and_then(Value::as_array);
                if supported.is_some_and(|list| !list.iter().any(|p| p == "tool_choice")) {
                    offer.lacks.push(Feature::ToolChoice);
                }
            }
            _ => {}
        }
        offer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model(value: Value) -> Model {
        serde_json::from_value(value).unwrap()
    }

    // Trimmed from the lists as seen live on 2026-12-06.

    #[test]
    fn opencode_go_lists_context_prices_efforts_and_plan_shares() {
        let kimi = model(json!({"id": "kimi-k3.1-pro", "object": "model", "type": "chat",
            "limit": {"context": 1_048_576, "output": 1_048_576},
            "cost": {"text": {"input": {"price": 2, "cache": {"read": 0.2}}, "output": {"price": 10}}},
            "capabilities": {"reasoning": {"supported": true, "default": {"type": "effort", "value": "max"}, "effort": ["low", "high", "max"]}},
            "api": {"chat-completions": {"capabilities": {"tools": {"choice": ["auto", "none", "required", "tool"]}}}},
            "go": {"monthly_usage": {"go": 60, "go-plus": 120, "go-teams": 65}}}));
        let offer = Dialect::OpenCode.offer(&kimi);
        assert_eq!(offer.context, Some(1_048_576));
        assert_eq!(offer.price, Some((2.0, 10.0)));
        assert_eq!(
            offer.efforts,
            Some(vec![ReasoningEffort::Low, ReasoningEffort::High, ReasoningEffort::Max])
        );
        assert_eq!(offer.default_effort, Some(ReasoningEffort::Max));
        assert_eq!(offer.plan_share, Some(10.0 / 60.0));
        assert!(offer.lacks.is_empty());

        let gpt = model(json!({"id": "gpt-5.2", "object": "model", "limit": {"context": 400_000, "input": 272_000}}));
        assert_eq!(
            Dialect::OpenCode.offer(&gpt).context,
            Some(272_000),
            "the input limit counts"
        );

        let glm = model(json!({"id": "glm-5.4", "object": "model",
            "api": {"chat-completions": {"capabilities": {"tools": {"choice": ["auto"]}}}},
            "go": {"monthly_usage": {"go": 15}}}));
        assert_eq!(Dialect::OpenCode.offer(&glm).lacks, [Feature::ToolChoice]);
        let free = model(json!({"id": "beam-contributor", "object": "model",
            "cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}}, "go": {"monthly_usage": null}}));
        let offer = Dialect::OpenCode.offer(&free);
        assert_eq!((offer.price, offer.plan_share), (Some((0.0, 0.0)), None));
    }

    #[test]
    fn openrouter_lists_context_prices_and_efforts() {
        let kimi = model(json!({"id": "moonshotai/kimi-k3.1-pro", "context_length": 1_048_576,
            "pricing": {"prompt": "0.000000253", "completion": "0.0000081"},
            "reasoning": {"supported_efforts": ["max", "high", "low", "none"], "default_effort": "max"},
            "supported_parameters": ["reasoning_effort", "tool_choice", "tools"]}));
        let offer = Dialect::OpenRouter.offer(&kimi);
        assert_eq!(offer.context, Some(1_048_576));
        let (input, output) = offer.price.unwrap();
        assert!((input - 0.253).abs() < 1e-9 && (output - 8.1).abs() < 1e-9);
        assert_eq!(offer.efforts.unwrap().len(), 4);
        assert_eq!(offer.default_effort, Some(ReasoningEffort::Max));
        assert!(offer.lacks.is_empty());

        let free = model(
            json!({"id": "nvidia/nemotron-3.5-lightning:free", "context_length": 1_000_000,
            "pricing": {"prompt": "0", "completion": "0"}, "supported_parameters": ["tools"]}),
        );
        let offer = Dialect::OpenRouter.offer(&free);
        assert_eq!((offer.price, offer.default_effort), (Some((0.0, 0.0)), None));

        let off = model(json!({"id": "openai/gpt-5.4", "reasoning": {"mandatory": false,
            "default_enabled": false, "supported_efforts": ["high", "medium", "none"], "default_effort": "medium"}}));
        assert_eq!(
            Dialect::OpenRouter.offer(&off).default_effort,
            Some(ReasoningEffort::None),
            "it reasons only when asked to"
        );
        assert_eq!(offer.lacks, [Feature::ToolChoice]);
    }

    #[test]
    fn other_providers_list_names_only() {
        let offer = Dialect::MiniMax.offer(&model(json!({"id": "MiniMax-M4"})));
        assert_eq!(offer.model, "MiniMax-M4");
        assert_eq!((offer.context, offer.price, offer.plan_share), (None, None, None));
    }
}
