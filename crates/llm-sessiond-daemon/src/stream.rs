//! The event stream of `daemon-stream.ts`: one bounded queue per client.
//!
//! The publisher never waits for a client: the frames wait in the queue of the stream, and a
//! queue that would exceed its limits closes its stream instead of dropping a frame silently.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use tokio::sync::mpsc;

/// The queued bytes of one stream, the frames included.
pub const STREAM_BYTES: usize = 1_048_576;
/// The queued frames of one stream.
pub const STREAM_FRAMES: usize = 256;
/// The streams one daemon serves at the same time.
pub const STREAM_CLIENTS: usize = 32;

const OPEN: u8 = 0;
const ENDED: u8 = 1;
const ABORTED: u8 = 2;

/// The state of one stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamState {
    Open,
    /// The daemon ended the stream: the client sees a clean end.
    Ended,
    /// The queue overflowed: the connection is aborted and the frames are lost.
    Aborted,
}

/// Why a stream ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamEnd {
    Ended,
    Overflow,
}

/// The bounded queue of one event stream.
///
/// The frames wait here until the body of the response takes them; the byte budget of the
/// queued frames is given back as the body takes them.
pub struct StreamQueue {
    sender: mpsc::Sender<Bytes>,
    queued_bytes: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    state: Arc<AtomicU8>,
    on_close: Arc<dyn Fn(StreamEnd) + Send + Sync>,
}

impl StreamQueue {
    /// A queue of `capacity` frames and the callback of its end.
    pub fn new(
        capacity: usize,
        on_close: Arc<dyn Fn(StreamEnd) + Send + Sync>,
    ) -> (Arc<Self>, mpsc::Receiver<Bytes>) {
        let (sender, receiver) = mpsc::channel(capacity);
        (
            Arc::new(StreamQueue {
                sender,
                queued_bytes: Arc::new(AtomicUsize::new(0)),
                closed: Arc::new(AtomicBool::new(false)),
                state: Arc::new(AtomicU8::new(OPEN)),
                on_close,
            }),
            receiver,
        )
    }

    /// Queues one frame.
    ///
    /// A frame that would exceed the frame or the byte limit closes the stream: the frames are
    /// lost, never truncated and never dropped silently.
    pub fn send(&self, frame: Bytes) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let size = frame.len();
        if !reserve(&self.queued_bytes, size) {
            self.close(StreamEnd::Overflow);
            return;
        }
        match self.sender.try_send(frame) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.queued_bytes.fetch_sub(size, Ordering::SeqCst);
                self.close(StreamEnd::Overflow);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.queued_bytes.fetch_sub(size, Ordering::SeqCst);
                self.close(StreamEnd::Ended);
            }
        }
    }

    /// Ends the stream once; the callback of the end runs on the first end only.
    pub fn close(&self, reason: StreamEnd) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.state.store(
            match reason {
                StreamEnd::Ended => ENDED,
                StreamEnd::Overflow => ABORTED,
            },
            Ordering::SeqCst,
        );
        self.queued_bytes.store(0, Ordering::SeqCst);
        (self.on_close)(reason);
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn state(&self) -> StreamState {
        match self.state.load(Ordering::SeqCst) {
            ENDED => StreamState::Ended,
            ABORTED => StreamState::Aborted,
            _ => StreamState::Open,
        }
    }

    /// The bytes that wait in the queue.
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes.load(Ordering::SeqCst)
    }

    /// The body took a frame: its bytes leave the budget of the queue.
    pub fn release(&self, size: usize) {
        self.queued_bytes.fetch_sub(size, Ordering::SeqCst);
    }
}

/// Reserves `size` bytes of the budget; a frame that does not fit closes the stream.
fn reserve(budget: &AtomicUsize, size: usize) -> bool {
    let mut current = budget.load(Ordering::SeqCst);
    loop {
        let next = current.saturating_add(size);
        if next > STREAM_BYTES {
            return false;
        }
        match budget.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}
