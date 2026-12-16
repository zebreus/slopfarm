//! Measuring requests while they are answered.

use std::iter;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::{Duration, Instant, SystemTime};

use futures_util::Stream;
use serde::Serialize;
use slopfarm_downstream::Error;
use slopfarm_types::{ErrorResponse, ReasoningEffort, Reported, Usage};
use slopfarm_upstream::{Chunks, Tape};

use crate::blobs::{self, Blob, Blobs};
use crate::budget::{self, Budgets, Layer};
use crate::cooldown::Cooldowns;
use crate::cost::Pricing;
use crate::emulate::Piece;
use crate::gateway::{Provider, Routed, upstream_error};
use crate::journal::{Attempt, GONE, Journal, Record, Trail};
use crate::judge::Judgment;
use crate::lock;
use crate::metrics::Metrics;
use crate::quota::Watching;
use crate::recommend::Route;
use crate::tokens::in_own_tokens;
use crate::trace::{Parent, Settings, Trace};

/// Who asks for a request.
#[derive(Debug)]
pub(crate) enum Asked {
    /// A consumer, who sent this, if bodies are kept.
    Consumer(Option<Vec<u8>>),
    /// slopfarm, on behalf of another request's attempt.
    Within(Within),
}

/// A request that slopfarm asks on behalf of another's attempt, such as the judge's
/// decision on its answer. It goes ahead with the other, which was let in: its attempts go
/// to that attempt, which the other's record keeps and whose costs count against the
/// budgets of the other's client and model, and its spans under the other's.
#[derive(Debug, Clone)]
pub(crate) struct Within {
    trace: Parent,
    attempts: Arc<Mutex<Vec<Attempt>>>,
    pub(crate) client: Option<Arc<str>>,
    pub(crate) model: String,
}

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
    /// Where the attempts go of a request on behalf of another's attempt.
    within: Option<Arc<Mutex<Vec<Attempt>>>>,
    /// What the user asked, for the judge, before slopfarm added to it.
    question: Option<String>,
}

impl Ticket {
    /// A ticket for a request.
    pub(crate) fn new(
        journal: Journal,
        budgets: Arc<Budgets>,
        cooldowns: Arc<Cooldowns>,
        blobs: Arc<Blobs>,
        metrics: Metrics,
        record: Record,
        asked: Asked,
    ) -> Self {
        let mut trail = Trail::default();
        let (parent, within) = match asked {
            Asked::Consumer(sent) => {
                trail.consumer.request = sent.unwrap_or_default().into();
                (None, None)
            }
            Asked::Within(Within { trace, attempts, .. }) => (Some(trace), Some(attempts)),
        };
        Self {
            journal,
            budgets,
            cooldowns,
            trace: Trace::new(metrics, &record, parent),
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
            within,
            question: None,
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
            ..Attempt::default()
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

    /// Notes what the user asked, for the judge, before slopfarm adds to it, such as the
    /// results of a web search.
    pub(crate) fn asks(&mut self, question: String) {
        self.question = Some(question);
    }

    /// What the user asked, if noted.
    pub(crate) fn question(&self) -> Option<String> {
        self.question.clone()
    }

    /// Where a request on behalf of the attempt in progress goes.
    pub(crate) fn within(&self) -> Within {
        let record = self.record.as_ref();
        Within {
            trace: self.trace.parent(),
            attempts: Arc::default(),
            client: record.and_then(|record| record.client.clone()),
            model: record.map(|record| record.model.clone()).unwrap_or_default(),
        }
    }

    /// Notes the judge's judgment of the answer of the attempt in progress, if it gave one,
    /// and the attempts of its `decision`.
    pub(crate) fn judged(&mut self, judgment: Option<Judgment>, decision: &Within) {
        if let Some(attempt) = self.trail.attempts.last_mut() {
            attempt.judgment = judgment;
            attempt.judge.append(&mut lock(&decision.attempts));
        }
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
        let target = attempt.target();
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

    /// Notes why the routing model sent the request to the target it tries first.
    pub(crate) fn route(&mut self, route: Route) {
        if let Some(record) = &mut self.record {
            record.route = Some(route);
        }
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
            watching.usd += self.pricing.price.map_or(0.0, |price| price.estimate(usage));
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
            watching.usd = self.pricing.price.map_or(0.0, |price| price.estimate(usage));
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
        if let Some(within) = &self.within {
            lock(within).append(&mut self.trail.attempts);
            return;
        }
        record.duration = self.started.elapsed();
        (record.status, record.error, record.code) = outcome(result);
        if let Some(last) = self.trail.attempts.last() {
            (record.provider, record.upstream_model) = (last.provider.clone(), last.model.clone());
        }
        record.attempts = self.trail.attempts.len() as u32;
        // With the judge's attempts, which count as the request's own.
        let attempts = || (self.trail.attempts.iter()).flat_map(|a| iter::once(a).chain(&a.judge));
        record.cost = attempts().map(|a| a.cost).fold(None, sum);
        record.charged = attempts().map(|a| a.charged).fold(None, sum);
        let finished = record.at + record.duration;
        if let Some(usd) = record.charged {
            self.budgets.charge(Layer::Downstream, &record.model, finished, usd);
            if let Some(client) = &record.client {
                self.budgets.charge(Layer::Client, client, finished, usd);
            }
        }
        for attempt in attempts() {
            if let Some(usd) = attempt.cost {
                self.budgets.charge(Layer::Upstream, &attempt.target(), finished, usd);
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
            let status = slopfarm_downstream::StatusCode::from_u16(GONE).expect("valid status code");
            let gone = Error::new(status, "cancelled", "the consumer went away");
            self.end(Err(&gone));
        }
    }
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

/// Passes chunks through while it records timing and token usage. Usage leaves
/// the chunks it came in; if the consumer asked for it, it follows in one final chunk
/// without choices, as the OpenAI API promises, whatever the provider did.
pub(crate) struct Metered<T> {
    chunks: Chunks<T>,
    ticket: Ticket,
    /// Whether the consumer asked for usage.
    forward_usage: bool,
    usage: Option<Usage>,
    template: Option<T>,
    done: bool,
}

impl<T> Metered<T> {
    pub(crate) fn new(chunks: Chunks<T>, ticket: Ticket, forward_usage: bool) -> Self {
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
    use super::*;

    #[test]
    fn blobs_share_the_reasoning_by_size() {
        let written = [(vec![1], 300), (vec![2], 100)];
        assert_eq!(split(&written, 207), [(vec![1], 155), (vec![2], 52)]);
        assert_eq!(split(&[], 207), []);
    }
}
