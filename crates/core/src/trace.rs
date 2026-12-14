//! What OpenTelemetry learns of each request, in the terms of its GenAI semantic
//! conventions as on their main branch, with the proposals for costs (#443) and for
//! gateways (#299). To the consumer, slopfarm is a model server and a gateway; to each
//! provider that the request goes to, a client. The request has a span of kind server with
//! the gateway's attributes, and the measurements of model servers, `gen_ai.server.*`. Each
//! attempt has an inference span of kind client and the measurements of inference clients,
//! `gen_ai.client.*`, which share its attributes. A web search that slopfarm runs for the
//! model is a tool's span, measured as the conventions measure tools. A request that
//! slopfarm asks on behalf of an attempt, such as the judge's decision on its answer, has
//! no span of its own: the inference spans of its attempts go under the span of the request
//! that the attempt serves, with that consumer's attributes. Only the inference spans carry
//! tokens and costs, so that tools that read the conventions count each call once. What the conventions have no names for, such as the provider as configured and
//! the budgets, is under `slopfarm.*`. The spans come from the global tracer provider,
//! which the application sets up; without one, they record nothing.

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime};

use opentelemetry::global::{self, BoxedSpan};
use opentelemetry::trace::{Span, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Array, Context, ContextGuard, KeyValue, StringValue, Value};
use slopfarm_downstream::Error;
use slopfarm_types::{CompletionRequest, DecisionRequest, Endpoint, Reported};
use slopfarm_upstream::Dialect;

use crate::gateway::Provider;
use crate::journal::{Attempt, GONE, Record};
use crate::metrics::Metrics;
use crate::recommend::Route;

/// The spans and measurements of a request in progress.
#[derive(Debug)]
pub(crate) struct Trace {
    metrics: Metrics,
    /// The context with the span of the request.
    request: Context,
    started: Instant,
    /// What the endpoint does, as the conventions name it.
    operation: &'static str,
    /// The model as requested and the client, which every span and measurement carries.
    consumer: Vec<KeyValue>,
    /// Whether the consumer streams, so that the answer comes chunk by chunk.
    stream: bool,
    /// How long the request took to the first chunk of its answer.
    first_token: Option<Duration>,
    attempt: Option<Inference>,
}

/// What a request on behalf of another's attempt takes of the other's trace: the span of
/// the request, which its spans go under, and the consumer's attributes.
#[derive(Debug, Clone)]
pub(crate) struct Parent {
    request: Context,
    consumer: Vec<KeyValue>,
}

/// The attempt in progress.
#[derive(Debug)]
struct Inference {
    span: BoxedSpan,
    started: Instant,
    /// The attributes of its measurements.
    attributes: Vec<KeyValue>,
    /// Whether the provider streams and its chunks come as it sends them.
    streams: bool,
    /// The choices that the consumer asked for, each of which ends with a reason.
    choices: u32,
    /// Whether the answer's ID, model and tier are noted.
    answered: bool,
    /// When the latest chunk came, and how long the first took.
    latest: Option<Instant>,
    first_chunk: Option<Duration>,
    /// Why each choice stopped, by its index.
    finish_reasons: BTreeMap<u32, String>,
    /// Whether the provider reported the cost, rather than slopfarm estimating it.
    cost_reported: bool,
}

/// What a request asks of the model.
#[derive(Debug, Default)]
pub(crate) struct Settings {
    pub(crate) max_tokens: Option<u32>,
    pub(crate) temperature: Option<f64>,
    pub(crate) top_p: Option<f64>,
    pub(crate) frequency_penalty: Option<f64>,
    pub(crate) presence_penalty: Option<f64>,
    pub(crate) stop: Vec<String>,
    pub(crate) seed: Option<i64>,
    /// The reasoning effort.
    pub(crate) effort: Option<String>,
    /// The output that a response format asks for: `text` or `json`.
    pub(crate) output: Option<&'static str>,
    pub(crate) service_tier: Option<String>,
}

impl Trace {
    /// Starts the span of a request, unless it is on behalf of another's attempt.
    pub(crate) fn new(metrics: Metrics, record: &Record, parent: Option<Parent>) -> Self {
        let operation = match &*record.endpoint {
            CompletionRequest::PATH => "text_completion",
            DecisionRequest::PATH => "decision",
            _ => "chat",
        };
        let Parent { request, consumer } = parent.unwrap_or_else(|| {
            let tracer = global::tracer("slopfarm");
            let span = (tracer.span_builder(format!("{operation} {}", record.model)))
                .with_kind(SpanKind::Server)
                .start(&tracer);
            let mut consumer = vec![KeyValue::new("gen_ai.gateway.request.model", record.model.clone())];
            let client = record.client.as_ref();
            consumer.extend(client.map(|client| KeyValue::new("gen_ai.gateway.app.id", client.to_string())));
            Parent {
                request: Context::current_with_span(span),
                consumer,
            }
        });
        Self {
            metrics,
            request,
            started: Instant::now(),
            operation,
            consumer,
            stream: record.stream,
            first_token: None,
            attempt: None,
        }
    }

