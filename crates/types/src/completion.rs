//! `POST /completions`, the legacy text completion endpoint. Code completion tools
//! still use it for fill-in-the-middle with `suffix`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_with::skip_serializing_none;

use crate::{Endpoint, Extra, FinishReason, Number, Reported, Stop, StreamOptions, Streamed, Usage};

/// A text completion request.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionRequest {
    pub model: String,
    pub prompt: Option<Prompt>,
    pub best_of: Option<u32>,
    /// Repeat the prompt in the completion.
    pub echo: Option<bool>,
    pub frequency_penalty: Option<f64>,
    pub logit_bias: Option<HashMap<String, Number>>,
    /// The number of most likely tokens to return log probabilities for.
    pub logprobs: Option<u32>,
    pub max_tokens: Option<u32>,
    pub n: Option<u32>,
    pub presence_penalty: Option<f64>,
    pub seed: Option<i64>,
    pub stop: Option<Stop>,
    pub stream: Option<bool>,
    pub stream_options: Option<StreamOptions>,
    /// Text after the completion, for fill-in-the-middle.
    pub suffix: Option<String>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub user: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Endpoint for CompletionRequest {
    const PATH: &'static str = "/completions";
    type Response = Completion;

    fn model_mut(&mut self) -> &mut String {
        &mut self.model
    }
}

impl Streamed for CompletionRequest {
    type Chunk = Completion;

    fn stream_mut(&mut self) -> &mut Option<bool> {
        &mut self.stream
    }
    fn stream_options_mut(&mut self) -> &mut Option<StreamOptions> {
        &mut self.stream_options
    }
    fn into_chunk(response: Completion) -> Completion {
        response
    }

    fn accumulate(response: &mut Option<Completion>, chunk: Completion) {
        let Some(whole) = response else {
            *response = Some(chunk);
            return;
        };
        if whole.id.is_empty() {
            whole.id = chunk.id;
        }
        if whole.model.is_empty() {
            whole.model = chunk.model;
        }
        if chunk.usage.is_some() {
            whole.usage = chunk.usage;
        }
        whole.system_fingerprint = chunk.system_fingerprint.or(whole.system_fingerprint.take());
        crate::merge_extra(&mut whole.extra, chunk.extra);
        for piece in chunk.choices {
            let Some(at) = whole.choices.iter().position(|c| c.index == piece.index) else {
                whole.choices.push(piece);
                continue;
            };
            let choice = &mut whole.choices[at];
            choice.text.push_str(&piece.text);
            choice.finish_reason = piece.finish_reason.or(choice.finish_reason.take());
            crate::merge_extra(&mut choice.extra, piece.extra);
            if let Some(more) = piece.logprobs {
                let logprobs = choice.logprobs.get_or_insert_default();
                crate::extend(&mut logprobs.tokens, more.tokens);
                crate::extend(&mut logprobs.token_logprobs, more.token_logprobs);
                crate::extend(&mut logprobs.top_logprobs, more.top_logprobs);
                crate::extend(&mut logprobs.text_offset, more.text_offset);
            }
        }
        whole.choices.sort_by_key(|c| c.index);
    }
}

/// The prompt: text, token IDs, or a batch of either.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Prompt {
    Text(String),
    Texts(Vec<String>),
    Tokens(Vec<u32>),
    TokenBatches(Vec<Vec<u32>>),
}

/// A text completion, or one event of a streamed text completion.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Completion {
    #[serde(default)]
    pub id: String,
    #[serde(default = "text_completion")]
    pub object: String,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub choices: Vec<CompletionChoice>,
    pub usage: Option<Usage>,
    pub system_fingerprint: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Reported for Completion {
    fn id(&self) -> &str {
        &self.id
    }
    fn model_mut(&mut self) -> &mut String {
        &mut self.model
    }
    fn usage_mut(&mut self) -> &mut Option<Usage> {
        &mut self.usage
    }
    fn has_choices(&self) -> bool {
        !self.choices.is_empty()
    }
    fn finish_reasons(&self) -> impl Iterator<Item = (u32, &FinishReason)> {
        (self.choices.iter()).filter_map(|choice| Some((choice.index, choice.finish_reason.as_ref()?)))
    }
    fn contents(&self) -> impl Iterator<Item = Option<&str>> {
        (self.choices.iter()).map(|choice| Some(choice.text.as_str()))
    }
}

/// One generated text.
#[skip_serializing_none]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletionChoice {
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub text: String,
    pub finish_reason: Option<FinishReason>,
    pub logprobs: Option<CompletionLogprobs>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Log probabilities of the generated tokens.
#[skip_serializing_none]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CompletionLogprobs {
    pub tokens: Option<Vec<String>>,
    pub token_logprobs: Option<Vec<Option<f64>>>,
    pub top_logprobs: Option<Vec<Option<HashMap<String, f64>>>>,
    pub text_offset: Option<Vec<u32>>,
    #[serde(flatten)]
    pub extra: Extra,
}

fn text_completion() -> String {
    "text_completion".into()
}
