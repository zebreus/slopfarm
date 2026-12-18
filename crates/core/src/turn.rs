//! A turn: the one answer that a consumer gets to a request, which one or more attempts
//! write in a row. A stream hands the consumer each part of an attempt's answer once it can
//! no longer turn out a refusal: reasoning at once; text once it can be neither a canned
//! refusal nor one that the judge reads whole, and then as it comes, but from a refusal
//! word on, which waits for the judge; tool calls when the answer ends. An attempt
//! that fails or refuses hands the turn to the next target, in the same stream: the
//! consumer keeps what it got, and the next target's text follows after a blank line.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::{Stream, StreamExt};
use serde_json::json;
use slopfarm_downstream::Error;
use slopfarm_types::{ErrorBody, FinishReason, Reported, Usage};
use slopfarm_upstream::Chunks;
use tokio::sync::mpsc;

use crate::emulate::{Emulate, Fix, Piece};
use crate::gateway::{Gateway, upstream_error};
use crate::hiding::{Hidden, Revealer};
use crate::judge::{self, Hold, Watch};
use crate::meter::Ticket;

/// What a turn sends a consumer that streams.
pub(crate) enum Sent<C> {
    /// The hints that the target whose answer the consumer gets first left out, before the
    /// first chunk.
    Ignored(Vec<String>),
    Chunk(C),
    /// The error that ends the turn: as the response, if it is the first.
    Failed(Error),
}

/// The stream of what `turn` sends, which runs as the consumer reads.
pub(crate) fn driven<T, F: Future<Output = ()> + Send + 'static>(
    sent: mpsc::Receiver<T>,
    turn: F,
) -> impl Stream<Item = T> + Send + use<T, F>
where
    T: Send + 'static,
{
    Driven {
        sent,
        turn: Some(Box::pin(turn)),
    }
}

struct Driven<T, F> {
    sent: mpsc::Receiver<T>,
    turn: Option<Pin<Box<F>>>,
}

impl<T, F: Future<Output = ()>> Stream for Driven<T, F> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let this = self.get_mut();
        loop {
            if let Poll::Ready(Some(item)) = this.sent.poll_recv(cx) {
                return Poll::Ready(Some(item));
            }
            let Some(turn) = &mut this.turn else {
                // The turn ended, and with it the sender.
                return this.sent.poll_recv(cx);
            };
            match turn.as_mut().poll(cx) {
                Poll::Ready(()) => this.turn = None,
                // Unless it sent something, the turn waits.
                Poll::Pending => match this.sent.poll_recv(cx) {
                    Poll::Ready(item) => return Poll::Ready(item),
                    Poll::Pending => return Poll::Pending,
                },
            }
        }
    }
}

/// The side of a turn that streams to the consumer, across its attempts.
pub(crate) struct Delivery<E: Emulate> {
    out: mpsc::Sender<Sent<E::Chunk>>,
    revealer: Revealer,
    /// The hints that the attempt in progress left out, which go before the first chunk.
    pub(crate) ignored: Vec<String>,
    /// The first chunk sent, without choices: the ID and model of every later one.
    first: Option<E::Chunk>,
    /// Whether the consumer got a chunk; whether it got text, and whether the next text
    /// follows another attempt's.
    started: bool,
    said: bool,
    gap: bool,
    /// Whether the consumer asked for usage, and the latest usage the provider reported.
    forward_usage: bool,
    pub(crate) usage: Option<Usage>,
}

impl<E: Emulate> Delivery<E> {
    pub(crate) fn new(out: mpsc::Sender<Sent<E::Chunk>>, hidden: Hidden, forward_usage: bool) -> Self {
        Self {
            out,
            revealer: Revealer::new(hidden),
            ignored: Vec::new(),
            first: None,
            started: false,
            said: false,
            gap: false,
            forward_usage,
            usage: None,
        }
    }

