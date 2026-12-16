//! What a provider's model list says about each model, in one shape for every provider.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use slopfarm_types::{Extra, Model, ModelList, ReasoningEffort, Value};

use crate::price::GO_PRICE;
use crate::stream::parse;
use crate::{Dialect, Error, Feature, Price};

/// A model as its provider's model list describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    pub model: String,
    /// The most tokens of input it takes, if the list says: the input limit where the list
    /// has one, else the context.
    pub context: Option<u64>,
    /// What it costs, as the list prices it.
    pub price: Option<Price>,
    /// The effort levels it takes, if the list says.
    pub efforts: Option<Vec<ReasoningEffort>>,
    /// What a request counts against a subscription, in USD per USD of its API price,
    /// for a model that a subscription covers: for OpenCode Go, its share of the plan.
    pub plan_share: Option<f64>,
    /// What the model lacks beyond what its provider lacks.
    pub lacks: Vec<Feature>,
    /// What it answers that most models refuse, any of them.
    pub uncensored: BTreeSet<Uncensored>,
}

/// One thing that a model answers although most models refuse it; a model may answer
/// several, or all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Uncensored {
    /// Whatever it is asked: its refusals were taken out.
    Abliterated,
    /// Sexual content.
    Nsfw,
    /// Attacks on computers, such as exploits and malware.
    Cyber,
}

impl Uncensored {
    /// What an abliterated model answers.
    pub(crate) const ALL: [Self; 3] = [Self::Abliterated, Self::Nsfw, Self::Cyber];
}

/// The name in configuration files and on the dashboard, such as `abliterated`.
impl fmt::Display for Uncensored {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        crate::serde_name(self, f)
    }
}

/// What slopfarm keeps of the models in Codex's list, which also holds their instructions
/// and Codex's settings for them.
const CODEX_KEEPS: [&str; 6] = [
    "display_name",
    "description",
    "context_window",
    "max_context_window",
    "input_modalities",
    "supported_reasoning_levels",
];

impl Dialect {
    /// The provider's model list in OpenAI's shape. Codex lists `models` by their `slug`,
    /// some hidden from its picker, which slopfarm leaves out too.
    pub(crate) fn read_models(self, body: &[u8]) -> Result<ModelList, Error> {
        if self != Self::Codex {
            return parse(body);
        }
        #[derive(Deserialize)]
        struct Codex {
            models: Vec<Extra>,
        }
        let Codex { models } = parse(body)?;
        let listed = models
            .into_iter()
            .filter(|model| model.get("visibility").is_none_or(|v| v == "list"));
        let models = listed.filter_map(|mut extra| {
            let mut model = Model::new(extra.remove("slug")?.as_str()?, "openai");
            extra.retain(|name, _| CODEX_KEEPS.contains(&name.as_str()));
            model.extra = extra;
            Some(model)
        });
        Ok(ModelList::new(models.collect()))
    }

