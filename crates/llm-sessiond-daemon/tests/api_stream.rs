//! test/api-stream.test.ts: the bounded queue of one event stream and what closes it.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use llm_sessiond_daemon::{STREAM_BYTES, STREAM_FRAMES, StreamEnd, StreamQueue, StreamState};
use serde_json::{Value, json};
use tokio::sync::mpsc;

/// `responseDouble()`: one response that writes the frames of its queue.
///
/// The double refuses a write while it is blocked, which is what makes the writer of the stream
/// wait for a drain; the queue itself never blocks the publisher.
struct Response {
    queue: Arc<StreamQueue>,
    receiver: mpsc::Receiver<Bytes>,
    closes: Arc<AtomicUsize>,
    /// The frames the response wrote.
    written: Vec<String>,
    /// `block()`: the response refuses the next write.
    refuse: bool,
    /// The writer of the stream waits for a drain.
    writer_blocked: bool,
}

impl Response {
    fn new() -> Self {
        let closes = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&closes);
        let (queue, receiver) = StreamQueue::new(
            STREAM_FRAMES,
            Arc::new(move |_reason: StreamEnd| {
                counted.fetch_add(1, Ordering::SeqCst);
            }),
        );
        Response {
            queue,
            receiver,
            closes,
            written: Vec::new(),
            refuse: false,
            writer_blocked: false,
        }
    }

    /// `writer.send('core', data)`: the frame is queued and the response writes what it can.
    fn send(&mut self, data: Value) {
        self.queue.send(Bytes::from(format!(
            "event: core\ndata: {}\n\n",
            serde_json::to_string(&data).expect("a serializable payload")
        )));
        self.flush();
    }

    /// `block()`: the next write of the response is refused.
    fn block(&mut self) {
        self.refuse = true;
    }

    /// `drain()`: the response writes every frame it has.
    fn drain(&mut self) {
        self.refuse = false;
        self.writer_blocked = false;
        self.flush();
    }

    /// `writer.closed`.
    fn closed(&self) -> bool {
        self.queue.closed()
    }

    /// `response.destroyed`: the connection of the response is aborted, which the daemon does as
    /// soon as the queue overflows and not when the body next asks for a frame.
    fn destroyed(&self) -> bool {
        self.queue.state() == StreamState::Aborted
    }

    /// The number of times the stream was closed.
    fn closes(&self) -> usize {
        self.closes.load(Ordering::SeqCst)
    }

    fn flush(&mut self) {
        while !self.writer_blocked {
            let waker = Waker::noop();
            let mut context = Context::from_waker(waker);
            match self.queue.poll_frame(&mut self.receiver, &mut context) {
                Poll::Ready(Some(Ok(frame))) => {
                    self.written
                        .push(String::from_utf8(frame.to_vec()).expect("a text frame"));
                    self.writer_blocked = self.refuse;
                }
                Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                    // The stream is over: nothing more is written, not even on a later drain.
                    self.writer_blocked = true;
                }
                Poll::Pending => break,
            }
        }
    }
}

#[test]
fn api_stream_preserves_fifo_through_drain_without_blocking_another_consumer() {
    let mut slow = Response::new();
    let mut fast = Response::new();
    slow.block();
    for value in [1, 2, 3] {
        slow.send(json!(value));
        fast.send(json!(value));
    }
    // The slow response wrote the first frame and waits; the fast one wrote all of them.
    assert_eq!(slow.written.len(), 1);
    assert_eq!(fast.written.len(), 3);
    slow.drain();
    assert_eq!(slow.written, fast.written);
    assert_eq!(slow.closes(), 0);
    assert_eq!(fast.closes(), 0);
}

/// `daemon stream closes on {mode}, never silently drops/truncates`.
fn api_stream_closes_never_silently_drops_or_truncates(mode: &str) {
    let mut response = Response::new();
    match mode {
        "oversize-frame" => response.send(json!("x".repeat(STREAM_BYTES))),
        _ => {
            response.block();
            response.send(json!(0));
            let payload = if mode == "bytes" {
                "x".repeat(STREAM_BYTES / 2)
            } else {
                "x".to_owned()
            };
            for _ in 0..=STREAM_FRAMES {
                response.send(json!(payload));
            }
        }
    }
    assert!(response.closed(), "{mode}");
    assert!(response.destroyed(), "{mode}");
    assert_eq!(response.closes(), 1, "{mode}");
    // Nothing is written after the stream is closed: no truncated frame, no late frame.
    let count = response.written.len();
    response.drain();
    response.send(json!("never"));
    assert_eq!(response.written.len(), count, "{mode}");
}

/// The generated cases of the TS loop: one test per mode.
macro_rules! mode_cases {
    ($($name:ident => $mode:expr),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                api_stream_closes_never_silently_drops_or_truncates($mode);
            }
        )*
    };
}

mode_cases! {
    api_stream_closes_on_frames => "frames",
    api_stream_closes_on_bytes => "bytes",
    api_stream_closes_on_oversize_frame => "oversize-frame",
}

/// The TS double makes `response.write` throw, and emits an `error` of the response, so the
/// writer closes the stream. hyper reports a failed socket write and a failed response by ending
/// the body of the response, which drops the stream and its subscription; there is no writer-level
/// failure to drive from a test, and the end of a stream through a client that is gone is covered
/// by `api_disconnect`.
#[test]
#[ignore = "no writer-level write/response error exists in the Rust stream"]
fn api_stream_closes_on_write_error() {}

#[test]
#[ignore = "no writer-level write/response error exists in the Rust stream"]
fn api_stream_closes_on_response_error() {}
