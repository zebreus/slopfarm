//! Measuring requests while they are answered.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Instant;

use futures_core::Stream;
use slopfarm_downstream::Error;
use slopfarm_types::{Reported, Usage};

use crate::budget::Budgets;
use crate::emulate::{Piece, Upstream};

use crate::gateway::{Routed, upstream_error};
use crate::journal::{Journal, Record};
use crate::pricing::Pricing;

/// A request in progress. It completes its record when the request finishes, or
/// when it is dropped because the consumer went away.
#[derive(Debug)]
pub(crate) struct Ticket {
    journal: Journal,
    /// The budgets that the request's cost counts against.
    budgets: Arc<Budgets>,
    started: Instant,
    /// How the request counts against budgets, by the model it went to last.
    pricing: Pricing,
    /// How the routing model shows the answers of the model it went to last.
    routed: Option<Routed>,
    record: Option<Record>,
}

impl Ticket {
    pub(crate) fn new(journal: Journal, budgets: Arc<Budgets>, record: Record) -> Self {
        Self {
            journal,
            budgets,
            started: Instant::now(),
            pricing: Pricing::default(),
            routed: None,
            record: Some(record),
        }
    }

    /// Notes that the request goes to a provider, again if an earlier one failed.
    pub(crate) fn attempt(&mut self, provider: &Arc<str>, model: &str, pricing: Pricing, routed: Option<Routed>) {
        if let Some(record) = &mut self.record {
            record.provider = provider.clone();
            model.clone_into(&mut record.upstream_model);
            record.attempts += 1;
        }
        self.pricing = pricing;
        self.routed = routed;
    }

    /// Notes that the request is answered at a throttled pace.
    pub(crate) fn throttle(&mut self, throttled: bool) {
        if let Some(record) = &mut self.record {
            record.throttled = throttled;
        }
    }

    /// Notes the provider's answer, whole or each chunk: its ID and usage. Answers of the
    /// routing model name the model as every provider would, and report as their cost what
    /// they were charged, so that they look the same however the provider is paid.
    pub(crate) fn answer(&mut self, answer: &mut impl Reported) {
        if let Some(record) = &mut self.record {
            if record.response_id.is_none() && !answer.id().is_empty() {
                record.response_id = Some(answer.id().to_owned());
            }
            if record.stream && record.ttft.is_none() {
                record.ttft = Some(self.started.elapsed());
            }
        }
        if let Some(routed) = &self.routed {
            routed.name.clone_into(answer.model_mut());
        }
        if let Some(usage) = answer.usage_mut() {
            self.usage(usage);
        }
    }

    fn usage(&mut self, usage: &mut Usage) {
        let cost = self.pricing.cost(usage);
        let charged = match &self.routed {
            Some(routed) => routed.price.map(|price| price.estimate(usage)),
            None => cost,
        };
        if let Some(record) = &mut self.record {
            record.prompt_tokens = Some(usage.prompt_tokens);
            record.completion_tokens = Some(usage.completion_tokens);
            record.cached_tokens = usage.prompt_tokens_details.as_ref().and_then(|d| d.cached_tokens);
            record.reasoning_tokens = usage
                .completion_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens);
            (record.cost, record.charged) = (cost, charged);
        }
        if self.routed.is_some() {
            // Providers report costs in fields of their own, such as OpenCode Go's
            // allowance.
            usage.cost = charged;
            usage.extra.clear();
        }
    }

    pub(crate) fn finish(&mut self, result: Result<(), &Error>) {
        let Some(mut record) = self.record.take() else { return };
        record.duration = self.started.elapsed();
        (record.status, record.error) = match result {
            Ok(()) => (200, None),
            Err(error) => (error.status.as_u16(), Some(error.body.message.clone())),
        };
        let target = format!("{}/{}", record.provider, record.upstream_model);
        let finished = record.at + record.duration;
        (self.budgets).charge(&record.model, &target, finished, record.charged, record.cost);
        let ms = |d: std::time::Duration| d.as_millis() as u64;
        tracing::info!(
            client = record.client.as_deref(),
            model = record.model,
            provider = &*record.provider,
            upstream_model = record.upstream_model,
            stream = record.stream,
            status = record.status,
            error = record.error,
            prompt_tokens = record.prompt_tokens,
            completion_tokens = record.completion_tokens,
            cost = record.cost,
            charged = record.charged,
            throttled = record.throttled,
            ttft_ms = record.ttft.map(ms),
            duration_ms = ms(record.duration),
            "{} {}",
            record.endpoint,
            record.status,
        );
        self.journal.record(record);
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.record.is_some() {
            let gone = Error::new(http_499(), "cancelled", "the consumer went away");
            self.finish(Err(&gone));
        }
    }
}

/// 499 Client Closed Request, as nginx calls it.
fn http_499() -> slopfarm_downstream::StatusCode {
    slopfarm_downstream::StatusCode::from_u16(499).expect("valid status code")
}

/// Passes chunks through while it records timing and token usage. Usage leaves
/// the chunks it came in; if the consumer asked for it, it follows in one final chunk
/// without choices, as the OpenAI API promises, whatever the provider did.
pub(crate) struct Metered<T> {
    chunks: Upstream<T>,
    ticket: Ticket,
    /// Whether the consumer asked for usage.
    forward_usage: bool,
    usage: Option<Usage>,
    template: Option<T>,
    done: bool,
}

impl<T> Metered<T> {
    pub(crate) fn new(chunks: Upstream<T>, ticket: Ticket, forward_usage: bool) -> Self {
        Self {
            chunks,
            ticket,
            forward_usage,
            usage: None,
            template: None,
            done: false,
        }
    }
}

impl<T: Piece + Unpin> Stream for Metered<T> {
    type Item = Result<T, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            if this.done {
                return Poll::Ready(None);
            }
            return Poll::Ready(match ready!(this.chunks.as_mut().poll_next(cx)) {
                Some(Ok(mut chunk)) => {
                    this.ticket.answer(&mut chunk);
                    if this.template.is_none() {
                        this.template = Some(chunk.empty_like());
                    }
                    if let Some(usage) = chunk.usage_mut().take() {
                        this.usage = Some(usage);
                        if !chunk.has_choices() {
                            continue;
                        }
                    }
                    Some(Ok(chunk))
                }
                Some(Err(error)) => {
                    this.done = true;
                    let error = upstream_error(error);
                    this.ticket.finish(Err(&error));
                    Some(Err(error))
                }
                None => {
                    this.done = true;
                    this.ticket.finish(Ok(()));
                    match (this.forward_usage, this.usage.take(), &this.template) {
                        (true, Some(usage), Some(template)) => {
                            let mut last = template.empty_like();
                            *last.usage_mut() = Some(usage);
                            Some(Ok(last))
                        }
                        _ => None,
                    }
                }
            });
        }
    }
}