    /// What a request on behalf of the attempt in progress takes of the trace.
    pub(crate) fn parent(&self) -> Parent {
        Parent {
            request: self.request.clone(),
            consumer: self.consumer.clone(),
        }
    }

    /// Records a web search that slopfarm ran for the model since `started`, as a tool of
    /// the gateway's own: the provider that searched, or why none could.
    pub(crate) fn searched(&self, started: SystemTime, result: Result<&str, &Error>) {
        let mut attributes = vec![
            KeyValue::new("gen_ai.tool.name", "web_search"),
            KeyValue::new("gen_ai.tool.type", "extension"),
            match result {
                Ok(provider) => KeyValue::new("slopfarm.provider", provider.to_owned()),
                Err(error) => KeyValue::new("error.type", error.status.as_u16().to_string()),
            },
        ];
        attributes.extend(self.consumer.iter().cloned());
        let tracer = global::tracer("slopfarm");
        let mut span = (tracer.span_builder("execute_tool web_search"))
            .with_kind(SpanKind::Internal)
            .with_start_time(started)
            .with_attributes(attributes.clone())
            .start_with_context(&tracer, &self.request);
        span.set_attribute(KeyValue::new("gen_ai.operation.name", "execute_tool"));
        if let Err(error) = result {
            span.set_status(Status::error(error.body.message.clone()));
        }
        let ended = SystemTime::now();
        span.end_with_timestamp(ended);
        let took = ended.duration_since(started).unwrap_or_default();
        self.metrics.tool.record(took.as_secs_f64(), &attributes);
    }

