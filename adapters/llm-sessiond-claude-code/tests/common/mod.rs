//! test/claude-wire-double.ts: the child of the wire tests, without a process.
//!
//! stdout is an in-memory pipe: a test writes chunks and pumps the wire one `data` event per
//! pump. stdin is the TS `Writable` with a manual write callback: a frame is recorded when its
//! write arrives, the write callback fires only when the test releases it, and the `drain` that
//! the TS stream emits is released separately.
#![allow(dead_code)]

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use llm_sessiond_claude_code::wire::{ClaudeWire, RecordValue, create_claude_wire};
use llm_sessiond_core::CoreError;
use serde_json::{Map, Value, json};
use tokio::io::{
    AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, SimplexStream, WriteHalf, simplex,
};
use tokio::sync::watch;

/// A command of the TS double: the promise, awaited later. [Command::start] polls it once, so
/// the pending request is registered before the next statement, as the TS does synchronously. A
/// command that already has its outcome is never polled again.
pub struct Command {
    future: Pin<Box<dyn Future<Output = Result<Option<Value>, CoreError>>>>,
    outcome: Option<Result<Option<Value>, CoreError>>,
}

impl Command {
    /// Registers the pending request and queues the write, as the TS call does.
    pub fn start(&mut self) {
        let _ = self.poll_once();
    }

    /// Whether the command already has its outcome.
    pub fn is_finished(&mut self) -> bool {
        self.poll_once().is_some()
    }

    pub async fn wait(&mut self) -> Result<Option<Value>, CoreError> {
        if let Some(outcome) = &self.outcome {
            return outcome.clone();
        }
        let outcome = self.future.as_mut().await;
        self.outcome = Some(outcome.clone());
        outcome
    }

    /// One poll with a no-op waker; `None` while the command is still pending.
    fn poll_once(&mut self) -> Option<Result<Option<Value>, CoreError>> {
        if self.outcome.is_none() {
            let outcome = poll_once(self.future.as_mut());
            if let Poll::Ready(outcome) = outcome {
                self.outcome = Some(outcome);
            }
        }
        self.outcome.clone()
    }
}

/// One poll with a no-op waker: the body of the command runs up to its first suspension, exactly
/// like calling the TS function.
fn poll_once<F: Future + ?Sized>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

pub type Record = Map<String, Value>;

pub fn object(value: Value) -> Record {
    value
        .as_object()
        .expect("a fixture frame is an object")
        .clone()
}

/// `stdout` (a PassThrough in TS) plus its `error` event.
pub struct FakeStdout {
    pipe: ReadHalf<SimplexStream>,
    fail_reads: Arc<AtomicBool>,
}

impl AsyncRead for FakeStdout {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.fail_reads.load(Ordering::SeqCst) {
            return Poll::Ready(Err(io::Error::other("private")));
        }
        Pin::new(&mut self.get_mut().pipe).poll_read(cx, buf)
    }
}

/// The TS `Writable` with a manual write callback and a manual `drain` event.
#[derive(Clone)]
pub struct HeldStdin {
    state: Arc<Mutex<HeldState>>,
    /// The number of writes that arrived so far.
    arrived: watch::Sender<u64>,
}

#[derive(Default)]
struct HeldState {
    frames: Vec<Record>,
    partial: Vec<u8>,
    /// `f.stdin.write = () => { throw new Error('private'); }`
    throwing: bool,
    /// `f.stdin.write` returned true: no `drain` is needed.
    no_backpressure: bool,
    /// The write callback fires at once, as the TS double's synchronous callback.
    immediate_callback: bool,
    /// The frame of the write in flight was already recorded: a re-poll of the same write records
    /// nothing and announces nothing a second time.
    recorded: bool,
    /// The write in flight, waiting for its callback.
    pending: Option<Waker>,
    /// The result of the write in flight, consumed by its next poll.
    result: Option<io::Result<()>>,
    /// The `drain` event of the TS stream.
    drained: bool,
}

