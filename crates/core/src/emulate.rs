//! What a provider lacks, emulated, so consumers get the whole API.
//!
//! [`plan`] adapts a request to a provider's [`Capabilities`]. It rewrites what can be
//! said differently without changing the meaning, leaves out hints that the provider
//! lacks and reports them, and plans emulations: streams from whole answers and the
//! other way round, several choices from several requests, stop sequences, single
//! tool calls, and the deprecated functions through tools. What it cannot emulate
//! without wrong answers, it refuses.

use std::collections::HashMap;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_core::Stream;
use slopfarm_downstream::{Answer, Deliver};
use slopfarm_types::{
    ChatCompletion, ChatCompletionChunk, ChatRequest, ChunkChoice, Completion, CompletionChoice, CompletionRequest,
    Content, Delta, Extra, FinishReason, FunctionCallChoice, NamedToolChoice, ReasoningEffort, Reported,
    ResponseFormat, Role, Stop, Streamed, Tool, ToolCall, ToolChoice, ToolChoiceMode, Usage, Value,
};
use slopfarm_upstream::{Capabilities, Chunks, Feature, Normalize, Wire};

use crate::gateway::Serve;
use crate::trace::Settings;

/// A request that the gateway can adapt to providers: chat and text completions.
pub(crate) trait Emulate:
    Wire + Sync + Streamed<Response: Whole, Chunk: Piece + Normalize> + Deliver<Answer = Answer<Self>>
{
    /// Rewrites the request for the provider as far as possible, and notes in the plan
    /// what the answer needs.
    fn adapt(&mut self, capabilities: &Capabilities, plan: &mut Plan);

    /// How many choices the consumer asked for.
    fn choices(&self) -> u32;

    /// The seed: each copy that stands in for one of several choices gets its own.
    fn seed_mut(&mut self) -> &mut Option<i64>;

    /// What the request asks of the model, for its trace.
    fn settings(&self) -> Settings;

    /// The request as a chat, for what only chats have, such as web search, images and
    /// reasoning efforts.
    fn chat(&mut self) -> Option<&mut ChatRequest>;
}

/// How providers spell reasoning settings besides `reasoning_effort`: OpenRouter,
/// Anthropic-style providers and Qwen.
const REASONING: [&str; 4] = ["reasoning", "thinking", "enable_thinking", "thinking_budget"];

/// Takes out the consumer's reasoning settings, for a routing model that sends its own:
/// `None` if there were none, else the effort they name, if any: the `reasoning_effort`,
/// OpenRouter's `reasoning.effort`, or `none` if they turn reasoning off.
pub(crate) fn take_reasoning(chat: &mut ChatRequest) -> Option<Option<ReasoningEffort>> {
    let spelled = REASONING.map(|name| chat.extra.remove(name));
    let [reasoning, thinking, enable_thinking, _] = &spelled;
    let off = reasoning.as_ref().is_some_and(|r| r["enabled"] == false)
        || thinking.as_ref().is_some_and(|t| t["type"] == "disabled")
        || *enable_thinking == Some(Value::Bool(false));
    let effort = (chat.reasoning_effort.take())
        .or_else(|| reasoning.as_ref()?["effort"].as_str().map(ReasoningEffort::from))
        .or(off.then_some(ReasoningEffort::None));
    (effort.is_some() || spelled.iter().any(Option::is_some)).then_some(effort)
}

/// How the gateway serves a request with a provider.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// Hints the provider lacks, left out of the request.
    pub ignored: Vec<Feature>,
    mode: Mode,
    /// Requests that stand in for one request with this many choices; 1 for none.
    pub copies: u32,
    /// Stop sequences that the gateway applies.
    stops: Vec<String>,
    /// Keep only the first tool call, for `parallel_tool_calls: false`.
    single_tool_call: bool,
    /// Answer with the deprecated `function_call` instead of tool calls.
    functions: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    /// The provider answers the way the consumer asked.
    #[default]
    Direct,
    /// The provider answers in one piece; the gateway streams it.
    Chunked,
    /// The provider streams; the gateway assembles the whole answer.
    Assembled,
}

impl Plan {
    /// Whether the provider streams its answer.
    pub(crate) fn upstream_streams(&self, stream: bool) -> bool {
        match self.mode {
            Mode::Direct => stream,
            Mode::Chunked => false,
            Mode::Assembled => true,
        }
    }

    /// Whether the answer needs fixing after the provider sent it.
    pub(crate) fn fixes_answers(&self) -> bool {
        !self.stops.is_empty() || self.single_tool_call || self.functions
    }
}

/// Whether the gateway fetches the images of a request by URL and sends them inline: for
/// a target that takes images, but not by URL.
pub(crate) fn fetches_images(capabilities: &Capabilities) -> bool {
    capabilities.supports(Feature::Images) && !capabilities.supports(Feature::RemoteImages)
}