    /// Hands the consumer a chunk: with the ID and model of the first, its text after a
    /// blank line where it follows another attempt's, and its secrets back.
    async fn send(&mut self, ticket: &mut Ticket, mut chunk: E::Chunk) {
        if self.gap && chunk.says() {
            self.gap = false;
            let mut gap = Some("\n\n");
            chunk.texts(&mut |_, text, _| {
                if !text.is_empty()
                    && let Some(gap) = gap.take()
                {
                    text.insert_str(0, gap);
                }
            });
        }
        self.said |= chunk.says();
        let mut chunk = self.revealer.chunk(chunk);
        ticket.answered(&mut chunk);
        match &mut self.first {
            Some(first) => {
                chunk.set_id(first.id());
                first.model_mut().clone_into(chunk.model_mut());
            }
            None => self.first = Some(chunk.empty_like()),
        }
        self.deliver(ticket, chunk).await;
    }

    async fn deliver(&mut self, ticket: &mut Ticket, chunk: E::Chunk) {
        ticket.deliver(&chunk);
        if !self.started {
            self.started = true;
            _ = self.out.send(Sent::Ignored(std::mem::take(&mut self.ignored))).await;
        }
        _ = self.out.send(Sent::Chunk(chunk)).await;
    }

    /// Notes that the attempt in progress failed: the consumer keeps the text it got, all
    /// of it, and the next attempt's follows after a blank line.
    pub(crate) async fn failed(&mut self, ticket: &mut Ticket) {
        if let Some(rest) = self.revealer.rest() {
            self.deliver(ticket, rest).await;
        }
        self.gap |= self.said;
        self.usage = None;
    }

    /// Ends the turn: the text still held, and the usage if the consumer asked for it.
    pub(crate) async fn end(&mut self, ticket: &mut Ticket) {
        if let Some(rest) = self.revealer.rest() {
            self.deliver(ticket, rest).await;
        }
        let usage = self.usage.take().filter(|_| self.forward_usage);
        let last = usage.zip(self.first.as_ref()).map(|(mut usage, first)| {
            ticket.shown(&mut usage);
            first.usage_only(usage)
        });
        if let Some(last) = last {
            self.deliver(ticket, last).await;
        }
        ticket.finish(Ok(()));
    }

    /// Ends the turn with a refusal as an ordinary answer that stops: with what it said
    /// as the text, unless the consumer got text already, such as that of a long answer
    /// that the judge told a refusal at its end.
    pub(crate) async fn refusal(&mut self, ticket: &mut Ticket, model: &str, refusal: &Error) {
        let said = if self.said { "" } else { &refusal.body.message };
        let chunk = stopped(self.first.clone().unwrap_or_else(|| blank(model)), said);
        self.send(ticket, chunk).await;
        ticket.refused(refusal);
        self.end(ticket).await;
    }

    /// Ends the turn with an error: as the response if the consumer got nothing yet, else
    /// in the stream.
    pub(crate) async fn fail(&mut self, error: Error) {
        _ = self.out.send(Sent::Failed(error)).await;
    }
}

/// A chunk of a turn that no attempt answered, of the model that the consumer asked for.
pub(crate) fn blank<C: Piece>(model: &str) -> C {
    serde_json::from_value(json!({"model": model})).expect("a chunk needs no more")
}

/// A chunk whose first choice stops with this text.
pub(crate) fn stopped<C: Piece>(mut chunk: C, text: &str) -> C {
    chunk.push_text(0, text.to_owned());
    chunk.texts(&mut |_, _, finish| *finish = Some(FinishReason::Stop));
    chunk
}

