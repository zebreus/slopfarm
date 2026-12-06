//! What a client sends and receives, as it goes over the wire.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;

/// What a client sent and received, one exchange per HTTP request: a request sent again
/// with a new key, or in several copies, makes several. Clones share the exchanges.
#[derive(Debug, Clone, Default)]
pub struct Tape(Arc<Mutex<Vec<Exchange>>>);

/// One HTTP request: the body sent, and the bytes of the answer as they came.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exchange {
    pub request: Bytes,
    pub response: Vec<u8>,
}

impl Tape {
    /// Takes the exchanges so far.
    pub fn take(&self) -> Vec<Exchange> {
        std::mem::take(&mut self.lock())
    }

    /// Starts an exchange with the body sent; its answer goes to the track.
    pub(crate) fn start(&self, request: Bytes) -> Track {
        let mut exchanges = self.lock();
        exchanges.push(Exchange {
            request,
            response: Vec::new(),
        });
        Track(Some((self.clone(), exchanges.len() - 1)))
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Exchange>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Where the bytes of an answer go: to its exchange on a tape, or nowhere.
#[derive(Debug, Clone, Default)]
pub(crate) struct Track(Option<(Tape, usize)>);

impl Track {
    pub(crate) fn record(&self, bytes: &[u8]) {
        if let Some((tape, index)) = &self.0
            && let Some(exchange) = tape.lock().get_mut(*index)
        {
            exchange.response.extend_from_slice(bytes);
        }
    }
}
