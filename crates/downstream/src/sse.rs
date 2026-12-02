//! Server-sent events in the format of OpenAI streams.

use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use http_body::Frame;
use serde::Serialize;
use slopfarm_types::ErrorResponse;
use tokio::time::{Instant, Sleep};

use crate::{Chunks, Error};

/// How long a stream may be silent before a comment keeps proxies from closing it.
/// Reasoning models can think for minutes before their first token.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

const DONE: &[u8] = b"data: [DONE]\n\n";
const PING: &[u8] = b": keep-alive\n\n";

pub(crate) fn response<T: Serialize + Send + 'static>(chunks: Chunks<T>) -> Response {
    let headers = [
        (header::CONTENT_TYPE, "text/event-stream"),
        (header::CACHE_CONTROL, "no-cache"),
        // Stops nginx and similar proxies from buffering the stream.
        (header::HeaderName::from_static("x-accel-buffering"), "no"),
    ];
    (headers, Body::new(Events::new(chunks))).into_response()
}

pin_project_lite::pin_project! {
    /// A response body that encodes each chunk as one event as soon as it is ready.
    struct Events<T> {
        chunks: Chunks<T>,
        #[pin]
        idle: Sleep,
        state: State,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Streaming,
    Ended,
}

impl<T> Events<T> {
    fn new(chunks: Chunks<T>) -> Self {
        Self {
            chunks,
            idle: tokio::time::sleep(KEEP_ALIVE),
            state: State::Streaming,
        }
    }
}

impl<T: Serialize> http_body::Body for Events<T> {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let mut this = self.project();
        if *this.state == State::Ended {
            return Poll::Ready(None);
        }
        let event = match this.chunks.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => event(&chunk),
            Poll::Ready(Some(Err(Error { body, .. }))) => {
                *this.state = State::Ended;
                event(&ErrorResponse { error: *body })
            }
            Poll::Ready(None) => {
                *this.state = State::Ended;
                Bytes::from_static(DONE)
            }
            Poll::Pending => {
                if this.idle.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
                Bytes::from_static(PING)
            }
        };
        this.idle.reset(Instant::now() + KEEP_ALIVE);
        Poll::Ready(Some(Ok(Frame::data(event))))
    }

    fn is_end_stream(&self) -> bool {
        self.state == State::Ended
    }
}

/// One `data:` event with the JSON of `value`.
fn event(value: &impl Serialize) -> Bytes {
    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(b"data: ");
    serde_json::to_writer(&mut buf, value).expect("wire types always serialize");
    buf.extend_from_slice(b"\n\n");
    buf.into()
}