impl AsyncWrite for HeldStdin {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let mut state = this.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.throwing {
            return Poll::Ready(Err(io::Error::other("private")));
        }
        if let Some(result) = state.result.take() {
            // The write in flight is over; the next one records its own frame.
            state.recorded = false;
            return Poll::Ready(result.map(|()| buf.len()));
        }
        let arrived_now = if state.recorded {
            false
        } else {
            state.recorded = true;
            state.partial.extend_from_slice(buf);
            while let Some(end) = state.partial.iter().position(|&byte| byte == b'\n') {
                let line: Vec<u8> = state.partial.drain(..end + 1).collect();
                let frame =
                    serde_json::from_slice::<Value>(&line).expect("one JSON object per line");
                state.frames.push(object(frame));
            }
            true
        };
        let immediate = state.immediate_callback;
        if immediate {
            state.recorded = false;
        } else {
            // Recorded, not written: the callback is held until `release_callback`.
            state.pending = Some(cx.waker().clone());
        }
        drop(state);
        if arrived_now {
            this.arrived.send_modify(|count| *count += 1);
        }
        if immediate {
            return Poll::Ready(Ok(buf.len()));
        }
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let mut state = this.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.drained || state.no_backpressure {
            return Poll::Ready(Ok(()));
        }
        state.pending = Some(cx.waker().clone());
        Poll::Pending
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// `claudeWireDouble()`: a real wire over the two doubles. Every command runs as its own task,
/// as concurrent callers would; the double's helpers await exactly the step they name.
pub struct WireDouble {
    pub wire: Arc<ClaudeWire<FakeStdout, HeldStdin>>,
    stdout: Arc<tokio::sync::Mutex<WriteHalf<SimplexStream>>>,
    fail_reads: Arc<AtomicBool>,
    stdin: HeldStdin,
    events: Arc<Mutex<Vec<Record>>>,
    losses: Arc<AtomicUsize>,
    released: AtomicUsize,
}

impl WireDouble {
    pub fn new() -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let losses = Arc::new(AtomicUsize::new(0));
        let (pipe, stdout) = simplex(64 * 1024);
        let stdout = Arc::new(tokio::sync::Mutex::new(stdout));
        let fail_reads = Arc::new(AtomicBool::new(false));
        let stdin = HeldStdin {
            state: Arc::new(Mutex::new(HeldState::default())),
            arrived: watch::channel(0).0,
        };
        let wire = create_claude_wire(
            FakeStdout {
                pipe,
                fail_reads: Arc::clone(&fail_reads),
            },
            stdin.clone(),
            {
                let events = Arc::clone(&events);
                move |record| events.lock().unwrap().push(record.clone())
            },
            {
                let losses = Arc::clone(&losses);
                move || {
                    losses.fetch_add(1, Ordering::SeqCst);
                }
            },
        );
        WireDouble {
            wire,
            stdout,
            fail_reads,
            stdin,
            events,
            losses,
            released: AtomicUsize::new(0),
        }
    }

    /// `f.wire.command(command)`: the promise of the TS wire, as a future the test starts.
    pub fn command(&self, command: Value) -> Command {
        let command = llm_sessiond_api::NativeCommand(
            command
                .as_object()
                .expect("a fixture command is an object")
                .clone(),
        );
        let wire = Arc::clone(&self.wire);
        Command {
            future: Box::pin(async move { wire.command(&command).await }),
            outcome: None,
        }
    }

    /// The write callback of the frame in flight fires without an error.
    pub async fn release_callback(&self) {
        self.finish_write(Ok(())).await;
    }

    /// The write callback of the frame in flight fires with that error.
    pub async fn release_callback_error(&self) {
        self.finish_write(Err(io::Error::other("private"))).await;
    }