/// Streams an attempt's answer to the consumer, holding back what may still turn out a
/// refusal: text while the answer may still be a canned refusal, and as the judge's
/// [`Watch`] tells; and what follows a tool call, to the end, as some providers interleave
/// the calls. An answer that refuses fails before the consumer gets what was held.
pub(crate) async fn stream<E: Emulate>(
    gateway: &Arc<Gateway>,
    mut chunks: Chunks<E::Chunk>,
    ticket: &mut Ticket,
    delivery: &mut Delivery<E>,
) -> Result<(), Error> {
    let judged = gateway.judge().is_some() && ticket.question().is_some();
    let mut watch = Watch::default();
    // The chunks held, each with where its text ends in the answer's text.
    let mut held = VecDeque::new();
    let mut answer = None;
    while let Some(chunk) = chunks.next().await {
        let mut chunk = chunk.map_err(upstream_error)?;
        ticket.arrived(&mut chunk);
        if let Some(usage) = chunk.usage_mut().take() {
            delivery.usage = Some(usage);
            if !chunk.has_choices() {
                continue;
            }
        }
        E::accumulate(&mut answer, chunk.clone());
        let so_far = answer.as_mut().expect("a chunk came");
        held.push_back((chunk, so_far.contents().next().flatten().map_or(0, str::len)));
        // How much of the text may go out: none once the answer finished, for the checks at
        // its end, or while it may be a canned refusal; else as much as the judge lets.
        let until = if so_far.finish_reasons().next().is_some() || slopfarm_upstream::may_refuse(so_far) {
            0
        } else if judged {
            cleared(gateway, ticket, &mut watch, so_far).await?
        } else {
            usize::MAX
        };
        // A chunk's text waits where none may go out, as a refusal's that is not in the
        // answer's text, or where it ends past what may.
        while let Some((next, end)) = held.front() {
            if next.finish_reasons().next().is_some() || next.calls() || (next.says() && (until == 0 || *end > until)) {
                break;
            }
            let (next, _) = held.pop_front().expect("a chunk is held");
            delivery.send(ticket, next).await;
        }
    }
    let mut answer = answer.ok_or_else(|| upstream_error(slopfarm_upstream::Error::Empty))?;
    if let Some(refusal) = refusal(gateway, ticket, &mut answer).await {
        return Err(refusal);
    }
    for (chunk, _) in held {
        delivery.send(ticket, chunk).await;
    }
    Ok(())
}

/// How much of a streaming answer's text the consumer may get as the judge goes, which
/// reads the answer where the watch asks for it. Fails with the refusal that the judge tells.
async fn cleared<R: Reported>(
    gateway: &Arc<Gateway>,
    ticket: &mut Ticket,
    watch: &mut Watch,
    answer: &mut R,
) -> Result<usize, Error> {
    loop {
        match watch.hold(&*answer) {
            Hold::Until(until) => return Ok(until),
            Hold::Judge(text) => {
                if let Some(refusal) = judged(gateway, ticket, &text).await {
                    return Err(refusal);
                }
            }
        }
    }
}

/// The refusal of a finished answer, if it is one: one that the provider marked, a canned
/// one, or one that the judge tells. The answer is borrowed mutably: it is not `Sync`, and
/// the borrow lasts while the judge decides.
pub(crate) async fn refusal<R: Reported>(gateway: &Arc<Gateway>, ticket: &mut Ticket, answer: &mut R) -> Option<Error> {
    if let Some(refusal) = slopfarm_upstream::refusal(answer) {
        return Some(upstream_error(refusal));
    }
    judged(gateway, ticket, judge::text(answer)?).await
}

/// The refusal that the judge tells in an answer's text, if it does.
async fn judged(gateway: &Arc<Gateway>, ticket: &mut Ticket, text: &str) -> Option<Error> {
    let (Some(judge), Some((model, question))) = (gateway.judge(), ticket.question()) else {
        return None;
    };
    let decision = ticket.within();
    let judgment = judge.judgment(gateway, decision.clone(), &model, &question, text).await;
    let refused = judgment.as_ref().is_some_and(|judgment| judge.refused(judgment));
    ticket.judged(judgment, &decision);
    let refusal = ErrorBody::new("invalid_request_error", text);
    refused.then(|| upstream_error(slopfarm_upstream::Error::Censored(Box::new(refusal))))
}
