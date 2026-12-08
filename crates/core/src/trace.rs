//! The trace of each request for OpenTelemetry: a span for the request, and within it a
//! span for each provider that it went to. The spans come from the global tracer
//! provider, which the application sets up; without one, they record nothing.

use opentelemetry::global::{self, BoxedSpan};
use opentelemetry::trace::{Span, SpanKind, Status, TraceContextExt, Tracer};
use opentelemetry::{Context, ContextGuard, KeyValue, Value};

use crate::journal::{Attempt, Record};

/// The spans of a request in progress.
#[derive(Debug)]
pub(crate) struct Trace {
    /// The context with the span of the request.
    request: Context,
    /// The span of the attempt in progress.
    attempt: Option<BoxedSpan>,
}

impl Trace {
    /// Starts the span of a request.
    pub(crate) fn new(record: &Record) -> Self {
        let tracer = global::tracer("slopfarm");
        let name = format!("{} {}", record.endpoint, record.model);
        let span = tracer.span_builder(name).with_kind(SpanKind::Server).start(&tracer);
        Self {
            request: Context::current_with_span(span),
            attempt: None,
        }
    }

    /// Starts the span of an attempt at a target, `<provider>/<model>`.
    pub(crate) fn attempt(&mut self, target: String) {
        let tracer = global::tracer("slopfarm");
        let span = tracer.span_builder(target).with_kind(SpanKind::Client);
        self.attempt = Some(span.start_with_context(&tracer, &self.request));
    }

    /// Ends the span of the attempt in progress with its outcome.
    pub(crate) fn close(&mut self, attempt: &Attempt) {
        let Some(mut span) = self.attempt.take() else { return };
        span.set_attributes(present([
            ("provider", Some(attempt.provider.to_string().into())),
            ("upstream_model", Some(attempt.model.clone().into())),
            ("effort", attempt.effort.clone().map(Value::from)),
            ("status", Some(i64::from(attempt.status).into())),
            ("error", attempt.error.clone().map(Value::from)),
            ("cost", attempt.cost.map(Value::from)),
            ("charged", attempt.charged.map(Value::from)),
        ]));
        // A consumer that went away says nothing about the target.
        if attempt.status >= 400 && attempt.status != 499 {
            span.set_status(Status::error(attempt.error.clone().unwrap_or_default()));
        }
        span.end();
    }

    /// Ends the span of the request with its outcome. Until the guard drops, the span is
    /// the current one, so that the request's log line carries the trace.
    pub(crate) fn end(&self, record: &Record) -> ContextGuard {
        let span = self.request.span();
        let int = |n: Option<u64>| n.map(|n| Value::I64(n as i64));
        span.set_attributes(present([
            (
                "client",
                record.client.as_deref().map(|client| client.to_owned().into()),
            ),
            ("model", Some(record.model.clone().into())),
            ("provider", Some(record.provider.to_string().into())),
            ("upstream_model", Some(record.upstream_model.clone().into())),
            ("stream", Some(record.stream.into())),
            ("status", Some(i64::from(record.status).into())),
            ("error", record.error.clone().map(Value::from)),
            ("prompt_tokens", int(record.prompt_tokens)),
            ("completion_tokens", int(record.completion_tokens)),
            ("cost", record.cost.map(Value::from)),
            ("charged", record.charged.map(Value::from)),
            ("throttled", Some(record.throttled.into())),
            ("ttft_ms", int(record.ttft.map(|ttft| ttft.as_millis() as u64))),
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
