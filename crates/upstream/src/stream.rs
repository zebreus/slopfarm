use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use futures_core::Stream;
use http_body_util::BodyExt;
use hyper::body::{Body, Incoming};
use serde::de::DeserializeOwned;
use tokio::time::{Instant, Sleep};

use crate::Error;
use crate::error::reported;
use crate::normalize::Normalize;
use crate::sse::{Decoder, Event};
use crate::tape::Track;

/// The chunks of a streamed response, decoded as soon as their bytes arrive.
///
/// The stream ends after `data: [DONE]` or the end of the body, and after the first
/// error. It fails with [`Error::Stalled`] when the provider is silent for the idle
/// timeout, but before its first event only once the timeout has passed too, and with
/// [`Error::Empty`] when it ends before its first chunk. Dropping it cancels the upstream
/// request.
pub type Chunks<T> = Pin<Box<dyn Stream<Item = Result<T, Error>> + Send>>;

/// The chunks of a response that streams server-sent events.
pub(crate) struct EventStream<T: Normalize> {
    body: Incoming,
    decoder: Decoder,
    silence: Pin<Box<Sleep>>,
    idle_timeout: Duration,
    state: State,
    /// What normalization remembers across chunks.
    normal: T::State,
    track: Track,
    /// Whether a chunk or an error came.
    yielded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    BodyEnded,
    Done,
}

impl<T: Normalize> EventStream<T> {
    /// A stream whose first event may take until `start`, and the idle timeout at least.
    pub(crate) fn new(body: Incoming, start: Instant, idle_timeout: Duration, track: Track) -> Self {
        Self {
            body,
            decoder: Decoder::default(),
            silence: Box::pin(tokio::time::sleep_until(start.max(Instant::now() + idle_timeout))),
            idle_timeout,
            state: State::Open,
            normal: T::State::default(),
            track,
            yielded: false,
        }
    }
}

impl<T: DeserializeOwned + Normalize + Unpin> Stream for EventStream<T> {
    type Item = Result<T, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let next = ready!(self.as_mut().poll_event(cx));
        if !self.yielded {
            // From the first event on, the provider may be silent for the idle timeout.
            let silent = Instant::now() + self.idle_timeout;
            self.silence.as_mut().reset(silent);
        }
        let empty = next.is_none() && !self.yielded;
        self.yielded = true;
        Poll::Ready(if empty { Some(Err(Error::Empty)) } else { next })
    }
}

impl<T: DeserializeOwned + Normalize + Unpin> EventStream<T> {
    fn poll_event(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<T, Error>>> {
        let Self {
            body,
            decoder,
            silence,
            idle_timeout,
            state,
            normal,
            track,
            yielded,
        } = &mut *self;
        loop {
            let event = match state {
                State::Open => decoder.next_event(),
                State::BodyEnded => {
                    *state = State::Done;
                    decoder.finish()
                }
                State::Done => return Poll::Ready(None),
            };
            if let Some(event) = event {
                match decode::<T>(&event) {
                    Next::Skip => continue,
                    Next::Done => {
                        *state = State::Done;
                        // Read the rest of the body if it is already there, so the
                        // connection goes back to the pool instead of being closed.
                        while let Poll::Ready(Some(Ok(frame))) = Pin::new(&mut *body).poll_frame(cx) {
                            if let Some(data) = frame.data_ref() {
                                track.record(data);
                            }
                        }
                        return Poll::Ready(None);
                    }
                    Next::Item(Ok(mut chunk)) => {
                        chunk.normalize(normal);
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    Next::Item(Err(error)) => {
                        *state = State::Done;
                        return Poll::Ready(Some(Err(error)));
                    }
                }
            }
            if *state != State::Open {
                continue;
            }
            match Pin::new(&mut *body).poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    // Before the first event, keep-alives do not shorten the wait for it.
                    let silent = Instant::now() + *idle_timeout;
                    if *yielded || silent > silence.deadline() {
                        silence.as_mut().reset(silent);
                    }
                    if let Some(data) = frame.data_ref() {
                        track.record(data);
                        decoder.feed(data);
                    }
                }
                Poll::Ready(Some(Err(error))) => {
                    *state = State::Done;
                    return Poll::Ready(Some(Err(Error::Body(error.into()))));
                }
                Poll::Ready(None) => *state = State::BodyEnded,
                Poll::Pending => {
                    ready!(silence.as_mut().poll(cx));
                    *state = State::Done;
                    return Poll::Ready(Some(Err(Error::Stalled)));
                }
            }
        }
    }
}

enum Next<T> {
    Item(Result<T, Error>),
    Skip,
    Done,
}

fn decode<T: DeserializeOwned>(event: &Event<'_>) -> Next<T> {
    let data = event.data.trim_ascii();
    if data == b"[DONE]" {
        return Next::Done;
    }
    if data.is_empty() {
        return Next::Skip;
    }
    if event.event == b"error" {
        return Next::Item(Err(reported(data)));
    }
    Next::Item(parse(data))
}

/// Parses a chunk or a whole response, which may be an error object instead.
pub(crate) fn parse<T: DeserializeOwned>(data: &[u8]) -> Result<T, Error> {
    // Some providers report failures as an object with an `error` member, an object or
    // the message alone. The cheap substring check keeps the second parse off the path of
    // ordinary chunks.
    if data.windows(7).any(|w| w == b"\"error\"")
        && serde_json::from_slice::<serde_json::Value>(data).is_ok_and(|v| !v["error"].is_null())
    {
        return Err(reported(data));
    }
    serde_json::from_slice(data).map_err(Error::Decode)
}

/// Reads a whole JSON body.
pub(crate) async fn read_json<T: DeserializeOwned + Normalize>(body: Incoming, track: &Track) -> Result<T, Error> {
    let bytes = body.collect().await.map_err(|e| Error::Body(e.into()))?.to_bytes();
    track.record(&bytes);
    let mut whole: T = parse(&bytes)?;
    whole.normalize(&mut T::State::default());
    Ok(whole)
}