    /// Starts the inference span of an attempt with a provider's model.
    pub(crate) fn attempt(&mut self, provider: &Provider, model: &str) {
        let mut attributes = vec![
            KeyValue::new("gen_ai.operation.name", self.operation),
            KeyValue::new("gen_ai.provider.name", provider_name(provider.dialect)),
            KeyValue::new("gen_ai.request.model", model.to_owned()),
            KeyValue::new("slopfarm.provider", provider.name.clone()),
        ];
        if let Ok(url) = url::Url::parse(provider.client.get().base_url())
            && let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default())
        {
            attributes.push(KeyValue::new(
                "server.address",
                host.trim_matches(['[', ']']).to_owned(),
            ));
            attributes.push(KeyValue::new("server.port", i64::from(port)));
        }
        attributes.extend(self.consumer.iter().cloned());
        let tracer = global::tracer("slopfarm");
        let span = (tracer.span_builder(format!("{} {model}", self.operation)))
            .with_kind(SpanKind::Client)
            .with_attributes(attributes.clone())
            .start_with_context(&tracer, &self.request);
        self.attempt = Some(Inference {
            span,
            started: Instant::now(),
            attributes,
            streams: false,
            choices: 1,
            answered: false,
            latest: None,
            first_chunk: None,
            finish_reasons: BTreeMap::new(),
            cost_reported: false,
        });
    }

    /// Notes what the attempt in progress sends the provider: the request's settings, the
    /// choices that the consumer asked for, and whether the provider streams.
    pub(crate) fn sends(&mut self, settings: Settings, choices: u32, streams: bool) {
        let Some(inference) = &mut self.attempt else { return };
        let Settings {
            max_tokens,
            temperature,
            top_p,
            frequency_penalty,
            presence_penalty,
            stop,
            seed,
            effort,
            output,
            service_tier,
        } = settings;
        inference.span.set_attributes(present([
            ("gen_ai.request.max_tokens", max_tokens.map(|n| Value::I64(n.into()))),
            ("gen_ai.request.temperature", temperature.map(Value::F64)),
            ("gen_ai.request.top_p", top_p.map(Value::F64)),
            ("gen_ai.request.frequency_penalty", frequency_penalty.map(Value::F64)),
            ("gen_ai.request.presence_penalty", presence_penalty.map(Value::F64)),
            (
                "gen_ai.request.stop_sequences",
                (!stop.is_empty()).then(|| strings(stop)),
            ),
            ("gen_ai.request.seed", seed.map(Value::I64)),
            (
                "gen_ai.request.choice.count",
                (choices != 1).then(|| Value::I64(choices.into())),
            ),
            ("gen_ai.request.reasoning.level", effort.map(Value::from)),
            ("gen_ai.request.service_tier", service_tier.map(Value::from)),
            ("gen_ai.output.type", output.map(Value::from)),
            ("gen_ai.request.stream", streams.then_some(Value::Bool(true))),
        ]));
        inference.streams = streams && self.stream;
        inference.choices = choices;
    }

    /// Notes the provider's answer, whole or each chunk, before a routing model renames its
    /// model: its ID, model and tier, why its choices stopped, and when its chunks came.
    pub(crate) fn answer(&mut self, answer: &mut impl Reported) {
        let Some(inference) = &mut self.attempt else { return };
        if !inference.answered && !answer.id().is_empty() {
            inference.answered = true;
            let id = KeyValue::new("gen_ai.response.id", answer.id().to_owned());
            inference.span.set_attribute(id);
            // As the first chunk has them, they are the same on every measurement of a
            // stream.
            let tier =
                (answer.service_tier()).map(|tier| KeyValue::new("gen_ai.response.service_tier", tier.to_string()));
            let model = answer.model_mut();
            let model = (!model.is_empty()).then(|| KeyValue::new("gen_ai.response.model", model.clone()));
            for attribute in model.into_iter().chain(tier) {
                inference.span.set_attribute(attribute.clone());
                inference.attributes.push(attribute);
            }
        }
        for (index, reason) in answer.finish_reasons() {
            inference.finish_reasons.insert(index, reason.to_string());
        }
        if !self.stream {
            return;
        }
        let now = Instant::now();
        self.first_token.get_or_insert(now - self.started);
        if inference.streams {
            match inference.latest.replace(now) {
                Some(latest) => (self.metrics.output_chunk).record((now - latest).as_secs_f64(), &inference.attributes),
                None => inference.first_chunk = Some(now - inference.started),
            }
        }
    }

    /// Notes whether the provider reported the cost of the attempt in progress, rather than
    /// slopfarm estimating it.
    pub(crate) fn cost_reported(&mut self, reported: bool) {
        if let Some(inference) = &mut self.attempt {
            inference.cost_reported = reported;
        }
    }

    /// Ends the inference span of the attempt in progress with its outcome, and measures
    /// the attempt: the tokens of its answer in `record`, if it answered, and what it cost.
    pub(crate) fn close(&mut self, attempt: &Attempt, record: &Record) {
        let Some(Inference {
            mut span,
            mut attributes,
            choices,
            first_chunk,
            mut finish_reasons,
            cost_reported,
            ..
        }) = self.attempt.take()
        else {
            return;
        };
        if attempt.status >= 400 {
            // The choices that did not end were interrupted if the consumer went away, which
            // says nothing about the target; else they failed.
            let (reason, failed) = match attempt.status {
                GONE => ("interrupted", false),
                _ => ("error", true),
            };
            for index in 0..choices {
                finish_reasons.entry(index).or_insert_with(|| reason.to_owned());
            }
            if failed {
                span.set_status(Status::error(attempt.error.clone().unwrap_or_default()));
            }
            let error = KeyValue::new("error.type", attempt.status.to_string());
            span.set_attribute(error.clone());
            attributes.push(error);
        }
        let int = |n: Option<u64>| n.map(|n| Value::I64(n as i64));
        // The parts of the input and the output count where they are not zero.
        let part = |n: Option<u64>| int(n.filter(|&n| n > 0));
        span.set_attributes(present([
            ("gen_ai.usage.input_tokens", int(record.prompt_tokens)),
            ("gen_ai.usage.output_tokens", int(record.completion_tokens)),
            ("gen_ai.usage.cache_read.input_tokens", part(record.cached_tokens)),
            ("gen_ai.usage.cache_write.input_tokens", part(record.cache_write_tokens)),
            ("gen_ai.usage.reasoning.output_tokens", part(record.reasoning_tokens)),
            (
                "gen_ai.response.finish_reasons",
                (!finish_reasons.is_empty()).then(|| strings(finish_reasons.into_values())),
            ),
            (
                "gen_ai.response.time_to_first_chunk",
                first_chunk.map(|first| first.as_secs_f64().into()),
            ),
            ("gen_ai.usage.cost.amount", attempt.cost.map(Value::from)),
        ]));
        let metrics = &self.metrics;
        if let Some(usd) = attempt.cost {
            let source = if cost_reported { "provider" } else { "local" };
            let cost = [
                KeyValue::new("gen_ai.usage.cost.currency", "USD"),
                KeyValue::new("gen_ai.usage.cost.source", source),
            ];
            span.set_attributes(cost.clone());
            metrics.cost.record(usd, &[&attributes[..], &cost].concat());
        }
        // Providers rarely tell the modality of tokens; reasoning has none.
        let modality = [&attributes[..], &[KeyValue::new("gen_ai.token.modality", "unknown")]].concat();
        let tokens = [record.prompt_tokens, record.completion_tokens];
        let parts = [record.cached_tokens, record.cache_write_tokens];
        for (counter, n) in metrics.tokens.iter().zip(tokens.into_iter().chain(parts)) {
            if let Some(n) = n.filter(|&n| n > 0) {
                counter.add(n, &modality);
            }
        }
        if let Some(n) = record.reasoning_tokens.filter(|&n| n > 0) {
            metrics.reasoning.add(n, &attributes);
        }
        for (histogram, n) in metrics.operation_tokens.iter().zip(tokens) {
            if let Some(n) = n {
                histogram.record(n, &attributes);
            }
        }
        metrics.inference.record(attempt.duration.as_secs_f64(), &attributes);
        if let Some(first) = first_chunk {
            metrics.first_chunk.record(first.as_secs_f64(), &attributes);
        }
        span.end();
    }

    /// Ends the span of the request with its outcome, and measures the request. Until the
    /// guard drops, the span is the current one, so that the request's log line carries the
    /// trace.
    pub(crate) fn end(&self, record: &Record) -> ContextGuard {
        let span = self.request.span();
        span.set_attributes(self.consumer.iter().cloned());
        span.set_attributes(present([
            ("gen_ai.gateway.name", Some("slopfarm".into())),
            ("gen_ai.gateway.streamed", Some(record.stream.into())),
            ("http.response.status_code", Some(i64::from(record.status).into())),
            ("slopfarm.charged", record.charged.map(Value::from)),
            ("slopfarm.throttled", Some(record.throttled.into())),
            ("slopfarm.route", record.route.map(|route| route.name().into())),
            (
                "slopfarm.route.grace",
                (record.route.and_then(Route::grace)).map(|left| i64::from(left).into()),
            ),
        ]));
        let error = (record.status >= 400).then(|| KeyValue::new("error.type", record.status.to_string()));
        // Refusals, such as of an unknown model or past a budget, are no failures of slopfarm.
        if record.status >= 500 {
            span.set_attributes(error.clone());
            span.set_status(Status::error(record.error.clone().unwrap_or_default()));
        }
        span.end();
        let mut attributes = vec![
            KeyValue::new("gen_ai.operation.name", self.operation),
            KeyValue::new("gen_ai.provider.name", "slopfarm"),
            KeyValue::new("gen_ai.request.model", record.model.clone()),
        ];
        let route = (record.route).map(|route| KeyValue::new("slopfarm.route", route.name()));
        attributes.extend(self.consumer.iter().cloned().chain(error).chain(route));
        self.metrics.request.record(record.duration.as_secs_f64(), &attributes);
        if let (200, Some(first)) = (record.status, self.first_token) {
            self.metrics.first_token.record(first.as_secs_f64(), &attributes);
            // The time after the first chunk, over the tokens after the first.
            if let Some(tokens) = record.completion_tokens.filter(|&n| n > 1) {
                let rest = record.duration.saturating_sub(first).as_secs_f64();
                self.metrics
                    .output_token
                    .record(rest / (tokens - 1) as f64, &attributes);
            }
        }
        self.request.clone().attach()
    }
}