/// Adapts a request to a provider. Returns the adapted request, or `None` if the
/// provider takes the request as it is, and the plan; or the feature that the provider
/// lacks and the gateway cannot emulate.
pub(crate) fn plan<E: Emulate>(
    request: &E,
    capabilities: &Capabilities,
    stream: bool,
) -> Result<(Option<E>, Plan), Feature> {
    let mut capabilities = capabilities.clone();
    if fetches_images(&capabilities) {
        capabilities.add([Feature::RemoteImages]);
    }
    let capabilities = &capabilities;
    let mut plan = Plan {
        copies: 1,
        ..Plan::default()
    };
    let used = request.features_when(stream);
    if capabilities.first_missing(used.iter().copied()).is_none() {
        return Ok((None, plan));
    }
    let lacks = |feature| !capabilities.supports(feature);
    let structured = used.contains(&Feature::StructuredStreaming) && lacks(Feature::StructuredStreaming);
    // The gateway streams a whole answer, or assembles a stream, where the provider can
    // answer the other way; what it cannot answer is refused below.
    if stream && (lacks(Feature::Streaming) || structured) && !lacks(Feature::WholeAnswers) {
        plan.mode = Mode::Chunked;
    }
    if !stream && lacks(Feature::WholeAnswers) && !lacks(Feature::Streaming) {
        plan.mode = Mode::Assembled;
    }
    let mut adapted = request.clone();
    adapted.adapt(capabilities, &mut plan);
    let upstream_streams = plan.upstream_streams(stream);
    // Usage at the end of a stream is lost only where the provider streams: a whole answer
    // has its usage.
    let usage = adapted.stream_options_mut().take_if(|_| lacks(Feature::StreamUsage));
    if usage.and_then(|o| o.include_usage) == Some(true) && upstream_streams {
        plan.ignored.push(Feature::StreamUsage);
    }
    match capabilities.first_missing(adapted.features_when(upstream_streams)) {
        Some(feature) => Err(feature),
        None => Ok((Some(adapted), plan)),
    }
}

/// Keeps the targets that can serve a request, with what the gateway emulates, planning
/// once for each set of capabilities. If none can, returns the feature that the last
/// lacks.
pub(crate) fn retain_serving<T, E: Serve>(
    targets: &mut Vec<T>,
    capabilities: impl Fn(&T) -> Capabilities,
    request: &E,
    stream: bool,
) -> Result<(), Feature> {
    let mut planned = HashMap::new();
    let mut lacking = None;
    targets.retain(|target| {
        let missing = *(planned.entry(capabilities(target))).or_insert_with_key(|c| request.missing(c, stream));
        lacking = missing.or(lacking);
        missing.is_none()
    });
    match lacking {
        Some(feature) if targets.is_empty() => Err(feature),
        _ => Ok(()),
    }
}

/// Leaves out a hint that the request uses and the provider lacks.
fn drop_hint<R: Wire>(
    request: &mut R,
    capabilities: &Capabilities,
    plan: &mut Plan,
    feature: Feature,
    clear: fn(&mut R),
) {
    if !capabilities.supports(feature) && request.features().contains(&feature) {
        clear(request);
        plan.ignored.push(feature);
    }
}

fn stop_list(stop: Option<Stop>) -> Vec<String> {
    match stop {
        Some(Stop::One(stop)) => vec![stop],
        Some(Stop::Many(stops)) => stops,
        None => Vec::new(),
    }
    .into_iter()
    .filter(|stop| !stop.is_empty())
    .collect()
}

impl Emulate for ChatRequest {
    fn choices(&self) -> u32 {
        self.n.unwrap_or(1).max(1)
    }

    fn seed_mut(&mut self) -> &mut Option<i64> {
        &mut self.seed
    }

    fn settings(&self) -> Settings {
        Settings {
            max_tokens: self.max_completion_tokens.or(self.max_tokens),
            temperature: self.temperature,
            top_p: self.top_p,
            frequency_penalty: self.frequency_penalty,
            presence_penalty: self.presence_penalty,
            stop: stop_list(self.stop.clone()),
            seed: self.seed,
            effort: (self.reasoning_effort.as_ref().map(ToString::to_string))
                .or_else(|| Some(self.extra.get("reasoning")?["effort"].as_str()?.to_owned())),
            output: match self.response_format {
                Some(ResponseFormat::Text { .. }) => Some("text"),
                Some(ResponseFormat::JsonObject { .. } | ResponseFormat::JsonSchema { .. }) => Some("json"),
                _ => None,
            },
            service_tier: self.service_tier.as_ref().map(ToString::to_string),
        }
    }

    fn chat(&mut self) -> Option<&mut ChatRequest> {
        Some(self)
    }

    fn adapt(&mut self, capabilities: &Capabilities, plan: &mut Plan) {
        use Feature::*;
        let lacks = |feature| !capabilities.supports(feature);
        if lacks(MultipleChoices) && self.n.is_some_and(|n| n > 1) {
            plan.copies = self.n.take().unwrap_or(1);
        }
        if lacks(Stop) {
            plan.stops = stop_list(self.stop.take());
        }
        if lacks(ParallelToolCalls) {
            plan.single_tool_call = self.parallel_tool_calls.take() == Some(false);
        }
        if lacks(Functions) && self.features().contains(&Functions) {
            // Answers call functions again only where the request offers them.
            plan.functions = self.functions.is_some() || self.function_call.is_some();
            functions_to_tools(self);
        }
        if lacks(AllowedTools) {
            allow_tools(self);
        }
        if lacks(Feature::ToolChoice) {
            drop_tool_choice(self);
        }
        if lacks(JsonObject) && matches!(self.response_format, Some(ResponseFormat::JsonObject { .. })) {
            // Any object satisfies this schema, which is what JSON mode promises.
            let schema = slopfarm_types::JsonSchema {
                name: "json_object".into(),
                schema: Some(serde_json::json!({"type": "object"})),
                ..slopfarm_types::JsonSchema::default()
            };
            self.response_format = Some(ResponseFormat::JsonSchema {
                json_schema: schema,
                extra: Extra::new(),
            });
        }
        if lacks(MaxCompletionTokens)
            && let Some(max) = self.max_completion_tokens.take()
        {
            self.max_tokens = Some(self.max_tokens.map_or(max, |m| m.min(max)));
        }
        if lacks(MaxTokens)
            && let Some(max) = self.max_tokens.take()
        {
            self.max_completion_tokens = Some(self.max_completion_tokens.map_or(max, |m| m.min(max)));
        }
        // Before text parts are flattened, which keeps parts with a breakpoint.
        drop_hint(self, capabilities, plan, PromptCaching, without_prompt_caching);
        for message in &mut self.messages {
            if lacks(DeveloperRole) && message.role == Role::Developer {
                message.role = Role::System;
            }
            if lacks(ContentParts) {
                message.flatten_text();
            }
        }

        let mut hint = |feature, clear| drop_hint(self, capabilities, plan, feature, clear);
        hint(Seed, |s| s.seed = None);
        hint(Penalties, |s| (s.frequency_penalty, s.presence_penalty) = (None, None));
        hint(Sampling, |s| (s.temperature, s.top_p) = (None, None));
        hint(ReasoningEffort, |s| s.reasoning_effort = None);
        hint(Verbosity, |s| s.verbosity = None);
        hint(ServiceTier, |s| s.service_tier = None);
        // Predicted output only makes answers faster.
        hint(Prediction, |s| s.prediction = None);
        hint(EndUserIds, |s| (s.user, s.safety_identifier) = (None, None));
        hint(Metadata, |s| s.metadata = None);
        hint(MessageNames, |s| s.messages.iter_mut().for_each(|m| m.name = None));
    }
}