    /// What the provider's model list says about a model.
    pub fn offer(self, model: &Model) -> Offer {
        let extra = &model.extra;
        // OpenRouter lists its routers, whose price varies, at -1.
        let number = |value: &Value| (value.as_f64().or_else(|| value.as_str()?.parse().ok())).filter(|n| *n >= 0.0);
        let efforts = |value: &Value| {
            let list = value.as_array()?.iter().filter_map(Value::as_str);
            Some(list.map(ReasoningEffort::from).collect())
        };
        let mut offer = Offer {
            model: model.id.clone(),
            context: None,
            price: None,
            efforts: None,
            plan_share: None,
            lacks: Vec::new(),
            uncensored: self.uncensored(),
        };
        // Models that say in the name that they are abliterated answer all; one named for
        // cyber answers that.
        let id = model.id.to_lowercase();
        if ["abliterated", "heretic", "uncensored"]
            .iter()
            .any(|word| id.contains(word))
        {
            offer.uncensored.extend(Uncensored::ALL);
        }
        if id.contains("cyber") {
            offer.uncensored.insert(Uncensored::Cyber);
        }
        match self {
            Self::OpenCode => {
                let text = &extra.get("cost").unwrap_or(&Value::Null)["text"];
                // Seen live: Zen's GPT-5 models take 272,000 tokens of input within a context of 400,000.
                offer.context = extra
                    .get("limit")
                    .and_then(|l| l["input"].as_u64().or(l["context"].as_u64()));
                offer.price =
                    (number(&text["input"]["price"]).zip(number(&text["output"]["price"]))).map(|(input, output)| {
                        Price {
                            input,
                            output,
                            cached_input: number(&text["input"]["cache"]["read"]),
                        }
                    });
                offer.efforts = (extra.get("capabilities")).and_then(|c| efforts(&c["reasoning"]["effort"]));
                // The plan covers chat models; the list also limits embedding models.
                let chat = extra
                    .get("type")
                    .and_then(Value::as_str)
                    .is_none_or(|kind| kind == "chat");
                offer.plan_share = (extra.get("go").filter(|_| chat))
                    .and_then(|go| number(&go["monthly_usage"]["go"]))
                    .filter(|limit| *limit > 0.0)
                    .map(|limit| GO_PRICE / limit);
                // A model whose every API takes only some tool choices, or names none,
                // cannot be made to call a tool. Seen live: glm-5.4, longcat-2.5 and step-5
                // ignored a required call, and Muse Spark Contributor refused it.
                let forced = |api: &Value| {
                    let choices = api["capabilities"]["tools"]["choice"].as_array();
                    choices.is_some_and(|l| ["required", "tool"].iter().all(|c| l.iter().any(|v| v == c)))
                };
                if let Some(apis) = extra.get("api").and_then(Value::as_object)
                    && !apis.is_empty()
                    && !apis.values().any(forced)
                {
                    offer.lacks.push(Feature::ToolChoice);
                }
            }
            // Entrim lists prices as OpenRouter does, and the input it takes as
            // `max_input_tokens`.
            Self::OpenRouter | Self::Entrim => {
                let pricing = extra.get("pricing");
                let per_million = |name: &str| pricing.and_then(|p| number(&p[name])).map(|usd| usd * 1e6);
                // OpenRouter lists a context of 0 for models whose context it does not
                // know, as for some decision models on 2026-12-12.
                offer.context = (extra.get("context_length").or(extra.get("max_input_tokens")))
                    .and_then(Value::as_u64)
                    .filter(|&context| context > 0);
                // A model that costs something for each request, as one that searches the web
                // to decide, has no price by its tokens alone.
                let per_request = per_million("request").is_some_and(|usd| usd > 0.0);
                let price = (per_million("prompt").zip(per_million("completion"))).filter(|_| !per_request);
                offer.price = price.map(|(input, output)| Price {
                    input,
                    output,
                    cached_input: per_million("input_cache_read"),
                });
                offer.efforts = extra.get("reasoning").and_then(|r| efforts(&r["supported_efforts"]));
                let supported = extra.get("supported_parameters").and_then(Value::as_array);
                if supported.is_some_and(|list| !list.iter().any(|p| p == "tool_choice")) {
                    offer.lacks.push(Feature::ToolChoice);
                }
            }
            // Seen live on 2026-12-16: models took 300,000 tokens within a `context_window`
            // of 272,000, which is where Codex compacts a conversation.
            Self::Codex => {
                offer.context = extra.get("max_context_window").and_then(Value::as_u64);
                offer.efforts = (extra.get("supported_reasoning_levels").and_then(Value::as_array)).map(|levels| {
                    let named = levels.iter().filter_map(|level| level["effort"].as_str());
                    named.map(ReasoningEffort::from).collect()
                });
            }
            _ => {}
        }
        // Lists that name the input a model takes, or flag it: OpenRouter's
        // `architecture.input_modalities`, the `modalities.input` of OpenCode and Vercel,
        // which name media types such as `image/png` and PDFs as `pdf`, Codex's
        // `input_modalities`, Requesty's `supports_vision` and `supports_vision_url`, and
        // Mistral's `capabilities`.
        let modalities = (extra.get("architecture").and_then(|a| a["input_modalities"].as_array()))
            .or_else(|| extra.get("modalities").and_then(|m| m["input"].as_array()))
            .or_else(|| extra.get("input_modalities").and_then(Value::as_array));
        let takes =
            |name: &str| modalities.map(|list| (list.iter().filter_map(Value::as_str)).any(|m| kind(m) == name));
        let flag = |name: &str| extra.get(name).and_then(Value::as_bool);
        let capability = |name: &str| extra.get("capabilities").and_then(|c| c[name].as_bool());
        for (feature, takes) in [
            (
                Feature::Images,
                takes("image").or(flag("supports_vision")).or(capability("vision")),
            ),
            (Feature::AudioInput, takes("audio").or(capability("audio"))),
            (Feature::Files, takes("file")),
            (Feature::RemoteImages, flag("supports_vision_url")),
        ] {
            if takes == Some(false) {
                offer.lacks.push(feature);
            }
        }
        // Lists that name what a model answers with, OpenRouter's
        // `architecture.output_modalities` and the `modalities.output` of OpenCode and
        // Vercel: only decision models answer decisions, and they write no text.
        let output = (extra
            .get("architecture")
            .and_then(|a| a["output_modalities"].as_array()))
        .or_else(|| extra.get("modalities").and_then(|m| m["output"].as_array()));
        if let Some(output) = output {
            let answers = |name: &str| output.iter().any(|m| m == name);
            match answers("decisions") {
                false => offer.lacks.push(Feature::Decisions),
                true if !answers("text") => offer.lacks.extend([Feature::ChatCompletions, Feature::TextCompletions]),
                true => {}
            }
        }
        offer
    }
}

