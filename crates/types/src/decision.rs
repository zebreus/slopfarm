//! `POST /systemone`, decisions in the shape of TypeSafe's System One: a state and named
//! questions go in, and an answer for each question comes out by name, as probabilities.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_with::skip_serializing_none;

use crate::{Endpoint, Extra, Map, PromptTokensDetails, Reported, Usage, Value};

/// A decision request.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DecisionRequest {
    pub model: String,
    /// What to decide about: a text or any JSON.
    pub state: Value,
    /// The questions by name, such as `{"type": "noul", "instructions": "..."}`: of the
    /// types `noul` (yes or no), `choice` and `score`, or of a type that a host adds.
    pub questions: Map<String, Value>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Endpoint for DecisionRequest {
    const PATH: &'static str = "/systemone";
    type Response = Decision;

    fn model_mut(&mut self) -> &mut String {
        &mut self.model
    }
}

/// The answers to a decision request.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub id: Option<String>,
    #[serde(default)]
    pub model: String,
    /// The answers by the names of the questions, such as `{"type": "noul", "noul": 0.98}`.
    #[serde(default)]
    pub answers: Map<String, Value>,
    #[serde(default, with = "system_one")]
    pub usage: Option<Usage>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Reported for Decision {
    fn id(&self) -> &str {
        self.id.as_deref().unwrap_or_default()
    }
    fn model_mut(&mut self) -> &mut String {
        &mut self.model
    }
    fn usage_mut(&mut self) -> &mut Option<Usage> {
        &mut self.usage
    }
}

/// The usage as System One spells it, `input_tokens` and `output_tokens`, and as OpenRouter
/// adds the cached tokens and the cost.
mod system_one {
    use super::*;

    #[skip_serializing_none]
    #[derive(Serialize, Deserialize)]
    struct Spelled {
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        output_tokens: u64,
        input_tokens_details: Option<PromptTokensDetails>,
        cost: Option<f64>,
        #[serde(flatten)]
        extra: Extra,
    }

    #[expect(clippy::ref_option, reason = "serde's `with` passes the field by reference")]
    pub(super) fn serialize<S: Serializer>(usage: &Option<Usage>, serializer: S) -> Result<S::Ok, S::Error> {
        let spelled = usage.as_ref().map(|usage| Spelled {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            input_tokens_details: usage.prompt_tokens_details.clone(),
            cost: usage.cost,
            extra: usage.extra.clone(),
        });
        spelled.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Usage>, D::Error> {
        let spelled = Option::<Spelled>::deserialize(deserializer)?;
        Ok(spelled.map(|spelled| Usage {
            prompt_tokens: spelled.input_tokens,
            completion_tokens: spelled.output_tokens,
            total_tokens: spelled.input_tokens + spelled.output_tokens,
            prompt_tokens_details: spelled.input_tokens_details,
            cost: spelled.cost,
            extra: spelled.extra,
            ..Usage::default()
        }))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn decisions_go_through_as_they_came() {
        // Trimmed from OpenRouter's answer, seen live on 2026-12-12.
        let answer = json!({"model": "perplexity/pplx-decider-v1.3-20261112",
            "answers": {"code": {"type": "noul", "noul": 0.999},
                "topic": {"type": "choice", "choice": "programming",
                    "probabilities": {"programming": 0.999, "cooking": 0.001}, "confidence": 0.998}},
            "usage": {"input_tokens": 145, "output_tokens": 3, "cost": 0.0, "is_byok": false,
                "input_tokens_details": {"cached_tokens": 128}},
            "id": "gen-dec-1", "provider": "Perplexity"});
        let mut decision: Decision = serde_json::from_value(answer.clone()).unwrap();
        assert_eq!(decision.id(), "gen-dec-1");
        let usage = decision.usage_mut().as_ref().unwrap();
        assert_eq!(
            (usage.prompt_tokens, usage.completion_tokens, usage.cost),
            (145, 3, Some(0.0))
        );
        assert_eq!(usage.prompt_tokens_details.as_ref().unwrap().cached_tokens, Some(128));
        assert_eq!(serde_json::to_value(&decision).unwrap(), answer);

        let request = json!({"model": "m", "state": {"text": "hi"},
            "questions": {"code": {"type": "noul", "instructions": "Is it code?"}}, "seed": 1});
        let parsed: DecisionRequest = serde_json::from_value(request.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), request);
    }
}