    /// `f.stdin.emit('drain')`: the buffered writes drained.
    pub fn release_drain(&self) {
        let waker = {
            let mut state = self.locked();
            state.drained = true;
            state.pending.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// `f.release(index)`: the callback fires and the stream drains.
    pub async fn release(&self) {
        self.release_callback().await;
        self.release_drain();
    }

    /// `f.stdin.write = () => { throw … }`: every later write throws.
    pub fn stdin_throws(&self) {
        self.locked().throwing = true;
    }

    /// `f.stdin.write` returned true: no `drain` is needed.
    pub fn stdin_without_backpressure(&self) {
        self.locked().no_backpressure = true;
    }

    /// The write callback fires at once, as the TS double's synchronous callback.
    pub fn stdin_with_synchronous_callback(&self) {
        self.locked().immediate_callback = true;
    }

    async fn finish_write(&self, result: io::Result<()>) {
        let index = self.released.fetch_add(1, Ordering::SeqCst) as u64;
        self.arrived(index).await;
        let waker = {
            let mut state = self.locked();
            state.result = Some(result);
            state.pending.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn arrived(&self, index: u64) -> impl std::future::Future<Output = ()> + Send + 'static {
        let mut arrived = self.stdin.arrived.subscribe();
        async move {
            let _ = arrived.wait_for(|count| *count > index).await;
        }
    }

    /// The recorded frame `index`, once its write arrived.
    pub async fn frame(&self, index: usize) -> Record {
        self.arrived(index as u64).await;
        self.locked().frames[index].clone()
    }

    /// The recorded frames, in order.
    pub fn frames(&self) -> Vec<Value> {
        self.locked()
            .frames
            .iter()
            .map(|record| Value::Object(record.clone()))
            .collect()
    }

    /// `f.respond(extra)`: a control response to the request `request_id`; the `extra` fields
    /// override the ones of the response.
    pub async fn respond_to(&self, request_id: &str, extra: Value) -> Value {
        let mut response = Map::new();
        response.insert("subtype".into(), json!("success"));
        response.insert("request_id".into(), json!(request_id));
        response.insert("response".into(), json!({}));
        if let Some(extra) = extra.as_object() {
            response.extend(extra.clone());
        }
        let answer = json!({
            "type": "control_response", "response": Value::Object(response), "opaque": ["kept"],
        });
        self.stdout_write(format!("{answer}\n").as_bytes()).await;
        answer
    }

    /// `f.respond(extra, index)`: a control response to the request of frame `index`.
    pub async fn respond_at(&self, extra: Value, index: usize) -> Value {
        let frame = self.frame(index).await;
        let request_id = frame["request_id"]
            .as_str()
            .expect("a request id")
            .to_owned();
        self.respond_to(&request_id, extra).await
    }

    /// `f.send(record)`: one native frame on stdout.
    pub async fn send(&self, record: Value) {
        self.stdout_write(format!("{record}\n").as_bytes()).await;
    }

    /// `f.stdout.write(chunk)`: one `data` event, handled completely before this returns.
    pub async fn stdout_write(&self, chunk: &[u8]) {
        self.stdout
            .lock()
            .await
            .write_all(chunk)
            .await
            .expect("wire alive");
        let mut consumed = 0;
        while consumed < chunk.len() {
            consumed += self
                .wire
                .read_chunk()
                .await
                .expect("stdout ended inside the chunk");
        }
    }

    /// `f.stdout.end(chunk)`: the chunk, then EOF.
    pub async fn stdout_end(&self, chunk: &[u8]) {
        self.stdout_write(chunk).await;
        self.stdout
            .lock()
            .await
            .shutdown()
            .await
            .expect("wire alive");
        assert!(self.wire.read_chunk().await.is_none(), "EOF fails the wire");
    }

    /// `f.stdout.emit('error', …)`: the next read fails.
    pub async fn stdout_error(&self) {
        self.fail_reads.store(true, Ordering::SeqCst);
        assert!(
            self.wire.read_chunk().await.is_none(),
            "a read error fails the wire"
        );
    }

    /// The records the wire passed to `event`, in order.
    pub fn events(&self) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|record| Value::Object(record.clone()))
            .collect()
    }

    pub fn losses(&self) -> usize {
        self.losses.load(Ordering::SeqCst)
    }

    /// The TS `await Promise.resolve()` after an action: every task the action made runnable has
    /// run (`yield_now` hands the waker to the scheduler, which defers it until then).
    pub async fn settle(&self) {
        tokio::task::yield_now().await;
    }

    fn locked(&self) -> MutexGuard<'_, HeldState> {
        self.stdin
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for WireDouble {
    fn default() -> Self {
        WireDouble::new()
    }
}

/// `cleanup()`: every pending command or write resolves as after a loss.
impl Drop for WireDouble {
    fn drop(&mut self) {
        self.wire.fail();
    }
}

/// The `control(request_id)` fixture of the TS tests.
pub fn control(request_id: Option<&str>) -> Value {
    let mut record = Map::new();
    record.insert("type".into(), json!("control_request"));
    if let Some(request_id) = request_id {
        record.insert("request_id".into(), json!(request_id));
    }
    record.insert(
        "request".into(),
        json!({ "subtype": "future_native", "value": false }),
    );
    Value::Object(record)
}

/// A `RecordValue` of a fixture frame.
pub fn record(value: &Value) -> RecordValue {
    object(value.clone())
}