/// Replaces `allowed_tools` by the tools it allows and its mode.
fn allow_tools(request: &mut ChatRequest) {
    match request.tool_choice.take() {
        Some(ToolChoice::Named(NamedToolChoice::AllowedTools { allowed_tools, .. })) => {
            // Each names a tool under its kind, as `{"type": "custom", "custom": {"name"}}`.
            let allowed: Vec<&str> = (allowed_tools.tools.iter())
                .filter_map(|t| t[t["type"].as_str()?]["name"].as_str())
                .collect();
            if let Some(tools) = &mut request.tools {
                tools.retain(|tool| tool.name().is_some_and(|name| allowed.contains(&name)));
            }
            request.tool_choice = Some(ToolChoice::Mode(allowed_tools.mode));
        }
        other => request.tool_choice = other,
    }
}

/// Replaces a tool choice that does not force a call: `auto` is the default, and
/// `none` is no tools.
fn drop_tool_choice(request: &mut ChatRequest) {
    match request.tool_choice.take() {
        Some(ToolChoice::Mode(ToolChoiceMode::None)) => request.tools = None,
        Some(ToolChoice::Mode(ToolChoiceMode::Auto)) | None => {}
        forced => request.tool_choice = forced,
    }
}

/// Turns the deprecated functions into tools: definitions, choice, calls and results.
fn functions_to_tools(request: &mut ChatRequest) {
    if let Some(functions) = request.functions.take() {
        request
            .tools
            .get_or_insert_default()
            .extend(functions.into_iter().map(Tool::function));
    }
    if let Some(choice) = request.function_call.take() {
        request.tool_choice = Some(match choice {
            FunctionCallChoice::Mode(mode) => ToolChoice::Mode(mode),
            FunctionCallChoice::Named(function) => ToolChoice::Named(NamedToolChoice::Function {
                function,
                extra: Extra::new(),
            }),
        });
    }
    let mut last_call = None;
    for (position, message) in request.messages.iter_mut().enumerate() {
        if let Some(function) = message.function_call.take() {
            let id = format!("call_function_{position}");
            message.tool_calls = Some(vec![ToolCall::Function {
                id: id.clone(),
                function,
                extra: Extra::new(),
            }]);
            last_call = Some(id);
        }
        if message.role == Role::Function {
            message.role = Role::Tool;
            message.tool_call_id = last_call.clone();
        }
    }
}

fn without_prompt_caching(request: &mut ChatRequest) {
    request.prompt_cache_key = None;
    request.prompt_cache_retention = None;
    request.prompt_cache_options = None;
    for message in &mut request.messages {
        if let Some(Content::Parts(parts)) = &mut message.content {
            for part in parts {
                part.take_prompt_cache_breakpoint();
            }
        }
    }
}

impl Emulate for CompletionRequest {
    fn choices(&self) -> u32 {
        self.n.unwrap_or(1).max(1)
    }

    fn seed_mut(&mut self) -> &mut Option<i64> {
        &mut self.seed
    }

    fn settings(&self) -> Settings {
        Settings {
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            top_p: self.top_p,
            frequency_penalty: self.frequency_penalty,
            presence_penalty: self.presence_penalty,
            stop: stop_list(self.stop.clone()),
            seed: self.seed,
            ..Settings::default()
        }
    }

    fn chat(&mut self) -> Option<&mut ChatRequest> {
        None
    }

    fn adapt(&mut self, capabilities: &Capabilities, plan: &mut Plan) {
        use Feature::*;
        let lacks = |feature| !capabilities.supports(feature);
        if lacks(MultipleChoices) && self.n.is_some_and(|n| n > 1) {
            plan.copies = self.n.take().unwrap_or(1);
        }
        if lacks(Stop) {
            plan.stops = stop_list(self.stop.take());
        }
        let mut hint = |feature, clear| drop_hint(self, capabilities, plan, feature, clear);
        hint(Seed, |s| s.seed = None);
        hint(Penalties, |s| (s.frequency_penalty, s.presence_penalty) = (None, None));
        hint(Sampling, |s| (s.temperature, s.top_p) = (None, None));
        hint(EndUserIds, |s| s.user = None);
    }
}

