//! Measuring requests while they are answered.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant, SystemTime};

use futures_core::Stream;
use serde::Serialize;
use slopfarm_downstream::Error;
use slopfarm_types::{CompletionTokensDetails, ErrorResponse, PromptTokensDetails, ReasoningEffort, Reported, Usage};
use slopfarm_upstream::Tape;

use crate::blobs::{self, Blob, Blobs};
use crate::budget::{self, Budgets, Layer};
use crate::cooldown::Cooldowns;
use crate::cost::Pricing;
use crate::emulate::{Piece, Upstream};
use crate::gateway::{Provider, Routed, upstream_error};
use crate::journal::{Attempt, Journal, Record, Trail};
use crate::metrics::Metrics;
use crate::quota::Watching;
use crate::trace::{Settings, Trace};

/// A request in progress. It completes its record when the request finishes, or
/// when it is dropped because the consumer went away. It keeps the bodies on both
/// sides if the journal does.
#[derive(Debug)]
pub(crate) struct Ticket {
    journal: Journal,
    /// The budgets that the request's cost counts against.
    budgets: Arc<Budgets>,
    /// The targets that failed recently, which each attempt's outcome updates.
    cooldowns: Arc<Cooldowns>,
    /// The spans and measurements of the request and of the attempt in progress.
    trace: Trace,
    started: Instant,
    /// How the request counts against budgets, by the model it went to last.
    pricing: Pricing,
    /// How the routing model shows the answers of the model it went to last.
    routed: Option<Routed>,
    /// The text of a routing model's answer so far, without its reasoning, and its
    /// reasoning, to count its usage in.
    said: String,
    reasoned: String,
    /// The blobs of encrypted reasoning that slopfarm delivered.
    blobs: Arc<Blobs>,
    /// The blobs of the answer so far: the hash of their data, and their size.
    written: Vec<(Vec<u8>, usize)>,
    record: Option<Record>,
    trail: Trail,
    /// When the attempt in progress started, and the tape that records it if bodies are
    /// kept.
    trying: Option<(Instant, Option<Tape>)>,
    /// The attempt in progress, if it goes to a plan whose windows slopfarm watches.
    watching: Option<Watching>,
}

impl Ticket {
    /// A ticket for a request; `sent` is what the consumer sent, if bodies are kept.
    pub(crate) fn new(
        journal: Journal,
        budgets: Arc<Budgets>,
        cooldowns: Arc<Cooldowns>,
        blobs: Arc<Blobs>,
        metrics: Metrics,
        record: Record,
        sent: Option<Vec<u8>>,
    ) -> Self {
        let mut trail = Trail::default();
        trail.consumer.request = sent.unwrap_or_default().into();
        Self {
            journal,
            budgets,
            cooldowns,
            trace: Trace::new(metrics, &record),
            started: Instant::now(),
            pricing: Pricing::default(),
            routed: None,
            said: String::new(),
            reasoned: String::new(),
            blobs,
            written: Vec::new(),
            record: Some(record),
            trail,
            trying: None,
            watching: None,
        }
    }

    /// Notes that the request goes to a provider, again if an earlier one failed, with the
    /// effort that a routing model sends it, and the watch of its plan's windows if it has
    /// one; the tape to record what goes over the wire on, if bodies are kept.
    pub(crate) fn attempt(
        &mut self,
        provider: &Provider,
        model: &str,
        effort: Option<&ReasoningEffort>,
        pricing: Pricing,
        routed: Option<Routed>,
        watching: Option<Watching>,
    ) -> Option<Tape> {
        let attempt = Attempt {
            provider: provider.name.clone(),
            model: model.to_owned(),
            effort: effort.map(ToString::to_string),
            status: 0,
            error: None,
            code: None,
            duration: Duration::ZERO,
            cost: None,
            charged: None,
            exchanges: Vec::new(),
            blobs: Vec::new(),
        };
        self.trace.attempt(provider, model);
        self.trail.attempts.push(attempt);
        self.pricing = pricing;
        self.routed = routed;
        self.watching = watching;
        let tape = self.journal.keeps_bodies().then(Tape::default);
        self.trying = Some((Instant::now(), tape.clone()));
        tape
    }