/// A provider's name in the conventions: the name they know it by, if any, else its
/// dialect's. A provider of no known dialect speaks the OpenAI API, which is all that is
/// known of it.
fn provider_name(dialect: Dialect) -> String {
    match dialect {
        Dialect::Generic | Dialect::OpenAi => "openai".into(),
        Dialect::Azure => "azure.ai.openai".into(),
        Dialect::Gemini => "gcp.gemini".into(),
        Dialect::XAi => "x_ai".into(),
        dialect => dialect.to_string(),
    }
}

/// The attributes that have a value.
fn present<const N: usize>(attributes: [(&'static str, Option<Value>); N]) -> impl Iterator<Item = KeyValue> {
    attributes
        .into_iter()
        .filter_map(|(key, value)| Some(KeyValue::new(key, value?)))
}

/// A list of strings as a value.
fn strings(values: impl IntoIterator<Item = String>) -> Value {
    Value::Array(Array::String(values.into_iter().map(StringValue::from).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The conventions name some providers otherwise than their dialects.
    #[test]
    fn providers_go_by_the_conventions_names() {
        let dialects = [
            Dialect::Generic,
            Dialect::Azure,
            Dialect::Gemini,
            Dialect::XAi,
            Dialect::DeepSeek,
        ];
        let names = dialects.map(provider_name);
        assert_eq!(names, ["openai", "azure.ai.openai", "gcp.gemini", "x_ai", "deepseek"]);
        assert_eq!(provider_name(Dialect::OpenRouter), "openrouter");
    }
}