/// An answer or chunk whose choices the gateway can change.
pub(crate) trait Fix: Reported + Sized {
    /// Visits each choice's text and finish reason.
    fn texts(&mut self, visit: &mut dyn FnMut(u32, &mut String, &mut Option<FinishReason>));
    /// Keeps only the first tool call of each choice.
    fn first_tool_call_only(&mut self) {}
    /// Turns tool calls into the deprecated `function_call`.
    fn as_function_call(&mut self) {}
    /// Gives all choices this index, for answers to one of several copies.
    fn reindex(&mut self, index: u32);
}

/// A whole answer, which the answers to copies of a request merge into.
pub(crate) trait Whole: Fix {
    /// Moves the choices of another answer into this one.
    fn absorb(&mut self, other: Self);
}

/// A chunk of a streamed answer, of which the gateway makes more.
pub(crate) trait Piece: Fix {
    fn set_id(&mut self, id: &str);
    /// The same object without choices and usage.
    fn empty_like(&self) -> Self;
    /// The same object with only this usage.
    fn usage_only(&self, usage: Usage) -> Self {
        let mut only = self.empty_like();
        *only.usage_mut() = Some(usage);
        only
    }
    /// Adds a choice with text.
    fn push_text(&mut self, index: u32, text: String);
}

/// Applies the plan to a whole answer.
pub(crate) fn fix_whole<T: Fix>(plan: &Plan, answer: &mut T) {
    if !plan.stops.is_empty() {
        answer.texts(&mut |_, text, finish| {
            if let Some(at) = earliest(text, &plan.stops) {
                text.truncate(at);
                *finish = Some(FinishReason::Stop);
            }
        });
    }
    if plan.single_tool_call {
        answer.first_tool_call_only();
    }
    if plan.functions {
        answer.as_function_call();
    }
}

/// Answers to several copies of a request as one answer with several choices.
pub(crate) fn merge<T: Whole>(answers: Vec<T>) -> Option<T> {
    let mut answers = answers.into_iter().zip(0..);
    let (mut merged, _) = answers.next()?;
    merged.reindex(0);
    for (mut answer, index) in answers {
        answer.reindex(index);
        if let Some(usage) = answer.usage_mut().take() {
            add_usage(merged.usage_mut().get_or_insert_default(), &usage);
        }
        merged.absorb(answer);
    }
    Some(merged)
}

fn add_usage(into: &mut Usage, more: &Usage) {
    let add = |a: &mut Option<u64>, b: Option<u64>| {
        if let Some(b) = b {
            *a = Some(a.unwrap_or(0) + b);
        }
    };
    into.prompt_tokens += more.prompt_tokens;
    into.completion_tokens += more.completion_tokens;
    into.total_tokens += more.total_tokens;
    if let Some(details) = &more.prompt_tokens_details {
        let into = into.prompt_tokens_details.get_or_insert_default();
        add(&mut into.cached_tokens, details.cached_tokens);
        add(&mut into.cache_write_tokens, details.cache_write_tokens);
        add(&mut into.audio_tokens, details.audio_tokens);
        add(&mut into.image_tokens, details.image_tokens);
        add(&mut into.text_tokens, details.text_tokens);
    }
    if let Some(details) = &more.completion_tokens_details {
        let into = into.completion_tokens_details.get_or_insert_default();
        add(&mut into.reasoning_tokens, details.reasoning_tokens);
        add(&mut into.audio_tokens, details.audio_tokens);
        add(&mut into.accepted_prediction_tokens, details.accepted_prediction_tokens);
        add(&mut into.rejected_prediction_tokens, details.rejected_prediction_tokens);
        add(&mut into.text_tokens, details.text_tokens);
    }
    if let Some(cost) = more.cost {
        *into.cost.get_or_insert(0.0) += cost;
    }
}

/// Where the first stop sequence in the text begins.
fn earliest(text: &str, stops: &[String]) -> Option<usize> {
    stops.iter().filter_map(|stop| text.find(stop.as_str())).min()
}

/// How much of the end of the text could be the start of a stop sequence.
fn held_back(text: &str, stops: &[String]) -> usize {
    stops
        .iter()
        .flat_map(|stop| (1..stop.len()).filter(move |&n| stop.is_char_boundary(n) && text.ends_with(&stop[..n])))
        .max()
        .unwrap_or(0)
}

/// Stop sequences in a stream, which may span chunks.
#[derive(Debug, Default)]
struct Stops {
    stops: Vec<String>,
    /// By choice: the text held back, and whether the choice stopped.
    choices: HashMap<u32, (String, bool)>,
}

impl Stops {
    /// Passes on the text of a piece up to a stop sequence, and holds back what could
    /// be the start of one.
    fn feed(&mut self, index: u32, text: &mut String, finish: &mut Option<FinishReason>) {
        let (held, stopped) = self.choices.entry(index).or_default();
        if *stopped {
            text.clear();
            *finish = None;
            return;
        }
        let mut all = std::mem::take(held);
        all.push_str(text);
        if let Some(at) = earliest(&all, &self.stops) {
            all.truncate(at);
            *text = all;
            *finish = Some(FinishReason::Stop);
            *stopped = true;
            return;
        }
        if finish.is_none() {
            let keep = held_back(&all, &self.stops);
            *held = all.split_off(all.len() - keep);
        }
        *text = all;
    }

    fn stopped(&self, choices: u32) -> bool {
        (0..choices).all(|index| self.choices.get(&index).is_some_and(|(_, stopped)| *stopped))
    }

    /// The text still held back, by choice.
    fn drain(&mut self) -> Vec<(u32, String)> {
        let mut held: Vec<_> = self
            .choices
            .iter_mut()
            .filter(|(_, (held, _))| !held.is_empty())
            .map(|(i, (held, _))| (*i, std::mem::take(held)))
            .collect();
        held.sort();
        held
    }
}