    /// Notes a web search that slopfarm ran for the request since `started`: the provider
    /// that searched and what the search cost where it reports it, or why none could.
    pub(crate) fn searched(&mut self, started: SystemTime, result: Result<(&Arc<str>, Option<f64>), &Error>) {
        if let (Ok((provider, cost)), Some(record)) = (result, &mut self.record) {
            (record.search_provider, record.search_cost) = (Some(provider.clone()), cost);
        }
        self.trace.searched(started, result.map(|(provider, _)| &**provider));
    }

    /// Notes what the attempt in progress sends the provider: the request's settings, the
    /// choices that the consumer asked for, and whether the provider streams.
    pub(crate) fn sends(&mut self, settings: Settings, choices: u32, streams: bool) {
        self.trace.sends(settings, choices, streams);
    }

    /// Notes that the attempt in progress failed.
    pub(crate) fn fail(&mut self, error: &Error) {
        self.close(Err(error));
    }

    /// Ends the attempt in progress, if one is: a stream when it ends, or when the consumer
    /// went away, which says nothing about the target. The record holds what the attempt
    /// answered until the request ends.
    fn close(&mut self, result: Result<(), &Error>) {
        self.watching = None;
        let hidden = self.hidden();
        let (Some((started, tape)), Some(attempt), Some(record)) =
            (self.trying.take(), self.trail.attempts.last_mut(), &self.record)
        else {
            return;
        };
        attempt.duration = started.elapsed();
        (attempt.status, attempt.error, attempt.code) = outcome(result);
        if let Some(tape) = tape {
            attempt.exchanges = tape.take();
        }
        let target = format!("{}/{}", attempt.provider, attempt.model);
        if result.is_ok() {
            // The blobs that the consumer got, which only this target reads.
            attempt.blobs = split(&self.written, hidden);
            for (hash, tokens) in &attempt.blobs {
                let blob = Blob {
                    target: target.clone(),
                    tokens: *tokens,
                };
                self.blobs.note(hash.clone(), blob);
            }
        }
        self.trace.close(attempt, record);
        self.cooldowns.note(&target, result, SystemTime::now());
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
            if record.stream
                && record.ttft.is_none()
                && let Some((started, _)) = &self.trying
            {
                record.ttft = Some(started.elapsed());
            }
        }
        self.trace.answer(answer);
        for data in answer.extras().flat_map(blobs::blobs) {
            self.written.push((blobs::hash(data), data.len()));
        }
        if let Some(routed) = &self.routed {
            routed.name.clone_into(answer.model_mut());
            let (said, reasoned) = (&mut self.said, &mut self.reasoned);
            budget::texts(answer, &mut |text, reasoning| {
                (if reasoning { &mut *reasoned } else { &mut *said }).push_str(text);
            });
        }
        if let Some(usage) = answer.usage_mut() {
            self.usage(usage);
        }
    }

    /// Shows the usage of a routing model's answer, once the consumer has all of it, in
    /// the tokens that slopfarm counts: the same unit whichever model answered.
    pub(crate) fn shown(&self, usage: &mut Usage) {
        if let Some(routed) = &self.routed {
            in_own_tokens(usage, routed.tokens, &self.reasoned, &self.said, self.hidden());
        }
    }

    /// The reasoning tokens that the blobs of the answer hold: those that the provider
    /// reported, or about as many as their size.
    fn hidden(&self) -> u64 {
        let reported = self.record.as_ref().and_then(|record| record.reasoning_tokens);
        match reported {
            _ if self.written.is_empty() => 0,
            Some(tokens) => tokens,
            None => self.written.iter().map(|(_, size)| blobs::estimate(*size)).sum(),
        }
    }

    /// Counts the cost of an answer that the consumer does not get, such as a copy of a
    /// request whose other copy failed.
    pub(crate) fn lose(&mut self, usage: &Usage) {
        if let Some(watching) = &mut self.watching {
            watching.usd += self.pricing.estimate(usage).unwrap_or_default();
        }
        let (cost, charged) = self.costs(usage);
        if let Some(attempt) = self.trail.attempts.last_mut() {
            (attempt.cost, attempt.charged) = (sum(attempt.cost, cost), sum(attempt.charged, charged));
        }
    }

    /// What an answer costs, and what it counts against the budgets of the model as
    /// requested and of the client: its cost, or for a free pick of the routing model its
    /// list price. The trace notes whether the provider reported the cost.
    fn costs(&mut self, usage: &Usage) -> (Option<f64>, Option<f64>) {
        self.trace.cost_reported(self.pricing.reported(usage));
        let cost = self.pricing.cost(usage);
        let listed = self.routed.as_ref().and_then(|routed| routed.price);
        (cost, listed.map_or(cost, |price| Some(price.estimate(usage))))
    }

    fn usage(&mut self, usage: &mut Usage) {
        if let Some(watching) = &mut self.watching {
            watching.usd = self.pricing.estimate(usage).unwrap_or_default();
        }
        let (cost, charged) = self.costs(usage);
        if let Some(record) = &mut self.record {
            record.prompt_tokens = Some(usage.prompt_tokens);
            record.completion_tokens = Some(usage.completion_tokens);
            let details = usage.prompt_tokens_details.as_ref();
            record.cached_tokens = details.and_then(|d| d.cached_tokens);
            record.cache_write_tokens = details.and_then(|d| d.cache_write_tokens);
            record.reasoning_tokens = usage
                .completion_tokens_details
                .as_ref()
                .and_then(|d| d.reasoning_tokens);
        }
        if let Some(attempt) = self.trail.attempts.last_mut() {
            (attempt.cost, attempt.charged) = (cost, charged);
        }
        if self.routed.is_some() {
            // Providers report costs in fields of their own, such as OpenCode Go's
            // allowance.
            usage.cost = charged;
            usage.extra.clear();
        }
    }

    /// Notes what the consumer gets: the answer whole, or a chunk of a stream.
    pub(crate) fn deliver(&mut self, piece: &impl Serialize) {
        if !self.journal.keeps_bodies() || self.record.is_none() {
            return;
        }
        let response = &mut self.trail.consumer.response;
        if serde_json::to_writer(&mut *response, piece).is_ok() {
            response.push(b'\n');
        }
    }

    /// Completes the record with what the consumer gets in the end.
    pub(crate) fn finish(&mut self, result: Result<(), &Error>) {
        if let Err(error) = result {
            self.deliver(&ErrorResponse {
                error: (*error.body).clone(),
            });
        }
        self.end(result);
    }

    fn end(&mut self, result: Result<(), &Error>) {
        self.close(result);
        let Some(mut record) = self.record.take() else { return };
        record.duration = self.started.elapsed();
        (record.status, record.error, record.code) = outcome(result);
        if let Some(last) = self.trail.attempts.last() {
            (record.provider, record.upstream_model) = (last.provider.clone(), last.model.clone());
        }
        record.attempts = self.trail.attempts.len() as u32;
        let attempts = &self.trail.attempts;
        record.cost = attempts.iter().map(|a| a.cost).fold(None, sum);
        record.charged = attempts.iter().map(|a| a.charged).fold(None, sum);
        let finished = record.at + record.duration;
        if let Some(usd) = record.charged {
            self.budgets.charge(Layer::Downstream, &record.model, finished, usd);
            if let Some(client) = &record.client {
                self.budgets.charge(Layer::Client, client, finished, usd);
            }
        }
        for attempt in attempts {
            if let Some(usd) = attempt.cost {
                let target = format!("{}/{}", attempt.provider, attempt.model);
                self.budgets.charge(Layer::Upstream, &target, finished, usd);
            }
        }
        let _trace = self.trace.end(&record);
        let ms = |d: Duration| d.as_millis() as u64;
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
        self.journal.record(record, std::mem::take(&mut self.trail));
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.record.is_some() {
            let gone = Error::new(http_499(), "cancelled", "the consumer went away");
            self.end(Err(&gone));
        }
    }
}

