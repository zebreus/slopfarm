use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use futures_core::Stream;
use http_body_util::BodyExt;
use hyper::body::{Body, Incoming};
use serde::de::DeserializeOwned;
use slopfarm_types::ErrorBody;
use tokio::time::{Instant, Sleep};

use crate::sse::{Decoder, Event};
use crate::tape::Track;
use crate::{Error, Normalize};

/// The chunks of a streamed response, decoded as soon as their bytes arrive.
///
/// The stream ends after `data: [DONE]` or the end of the body, and after the first
/// error. It fails with [`Error::Stalled`] when the provider sends nothing for the
/// idle timeout. Dropping it cancels the upstream request.
pub struct EventStream<T: Normalize> {
    inner: Inner<T>,
}

enum Inner<T: Normalize> {
    Events {
        body: Incoming,
        decoder: Decoder,
        silence: Pin<Box<Sleep>>,
        idle_timeout: Duration,
        state: State,
        /// What normalization remembers across chunks.
        normal: T::State,
        track: Track,
    },
    /// A provider that ignored the stream flag and answered in one piece.
    Whole(Option<T>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Open,
    BodyEnded,
    Done,
}

impl<T: Normalize> std::fmt::Debug for EventStream<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventStream").finish_non_exhaustive()
    }
}

impl<T: Normalize> EventStream<T> {
    pub(crate) fn new(body: Incoming, idle_timeout: Duration, track: Track) -> Self {
        let inner = Inner::Events {
            body,
            decoder: Decoder::default(),
            silence: Box::pin(tokio::time::sleep(idle_timeout)),
            idle_timeout,
            state: State::Open,
            normal: T::State::default(),
            track,
        };
        Self { inner }
    }

    pub(crate) fn whole(chunk: T) -> Self {
        Self {
            inner: Inner::Whole(Some(chunk)),
        }
    }
}

impl<T: DeserializeOwned + Normalize + Unpin> Stream for EventStream<T> {
    type Item = Result<T, Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let (body, decoder, silence, idle_timeout, state, normal, track) = match &mut self.inner {
            Inner::Whole(chunk) => return Poll::Ready(chunk.take().map(Ok)),
            Inner::Events {
                body,
                decoder,
                silence,
                idle_timeout,
                state,
                normal,
                track,
            } => (body, decoder, silence, *idle_timeout, state, normal, &*track),
        };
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
                    silence.as_mut().reset(Instant::now() + idle_timeout);
                    if let Some(data) = frame.data_ref() {
                        track.record(data);
                        decoder.feed(data);
                    }
                }
                Poll::Ready(Some(Err(error))) => {
                    *state = State::Done;
                    return Poll::Ready(Some(Err(Error::Body(error))));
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
        return Next::Item(Err(Error::Reported(Box::new(ErrorBody::from_bytes(data)))));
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
        return Err(Error::Reported(Box::new(ErrorBody::from_bytes(data))));
    }
    serde_json::from_slice(data).map_err(Error::Decode)
}

/// Reads a whole JSON body.
pub(crate) async fn read_json<T: DeserializeOwned + Normalize>(body: Incoming, track: &Track) -> Result<T, Error> {
    let bytes = body.collect().await.map_err(Error::Body)?.to_bytes();
    track.record(&bytes);
    let mut whole: T = parse(&bytes)?;
    whole.normalize(&mut T::State::default());
    Ok(whole)
}