/// Applies a plan to a stream of chunks.
pub(crate) struct Fixed<T> {
    chunks: Chunks<T>,
    plan: Plan,
    stops: Stops,
    /// Choices the answer has.
    choices: u32,
    /// All choices stopped; read on only for the usage.
    draining: bool,
    /// The provider still sends usage, which the consumer or the journal wants.
    wants_usage: bool,
    template: Option<T>,
    done: bool,
}

impl<T: Piece> Fixed<T> {
    pub(crate) fn new(chunks: Chunks<T>, mut plan: Plan, choices: u32, wants_usage: bool) -> Self {
        let stops = Stops {
            stops: std::mem::take(&mut plan.stops),
            ..Stops::default()
        };
        Self {
            chunks,
            plan,
            stops,
            choices,
            draining: false,
            wants_usage,
            template: None,
            done: false,
        }
    }
}

impl<T: Piece + Unpin> Stream for Fixed<T> {
    type Item = Result<T, slopfarm_upstream::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if this.done {
                return Poll::Ready(None);
            }
            let mut chunk = match std::task::ready!(this.chunks.as_mut().poll_next(cx)) {
                Some(Ok(chunk)) => chunk,
                Some(Err(error)) => {
                    this.done = true;
                    return Poll::Ready(Some(Err(error)));
                }
                None => {
                    this.done = true;
                    // A provider that ended without finishing a choice leaves held-back text.
                    let held = this.stops.drain();
                    return Poll::Ready(match (&this.template, held.is_empty()) {
                        (Some(template), false) => {
                            let mut rest = template.empty_like();
                            for (index, text) in held {
                                rest.push_text(index, text);
                            }
                            Some(Ok(rest))
                        }
                        _ => None,
                    });
                }
            };
            if this.template.is_none() {
                this.template = Some(chunk.empty_like());
            }
            if this.draining {
                if let Some(usage) = chunk.usage_mut().take() {
                    return Poll::Ready(Some(Ok(chunk.usage_only(usage))));
                }
                continue;
            }
            fix_chunk(&this.plan, &mut this.stops, &mut chunk);
            if !this.stops.stops.is_empty() && this.stops.stopped(this.choices) {
                // Every choice stopped: end the stream, or read on for the usage.
                if this.wants_usage {
                    this.draining = true;
                } else {
                    this.done = true;
                }
            }
            return Poll::Ready(Some(Ok(chunk)));
        }
    }
}

fn fix_chunk<T: Fix>(plan: &Plan, stops: &mut Stops, chunk: &mut T) {
    if !stops.stops.is_empty() {
        chunk.texts(&mut |index, text, finish| stops.feed(index, text, finish));
    }
    if plan.single_tool_call {
        chunk.first_tool_call_only();
    }
    if plan.functions {
        chunk.as_function_call();
    }
}

/// Several streams as one, each stream's choices under its own index, with the usage
/// of all streams added up in a final chunk.
pub(crate) struct FanIn<T> {
    streams: Vec<Option<Chunks<T>>>,
    next: usize,
    id: Option<String>,
    usage: Option<Usage>,
    template: Option<T>,
    /// The error of a copy, once the usage of the others went out.
    failed: Option<slopfarm_upstream::Error>,
}

impl<T: Piece> FanIn<T> {
    pub(crate) fn new(streams: Vec<Chunks<T>>) -> Self {
        Self {
            streams: streams.into_iter().map(Some).collect(),
            next: 0,
            id: None,
            usage: None,
            template: None,
            failed: None,
        }
    }

    /// A chunk with the usage of the copies, once.
    fn total(&mut self) -> Option<T> {
        let mut total = self.template.as_ref()?.usage_only(self.usage.take()?);
        if let Some(id) = &self.id {
            total.set_id(id);
        }
        Some(total)
    }
}

impl<T: Piece + Unpin> Stream for FanIn<T> {
    type Item = Result<T, slopfarm_upstream::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(error) = this.failed.take() {
            return Poll::Ready(Some(Err(error)));
        }
        let count = this.streams.len();
        let mut pending = false;
        for step in 0..count {
            let index = (this.next + step) % count;
            let Some(stream) = &mut this.streams[index] else {
                continue;
            };
            loop {
                match stream.as_mut().poll_next(cx) {
                    Poll::Ready(Some(Ok(mut chunk))) => {
                        if this.template.is_none() {
                            this.template = Some(chunk.empty_like());
                        }
                        if let Some(usage) = chunk.usage_mut().take() {
                            add_usage(this.usage.get_or_insert_default(), &usage);
                        }
                        if !chunk.has_choices() {
                            continue;
                        }
                        chunk.reindex(index as u32);
                        match &this.id {
                            Some(id) => chunk.set_id(id),
                            None => this.id = Some(chunk.id().to_owned()),
                        }
                        // Take turns, so no copy starves the others.
                        this.next = (index + 1) % count;
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    Poll::Ready(Some(Err(error))) => {
                        // The copies that answered are paid for: their usage goes first.
                        this.streams.clear();
                        return Poll::Ready(Some(match this.total() {
                            Some(total) => {
                                this.failed = Some(error);
                                Ok(total)
                            }
                            None => Err(error),
                        }));
                    }
                    Poll::Ready(None) => {
                        this.streams[index] = None;
                        break;
                    }
                    Poll::Pending => {
                        pending = true;
                        break;
                    }
                }
            }
        }
        if pending {
            return Poll::Pending;
        }
        // Every copy ended.
        Poll::Ready(this.total().map(Ok))
    }
}