/// A usage in the tokens that slopfarm counts: `input` for the request as the consumer
/// sent it, and the answer's `reasoning` and other `text` counted, with the `hidden`
/// reasoning tokens of its blobs. Cached tokens and cache writes keep their share of the
/// input; counts that slopfarm cannot tell, such as of audio, are left out. The cost stays.
fn in_own_tokens(usage: &mut Usage, input: u64, reasoning: &str, text: &str, hidden: u64) {
    let reasoning = slopfarm_tokenizer::count(reasoning) + hidden;
    let output = reasoning + slopfarm_tokenizer::count(text);
    let theirs = usage.prompt_tokens.max(1) as f64;
    let share = |part: u64| (part as f64 * input as f64 / theirs).round().min(input as f64) as u64;
    usage.prompt_tokens_details = (usage.prompt_tokens_details.take()).map(|details| PromptTokensDetails {
        cached_tokens: details.cached_tokens.map(share),
        cache_write_tokens: details.cache_write_tokens.map(share),
        ..PromptTokensDetails::default()
    });
    usage.completion_tokens_details = (usage.completion_tokens_details.take()).map(|details| CompletionTokensDetails {
        reasoning_tokens: details.reasoning_tokens.map(|_| reasoning),
        ..CompletionTokensDetails::default()
    });
    (usage.prompt_tokens, usage.completion_tokens, usage.total_tokens) = (input, output, input + output);
}