/// The kind of input a model list names: a media type such as `image/png` counts as its
/// kind, and a PDF as a file.
fn kind(modality: &str) -> &str {
    match modality {
        "pdf" | "application/pdf" => "file",
        other => other.split_once('/').map_or(other, |(kind, _)| kind),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model(value: Value) -> Model {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn codex_lists_the_models_of_its_picker() {
        let list = json!({"models": [
            {"slug": "gpt-6-sol", "visibility": "list", "context_window": 272_000, "max_context_window": 872_000,
             "input_modalities": ["text"], "base_instructions": "You are Codex.",
             "supported_reasoning_levels": [{"effort": "low", "description": "Fast"}, {"effort": "ultra"}]},
            {"slug": "codex-auto-review", "visibility": "hide"},
        ]});
        let list = Dialect::Codex.read_models(list.to_string().as_bytes()).unwrap();
        let [sol] = &list.data[..] else {
            panic!("one listed model")
        };
        assert_eq!(
            (sol.id.as_str(), sol.extra.get("base_instructions")),
            ("gpt-6-sol", None)
        );
        let offer = Dialect::Codex.offer(sol);
        assert_eq!(offer.context, Some(872_000));
        let efforts = [ReasoningEffort::Low, ReasoningEffort::from("ultra")];
        assert_eq!(offer.efforts.as_deref(), Some(&efforts[..]));
        assert_eq!(offer.lacks, [Feature::Images, Feature::AudioInput, Feature::Files]);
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
        let price = Price {
            input: 2.0,
            output: 10.0,
            cached_input: Some(0.2),
        };
        assert_eq!(offer.price, Some(price));
        assert_eq!(
            offer.efforts,
            Some(vec![ReasoningEffort::Low, ReasoningEffort::High, ReasoningEffort::Max])
        );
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
        // An API that names no tool choices takes only `auto`.
        let muse = model(json!({"id": "muse-spark-1.3-contributor", "object": "model",
            "api": {"responses": {"capabilities": {"tools": {"updates": []}}}},
            "go": {"monthly_usage": {"go": 60}}}));
        assert_eq!(Dialect::OpenCode.offer(&muse).lacks, [Feature::ToolChoice]);
        let free = model(json!({"id": "beam-contributor", "object": "model",
            "cost": {"text": {"input": {"price": 0}, "output": {"price": 0}}}, "go": {"monthly_usage": null}}));
        let offer = Dialect::OpenCode.offer(&free);
        let free = Price {
            input: 0.0,
            output: 0.0,
            cached_input: None,
        };
        assert_eq!((offer.price, offer.plan_share), (Some(free), None));
    }

    #[test]
    fn openrouter_lists_context_prices_and_efforts() {
        let kimi = model(json!({"id": "moonshotai/kimi-k3.1-pro", "context_length": 1_048_576,
            "pricing": {"prompt": "0.000000253", "completion": "0.0000081", "input_cache_read": "0.000000063"},
            "reasoning": {"supported_efforts": ["max", "high", "low", "none"], "default_effort": "max"},
            "supported_parameters": ["reasoning_effort", "tool_choice", "tools"]}));
        let offer = Dialect::OpenRouter.offer(&kimi);
        assert_eq!(offer.context, Some(1_048_576));
        let price = offer.price.unwrap();
        assert!((price.input - 0.253).abs() < 1e-9 && (price.output - 8.1).abs() < 1e-9);
        assert!((price.cached_input.unwrap() - 0.063).abs() < 1e-9, "{price:?}");
        assert_eq!(offer.efforts.unwrap().len(), 4);
        assert!(offer.lacks.is_empty());

        let free = model(
            json!({"id": "nvidia/nemotron-3.5-lightning:free", "context_length": 1_000_000,
            "pricing": {"prompt": "0", "completion": "0"}, "supported_parameters": ["tools"]}),
        );
        let offer = Dialect::OpenRouter.offer(&free);
        let price = offer.price.map(|p| (p.input, p.output, p.cached_input));
        assert_eq!((price, offer.efforts), (Some((0.0, 0.0, None)), None));
        assert_eq!(offer.lacks, [Feature::ToolChoice]);

        let router = model(json!({"id": "openrouter/auto", "pricing": {"prompt": "-1", "completion": "-1"}}));
        assert_eq!(Dialect::OpenRouter.offer(&router).price, None);
        let unknown = model(json!({"id": "respan/span-01", "context_length": 0}));
        assert_eq!(Dialect::OpenRouter.offer(&unknown).context, None);
        let searches = model(json!({"id": "parallel/decisions-fast",
            "pricing": {"prompt": "0", "completion": "0", "request": "0.001"}}));
        assert_eq!(Dialect::OpenRouter.offer(&searches).price, None, "no model for free");
    }

    #[test]
    fn entrim_lists_input_limits_and_prices() {
        // Trimmed from the list as seen live on 2026-12-15.
        let glm = model(json!({"id": "zai-org/GLM-5.3-Flash-Uncensored", "object": "model",
            "max_input_tokens": 1_048_576, "max_output_tokens": 131_072, "status": "stable",
            "pricing": {"prompt": "0.0000002", "completion": "0.0000005", "input_cache_read": "0.00000002", "discount": 0.0}}));
        let offer = Dialect::Entrim.offer(&glm);
        assert_eq!(offer.context, Some(1_048_576));
        let price = offer.price.unwrap();
        assert!((price.input - 0.2).abs() < 1e-9 && (price.output - 0.5).abs() < 1e-9);
        assert!((price.cached_input.unwrap() - 0.02).abs() < 1e-9, "{price:?}");
        assert_eq!(offer.uncensored, Uncensored::ALL.into(), "abliterated by its name");
        assert!(offer.lacks.is_empty(), "the list says nothing of images");
    }

    #[test]
    fn lists_name_the_input_a_model_takes() {
        let lacks = |dialect: Dialect, entry: Value| dialect.offer(&model(entry)).lacks;
        // Trimmed from the lists as seen live on 2026-12-09.
        let text = json!({"id": "nvidia/nemotron-3.5-lightning:free",
            "architecture": {"input_modalities": ["text"], "output_modalities": ["text"]}});
        let writes_text = [Feature::Images, Feature::AudioInput, Feature::Files, Feature::Decisions];
        assert_eq!(lacks(Dialect::OpenRouter, text), writes_text);
        let vision = json!({"id": "google/gemma-4-31b-it:free", "architecture": {"input_modalities": ["image", "text", "video"]}});
        assert_eq!(
            lacks(Dialect::OpenRouter, vision),
            [Feature::AudioInput, Feature::Files]
        );
        let pro = json!({"id": "deepseek-v4-pro", "modalities": {"input": ["text"], "output": ["text"]}});
        assert_eq!(lacks(Dialect::OpenCode, pro), writes_text);
        let flash = json!({"id": "deepseek-v4.1-flash", "modalities": {"input": ["text", "image/jpeg", "image/png"]}});
        assert_eq!(lacks(Dialect::OpenCode, flash), [Feature::AudioInput, Feature::Files]);
        let muse = json!({"id": "muse-spark-1.3-contributor",
            "modalities": {"input": ["text", "image/png", "video/mp4", "application/pdf", "audio/mpeg"]}});
        assert!(lacks(Dialect::OpenCode, muse).is_empty());
        let qwen = json!({"id": "alibaba/qwen3.5-flash", "type": "language", "modalities": {"input": ["text", "image", "pdf"]}});
        assert_eq!(lacks(Dialect::Vercel, qwen), [Feature::AudioInput]);
        let ergo = json!({"id": "doubleword/ergo-1.0", "supports_vision": false, "supports_vision_url": false});
        assert_eq!(lacks(Dialect::Requesty, ergo), [Feature::Images, Feature::RemoteImages]);
        let glm = json!({"id": "bedrock/glm-5.4@us-west-2", "supports_vision": true, "supports_vision_url": false});
        assert_eq!(lacks(Dialect::Requesty, glm), [Feature::RemoteImages]);
        // As Mistral's API reference describes its model cards.
        let mistral = json!({"id": "codestral-latest", "capabilities": {"completion_chat": true, "vision": false, "audio": false}});
        assert_eq!(lacks(Dialect::Mistral, mistral), [Feature::Images, Feature::AudioInput]);
    }

    #[test]
    fn decision_models_answer_only_decisions() {
        // Trimmed from OpenRouter's list, as seen live on 2026-12-12.
        let decider = json!({"id": "perplexity/pplx-decider-v1.3:free", "supported_parameters": [],
            "architecture": {"input_modalities": ["text", "image"], "output_modalities": ["decisions"]}});
        let lacks = Dialect::OpenRouter.offer(&model(decider)).lacks;
        assert!(
            lacks.ends_with(&[Feature::ChatCompletions, Feature::TextCompletions]),
            "{lacks:?}"
        );
        assert!(!lacks.contains(&Feature::Decisions));
        let both = json!({"id": "m", "architecture": {"output_modalities": ["text", "decisions"]}});
        assert!(Dialect::OpenRouter.offer(&model(both)).lacks.is_empty());
    }

    #[test]
    fn other_providers_list_names_only() {
        let offer = Dialect::MiniMax.offer(&model(json!({"id": "MiniMax-M4"})));
        assert_eq!(offer.model, "MiniMax-M4");
        assert_eq!((offer.context, offer.price, offer.plan_share), (None, None, None));
        assert!(offer.lacks.is_empty());
    }

    #[test]
    fn names_and_ablitron_tell_uncensored_models() {
        use Uncensored::{Abliterated, Cyber, Nsfw};
        let tags = |dialect: Dialect, id: &str| dialect.offer(&Model::new(id, "")).uncensored;
        for (id, expected) in [
            ("huihui-ai/Qwen3-8B-abliterated", vec![Abliterated, Nsfw, Cyber]),
            ("p-e-w/gemma-4-12b-it-heretic", vec![Abliterated, Nsfw, Cyber]),
            ("venice/Uncensored-24B", vec![Abliterated, Nsfw, Cyber]),
            ("acme/CyberCoder-7B", vec![Cyber]),
            ("moonshotai/kimi-k3.1-pro", vec![]),
        ] {
            assert_eq!(tags(Dialect::OpenAi, id), expected.into_iter().collect(), "{id}");
        }
        assert_eq!(
            tags(Dialect::Ablitron, "ablitron-pro"),
            [Abliterated, Nsfw, Cyber].into()
        );
    }
}