impl Fix for ChatCompletionChunk {
    fn texts(&mut self, visit: &mut dyn FnMut(u32, &mut String, &mut Option<FinishReason>)) {
        for choice in &mut self.choices {
            let had = choice.delta.content.is_some();
            let text = choice.delta.content.get_or_insert_default();
            visit(choice.index, text, &mut choice.finish_reason);
            if !had && text.is_empty() {
                choice.delta.content = None;
            }
        }
    }

    fn first_tool_call_only(&mut self) {
        for choice in &mut self.choices {
            if let Some(calls) = &mut choice.delta.tool_calls {
                calls.retain(|call| call.index.unwrap_or(0) == 0);
                if calls.is_empty() {
                    choice.delta.tool_calls = None;
                }
            }
        }
    }

    fn as_function_call(&mut self) {
        for choice in &mut self.choices {
            if let Some(calls) = choice.delta.tool_calls.take() {
                let first = calls.into_iter().find(|call| call.index.unwrap_or(0) == 0);
                choice.delta.function_call = first.and_then(|call| call.function);
            }
            if choice.finish_reason == Some(FinishReason::ToolCalls) {
                choice.finish_reason = Some(FinishReason::FunctionCall);
            }
        }
    }

    fn reindex(&mut self, index: u32) {
        self.choices.iter_mut().for_each(|choice| choice.index = index);
    }
}

impl Piece for ChatCompletionChunk {
    fn set_id(&mut self, id: &str) {
        id.clone_into(&mut self.id);
    }

    fn empty_like(&self) -> Self {
        Self {
            id: self.id.clone(),
            object: self.object.clone(),
            created: self.created,
            model: self.model.clone(),
            choices: Vec::new(),
            usage: None,
            system_fingerprint: self.system_fingerprint.clone(),
            service_tier: self.service_tier.clone(),
            moderation: None,
            obfuscation: None,
            extra: Extra::new(),
        }
    }

    fn push_text(&mut self, index: u32, text: String) {
        self.choices.push(ChunkChoice {
            index,
            delta: Delta {
                content: Some(text),
                ..Delta::default()
            },
            finish_reason: None,
            logprobs: None,
            extra: Extra::new(),
        });
    }
}

impl Fix for ChatCompletion {
    fn texts(&mut self, visit: &mut dyn FnMut(u32, &mut String, &mut Option<FinishReason>)) {
        for choice in &mut self.choices {
            if let Some(Content::Text(text)) = &mut choice.message.content {
                visit(choice.index, text, &mut choice.finish_reason);
            }
        }
    }

    fn first_tool_call_only(&mut self) {
        for choice in &mut self.choices {
            if let Some(calls) = &mut choice.message.tool_calls {
                calls.truncate(1);
            }
        }
    }

    fn as_function_call(&mut self) {
        for choice in &mut self.choices {
            let message = &mut choice.message;
            if let Some(calls) = message.tool_calls.take() {
                message.function_call = calls.into_iter().find_map(|call| match call {
                    ToolCall::Function { function, .. } => Some(function),
                    _ => None,
                });
            }
            if choice.finish_reason == Some(FinishReason::ToolCalls) {
                choice.finish_reason = Some(FinishReason::FunctionCall);
            }
        }
    }

    fn reindex(&mut self, index: u32) {
        self.choices.iter_mut().for_each(|choice| choice.index = index);
    }
}

impl Whole for ChatCompletion {
    fn absorb(&mut self, other: Self) {
        self.choices.extend(other.choices);
    }
}

impl Fix for Completion {
    fn texts(&mut self, visit: &mut dyn FnMut(u32, &mut String, &mut Option<FinishReason>)) {
        for choice in &mut self.choices {
            visit(choice.index, &mut choice.text, &mut choice.finish_reason);
        }
    }

    fn reindex(&mut self, index: u32) {
        self.choices.iter_mut().for_each(|choice| choice.index = index);
    }
}

impl Whole for Completion {
    fn absorb(&mut self, other: Self) {
        self.choices.extend(other.choices);
    }
}

impl Piece for Completion {
    fn set_id(&mut self, id: &str) {
        id.clone_into(&mut self.id);
    }

    fn empty_like(&self) -> Self {
        Self {
            id: self.id.clone(),
            object: self.object.clone(),
            created: self.created,
            model: self.model.clone(),
            choices: Vec::new(),
            usage: None,
            system_fingerprint: self.system_fingerprint.clone(),
            extra: Extra::new(),
        }
    }