/// The reasoning tokens of an answer, split among its blobs by their size.
fn split(written: &[(Vec<u8>, usize)], tokens: u64) -> Vec<(Vec<u8>, u64)> {
    let size = written.iter().map(|(_, size)| *size as u64).sum::<u64>().max(1);
    let mut left = tokens;
    (written.iter().enumerate())
        .map(|(n, (hash, part))| {
            let share = if n + 1 == written.len() {
                left
            } else {
                tokens * *part as u64 / size
            };
            left -= share;
            (hash.clone(), share)
        })
        .collect()
}

/// The sum of two costs, if either is known.
fn sum(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    a.into_iter().chain(b).reduce(|a, b| a + b)
}

/// The status, the error and its code that a result counts as.
fn outcome(result: Result<(), &Error>) -> (u16, Option<String>, Option<String>) {
    match result {
        Ok(()) => (200, None, None),
        Err(error) => {
            let code = (error.body.code.as_ref()).and_then(serde_json::Value::as_str);
            (
                error.status.as_u16(),
                Some(error.body.message.clone()),
                code.map(Into::into),
            )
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
                    this.ticket.deliver(&chunk);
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
                    let last = match (this.forward_usage, this.usage.take(), &this.template) {
                        (true, Some(mut usage), Some(template)) => {
                            this.ticket.shown(&mut usage);
                            let last = template.usage_only(usage);
                            this.ticket.deliver(&last);
                            Some(Ok(last))
                        }
                        _ => None,
                    };
                    this.ticket.finish(Ok(()));
                    last
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_usage_counts_in_own_tokens_at_the_same_cost() {
        let mut usage: Usage = serde_json::from_value(json!({
            "prompt_tokens": 1000, "completion_tokens": 100, "total_tokens": 1100, "cost": 0.0011,
            "prompt_tokens_details": {"cached_tokens": 400, "cache_write_tokens": 100, "audio_tokens": 5},
            "completion_tokens_details": {"reasoning_tokens": 60, "audio_tokens": 5}}))
        .unwrap();
        let (reasoning, text) = (
            "Let me think about the fox.",
            "The quick brown fox jumps over the lazy dog.",
        );
        in_own_tokens(&mut usage, 500, reasoning, text, 40);
        // The reasoning counts with the 40 tokens of its blobs.
        let (reasoned, said) = (
            slopfarm_tokenizer::count(reasoning) + 40,
            slopfarm_tokenizer::count(text),
        );
        // The input as the consumer sent it, with the cached share of the provider's count.
        let output = reasoned + said;
        assert_eq!(
            serde_json::to_value(&usage).unwrap(),
            json!({"prompt_tokens": 500, "completion_tokens": output, "total_tokens": 500 + output, "cost": 0.0011,
                   "prompt_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 50},
                   "completion_tokens_details": {"reasoning_tokens": reasoned}})
        );
    }

    #[test]
    fn blobs_share_the_reasoning_by_size() {
        let written = [(vec![1], 300), (vec![2], 100)];
        assert_eq!(split(&written, 207), [(vec![1], 155), (vec![2], 52)]);
        assert_eq!(split(&[], 207), []);
    }
}
