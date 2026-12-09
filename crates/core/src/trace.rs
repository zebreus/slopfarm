//! The trace of each request for OpenTelemetry: a span for the request as the consumer
//! made it, and within it a span for each provider that it went to. The spans of the
//! providers are inference spans of OpenTelemetry's GenAI semantic conventions; the span of
//! the request carries no `gen_ai.*` attributes, so that tools that read the conventions
//! count each call once. Each span carries the cost that its side's budgets count. The spans
//! come from the global tracer provider, which the application sets up; without one, they
//! record nothing.

use opentelemetry::global::{self, BoxedSpan};
use opentelemetry::trace::{Span, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, ContextGuard, KeyValue, Value};

use crate::journal::{Attempt, Record};

/// The spans of a request in progress.
#[derive(Debug)]
pub(crate) struct Trace {
    /// The context with the span of the request.
    request: Context,
    /// What the endpoint does, as the conventions name it.
    operation: &'static str,
    /// The span of the attempt in progress.
    attempt: Option<BoxedSpan>,
    /// Whether the provider of the attempt in progress streams its answer.
    streams: bool,
}

impl Trace {
    /// Starts the span of a request.
    pub(crate) fn new(record: &Record) -> Self {
        let tracer = global::tracer("slopfarm");
        let name = format!("{} {}", record.endpoint, record.model);
        let span = tracer.span_builder(name).with_kind(SpanKind::Server).start(&tracer);
        Self {
            request: Context::current_with_span(span),
            operation: match &*record.endpoint {
                "/completions" => "text_completion",
                _ => "chat",
            },
            attempt: None,
            streams: false,
        }
    }

    /// Starts the span of an attempt.
    pub(crate) fn attempt(&mut self, attempt: &Attempt) {
        let tracer = global::tracer("slopfarm");
        let span = (tracer.span_builder(format!("{} {}", self.operation, attempt.model)))
            .with_kind(SpanKind::Client)
            .with_attributes(present([
                ("gen_ai.operation.name", Some(self.operation.into())),
                ("gen_ai.provider.name", Some(attempt.provider.to_string().into())),
                ("gen_ai.request.model", Some(attempt.model.clone().into())),
                (
                    "gen_ai.request.reasoning.level",
                    attempt.effort.clone().map(Value::from),
                ),
            ]));
        self.attempt = Some(span.start_with_context(&tracer, &self.request));
        self.streams = false;
    }

    /// Notes that the provider streams its answer.
    pub(crate) fn streams(&mut self) {
        if let Some(span) = &mut self.attempt {
            span.set_attribute(KeyValue::new("gen_ai.request.stream", true));
            self.streams = true;
        }
    }

    /// Notes the ID of the provider's answer and the model that it names, before a routing
    /// model renames it.
    pub(crate) fn answered(&mut self, id: &str, model: &str) {
        if let Some(span) = &mut self.attempt {
            span.set_attributes(present([
                ("gen_ai.response.id", Some(id.to_owned().into())),
                (
                    "gen_ai.response.model",
                    (!model.is_empty()).then(|| model.to_owned().into()),
                ),
            ]));
        }
    }

    /// Ends the span of the attempt in progress with its outcome: the tokens and the time to
    /// the first chunk of the answer in `record`, if it answered, and what it cost.
    pub(crate) fn close(&mut self, attempt: &Attempt, record: &Record) {
        let Some(mut span) = self.attempt.take() else { return };
        let int = |n: Option<u64>| n.map(|n| Value::I64(n as i64));
        let first_chunk = record.ttft.filter(|_| self.streams);
        span.set_attributes(present([
            ("gen_ai.usage.input_tokens", int(record.prompt_tokens)),
            ("gen_ai.usage.output_tokens", int(record.completion_tokens)),
            ("gen_ai.usage.cache_read.input_tokens", int(record.cached_tokens)),
            ("gen_ai.usage.cache_write.input_tokens", int(record.cache_write_tokens)),
            ("gen_ai.usage.reasoning.output_tokens", int(record.reasoning_tokens)),
            (
                "gen_ai.response.time_to_first_chunk",
                first_chunk.map(|ttft| ttft.as_secs_f64().into()),
            ),
            ("cost", attempt.cost.map(Value::from)),
        ]));
        // A consumer that went away says nothing about the target.
        if attempt.status >= 400 && attempt.status != 499 {
            span.set_attribute(KeyValue::new("error.type", attempt.status.to_string()));
            span.set_status(Status::error(attempt.error.clone().unwrap_or_default()));
        }
        span.end();
    }

    /// Ends the span of the request with its outcome. Until the guard drops, the span is
    /// the current one, so that the request's log line carries the trace.
    pub(crate) fn end(&self, record: &Record) -> ContextGuard {
        let span = self.request.span();
        span.set_attributes(present([
            (
                "client",
                record.client.as_deref().map(|client| client.to_owned().into()),
            ),
            ("model", Some(record.model.clone().into())),
            ("stream", Some(record.stream.into())),
            ("status", Some(i64::from(record.status).into())),
            ("error", record.error.clone().map(Value::from)),
            ("charged", record.charged.map(Value::from)),
            ("throttled", Some(record.throttled.into())),
        ]));
        // Refusals, such as of an unknown model or past a budget, are no failures of slopfarm.
        if record.status >= 500 {
            span.set_status(Status::error(record.error.clone().unwrap_or_default()));
        }
        span.end();
        self.request.clone().attach()
    }
}

/// The attributes that have a value.
fn present<const N: usize>(attributes: [(&'static str, Option<Value>); N]) -> impl Iterator<Item = KeyValue> {
    attributes
        .into_iter()
        .filter_map(|(key, value)| Some(KeyValue::new(key, value?)))
}