    fn push_text(&mut self, index: u32, text: String) {
        self.choices.push(CompletionChoice {
            index,
            text,
            finish_reason: None,
            logprobs: None,
            extra: Extra::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn reasoning_settings_are_taken_out_in_every_spelling() {
        let request = |body: Value| -> ChatRequest {
            let mut body = body;
            body["model"] = "m".into();
            body["messages"] = json!([]);
            serde_json::from_value(body).unwrap()
        };
        let mut plain = request(json!({}));
        assert_eq!(take_reasoning(&mut plain), None);
        let mut effort = request(json!({"reasoning_effort": "high"}));
        assert_eq!(take_reasoning(&mut effort), Some(Some(ReasoningEffort::High)));
        assert_eq!(effort.reasoning_effort, None);
        let mut spelled =
            request(json!({"reasoning_effort": "low", "thinking": {"type": "enabled"}, "enable_thinking": true}));
        assert_eq!(take_reasoning(&mut spelled), Some(Some(ReasoningEffort::Low)));
        assert_eq!((&spelled.reasoning_effort, spelled.extra.len()), (&None, 0));
        for (body, effort) in [
            (
                json!({"reasoning": {"effort": "medium", "exclude": true}}),
                Some(ReasoningEffort::Medium),
            ),
            (json!({"reasoning": {"enabled": false}}), Some(ReasoningEffort::None)),
            (json!({"thinking": {"type": "disabled"}}), Some(ReasoningEffort::None)),
            (json!({"enable_thinking": false}), Some(ReasoningEffort::None)),
            (json!({"thinking": {"type": "enabled", "budget_tokens": 2048}}), None),
            (json!({"enable_thinking": true, "thinking_budget": 2048}), None),
        ] {
            let mut spelled = request(body.clone());
            assert_eq!(take_reasoning(&mut spelled), Some(effort), "{body}");
            assert!(spelled.extra.is_empty(), "{body}");
        }
    }

    #[test]
    fn allowed_tools_keep_the_tools_they_name_of_every_kind() {
        let (f, g) = (
            json!({"type": "function", "function": {"name": "f"}}),
            json!({"type": "function", "function": {"name": "g"}}),
        );
        let (c, d) = (
            json!({"type": "custom", "custom": {"name": "c"}}),
            json!({"type": "custom", "custom": {"name": "d"}}),
        );
        let mut request: ChatRequest = serde_json::from_value(json!({
            "model": "m", "messages": [], "tools": [f, g, c, d],
            "tool_choice": {"type": "allowed_tools", "allowed_tools": {"mode": "required", "tools": [f, c]}},
        }))
        .unwrap();
        allow_tools(&mut request);
        assert_eq!(serde_json::to_value(&request.tools).unwrap(), json!([f, c]));
        assert_eq!(serde_json::to_value(&request.tool_choice).unwrap(), json!("required"));
    }

    #[test]
    fn reported_usage_and_costs_add_up() {
        let usage = |cost: f64| -> Usage {
            serde_json::from_value(json!({"prompt_tokens": 5, "completion_tokens": 2, "cost": cost,
                "prompt_tokens_details": {"cached_tokens": 3, "cache_write_tokens": 1, "image_tokens": 2},
                "completion_tokens_details": {"accepted_prediction_tokens": 1, "text_tokens": 2}}))
            .unwrap()
        };
        let mut total = usage(0.25);
        add_usage(&mut total, &usage(0.5));
        assert_eq!((total.prompt_tokens, total.completion_tokens), (10, 4));
        let details = total.prompt_tokens_details.unwrap();
        assert_eq!(
            (details.cached_tokens, details.cache_write_tokens, details.image_tokens),
            (Some(6), Some(2), Some(4))
        );
        let details = total.completion_tokens_details.unwrap();
        assert_eq!(
            (details.accepted_prediction_tokens, details.text_tokens),
            (Some(2), Some(4))
        );
        assert_eq!(total.cost, Some(0.75));
    }

    fn stops(stops: &[&str]) -> Stops {
        Stops {
            stops: stops.iter().map(ToString::to_string).collect(),
            ..Stops::default()
        }
    }

    /// Feeds pieces of one choice; returns what passes and whether it stopped.
    fn run(stops: &mut Stops, pieces: &[&str]) -> (String, bool) {
        let mut out = String::new();
        let mut stopped = false;
        for piece in pieces {
            let mut text = piece.to_string();
            let mut finish = None;
            stops.feed(0, &mut text, &mut finish);
            out.push_str(&text);
            stopped |= finish == Some(FinishReason::Stop);
        }
        (out, stopped)
    }

    #[test]
    fn stop_sequences_across_pieces() {
        assert_eq!(
            run(&mut stops(&["END"]), &["one two E", "N", "D three"]),
            ("one two ".into(), true)
        );
        assert_eq!(
            run(&mut stops(&["END"]), &["one E", "Nd"]),
            ("one ENd".into(), false),
            "a near miss passes"
        );
        assert_eq!(
            run(&mut stops(&["\n\n", "STOP"]), &["a\n", "b\n", "\nc"]),
            ("a\nb".into(), true)
        );
        assert_eq!(run(&mut stops(&["ü"]), &["grüße"]), ("gr".into(), true));
        let mut s = stops(&["END"]);
        assert_eq!(run(&mut s, &["xE"]), ("x".into(), false));
        assert_eq!(s.drain(), [(0, "E".to_string())], "held back until the stream ends");
    }

    #[test]
    fn whole_answers_are_cut_at_stop_sequences() {
        let mut answer: ChatCompletion = serde_json::from_value(json!({
            "id": "a", "choices": [{"index": 0, "finish_reason": "length", "message": {"role": "assistant", "content": "one\n\ntwo"}}]
        }))
        .unwrap();
        let plan = Plan {
            stops: vec!["\n\n".into()],
            ..Plan::default()
        };
        fix_whole(&plan, &mut answer);
        assert_eq!(answer.choices[0].message.content, Some(Content::Text("one".into())));
        assert_eq!(answer.choices[0].finish_reason, Some(FinishReason::Stop));
    }

    #[test]
    fn breakpoints_go_before_text_parts_are_flattened() {
        let request: ChatRequest = serde_json::from_value(json!({"model": "m", "messages": [{"role": "user",
            "content": [{"type": "text", "text": "hi", "prompt_cache_breakpoint": {"mode": "explicit"}}]}]}))
        .unwrap();
        use Feature::*;
        let (adapted, plan) =
            super::plan(&request, &Capabilities::without([ContentParts, PromptCaching]), false).unwrap();
        assert_eq!(adapted.unwrap().messages[0].content, Some(Content::Text("hi".into())));
        assert_eq!(plan.ignored, [PromptCaching]);
    }

    /// Metadata, even empty, goes only to a provider that takes it.
    #[test]
    fn metadata_goes_only_where_it_is_taken() {
        let request: ChatRequest = serde_json::from_value(
            json!({"model": "m", "metadata": {}, "messages": [{"role": "user", "content": "hi"}]}),
        )
        .unwrap();
        let (adapted, plan) = super::plan(&request, &Capabilities::without([Feature::Metadata]), false).unwrap();
        assert_eq!(adapted.unwrap().metadata, None);
        assert_eq!(plan.ignored, [Feature::Metadata]);
    }

    /// Calls of functions in the history go to a provider without functions as tool calls,
    /// also where the request offers no functions.
    #[test]
    fn function_calls_in_the_history_become_tool_calls() {
        let request: ChatRequest = serde_json::from_value(json!({"model": "m", "messages": [
            {"role": "assistant", "content": null, "function_call": {"name": "f", "arguments": "{}"}},
            {"role": "function", "name": "f", "content": "42"},
            {"role": "user", "content": "and?"}
        ]}))
        .unwrap();
        let (adapted, plan) = super::plan(&request, &Capabilities::without([Feature::Functions]), false).unwrap();
        let adapted = serde_json::to_value(adapted.unwrap()).unwrap();
        assert_eq!(adapted["messages"][0]["tool_calls"][0]["id"], "call_function_0");
        assert_eq!(adapted["messages"][1]["role"], "tool");
        assert!(!plan.functions, "answers keep their tool calls");
    }

    #[test]
    fn plans_rewrite_drop_and_refuse() {
        let request: ChatRequest = serde_json::from_value(json!({
            "model": "m", "n": 3, "stop": "END", "seed": 1, "temperature": 0.2, "max_completion_tokens": 50,
            "parallel_tool_calls": false, "response_format": {"type": "json_object"},
            "functions": [{"name": "f", "parameters": {"type": "object"}}], "function_call": {"name": "f"},
            "messages": [
                {"role": "developer", "content": [{"type": "text", "text": "be "}, {"type": "text", "text": "brief"}], "name": "boss"},
                {"role": "assistant", "content": null, "function_call": {"name": "f", "arguments": "{}"}},
                {"role": "function", "name": "f", "content": "42"}
            ]
        }))
        .unwrap();
        use Feature::*;
        let capabilities = Capabilities::without([
            MultipleChoices,
            Stop,
            Seed,
            MaxCompletionTokens,
            ParallelToolCalls,
            JsonObject,
            Functions,
            DeveloperRole,
            ContentParts,
            MessageNames,
        ]);
        let (adapted, plan) = super::plan(&request, &capabilities, false).unwrap();
        let adapted = serde_json::to_value(adapted.unwrap()).unwrap();
        assert_eq!(
            (
                plan.copies,
                plan.stops.as_slice(),
                plan.single_tool_call,
                plan.functions
            ),
            (3, &["END".to_string()][..], true, true)
        );
        assert_eq!(plan.ignored, [Seed, MessageNames]);
        assert!(adapted.get("n").is_none() && adapted.get("stop").is_none() && adapted.get("seed").is_none());
        assert_eq!(adapted["temperature"], 0.2, "supported hints stay");
        assert_eq!(adapted["max_tokens"], 50);
        assert_eq!(adapted["response_format"]["type"], "json_schema");
        assert_eq!(adapted["tools"][0]["function"]["name"], "f");
        assert_eq!(adapted["tool_choice"]["function"]["name"], "f");
        assert_eq!(adapted["messages"][0], json!({"role": "system", "content": "be brief"}));
        assert_eq!(adapted["messages"][1]["tool_calls"][0]["id"], "call_function_1");
        assert_eq!(adapted["messages"][2]["role"], "tool");
        assert_eq!(adapted["messages"][2]["tool_call_id"], "call_function_1");

        let mut logprobs = request;
        logprobs.logprobs = Some(true);
        assert_eq!(
            super::plan(&logprobs, &Capabilities::without([Logprobs]), false).unwrap_err(),
            Logprobs
        );
        let plain = ChatRequest::new("m", vec![slopfarm_types::Message::user("hi")]);
        assert!(
            super::plan(&plain, &capabilities, true).unwrap().0.is_none(),
            "nothing to adapt, nothing copied"
        );
        let (_, plan) = super::plan(&plain, &Capabilities::without([Streaming]), true).unwrap();
        assert_eq!(plan.mode, Mode::Chunked);
        let (_, plan) = super::plan(&plain, &Capabilities::without([WholeAnswers]), false).unwrap();
        assert_eq!(plan.mode, Mode::Assembled);
        assert_eq!(
            super::plan(&plain, &Capabilities::without([WholeAnswers, Streaming]), false).unwrap_err(),
            WholeAnswers
        );
        let structured: ChatRequest = serde_json::from_value(json!({"model": "m",
            "messages": [{"role": "user", "content": "hi"}], "response_format": {"type": "json_object"}}))
        .unwrap();
        assert_eq!(
            super::plan(
                &structured,
                &Capabilities::without([StructuredStreaming, WholeAnswers]),
                true
            )
            .unwrap_err(),
            StructuredStreaming,
            "the provider streams, but not structured output"
        );
    }

    #[test]
    fn answers_to_copies_merge() {
        let answer = |content: &str| -> ChatCompletion {
            serde_json::from_value(
                json!({"id": content, "choices": [{"index": 0, "message": {"role": "assistant", "content": content}}],
                                         "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}),
            )
            .unwrap()
        };
        let merged = merge(vec![answer("a"), answer("b"), answer("c")]).unwrap();
        let indices: Vec<_> = merged.choices.iter().map(|c| c.index).collect();
        assert_eq!(indices, [0, 1, 2]);
        assert_eq!(merged.id, "a");
        assert_eq!(merged.usage.unwrap().total_tokens, 15);
    }
}
