//! test/pi-wire-double.ts: the child of the wire tests, without a process.
//!
//! stdout is an in-memory pipe: a test writes chunks and pumps the wire one `data` event per
//! pump. stdin is the TS `Writable` with a manual write callback: a frame is recorded when its
//! write arrives and the write completes only when the test releases it.
#![allow(dead_code)]

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use llm_sessiond_core::ReplyOutcome;
use llm_sessiond_pi::wire::{PiWire, create_pi_wire};
use serde_json::{Map, Value, json};
use tokio::io::{
    AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf, ReadHalf, SimplexStream, WriteHalf, simplex,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;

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

/// The TS `Writable({ highWaterMark: 1, write(chunk, _encoding, callback) { … } })`.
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
    throwing: bool,
    pending: Option<Waker>,
    /// The callback result of the write in flight, consumed by its next poll.
    result: Option<io::Result<()>>,
}

impl AsyncWrite for HeldStdin {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // `f.stdin.write = () => { throw new Error('private'); }`
        if state.throwing {
            return Poll::Ready(Err(io::Error::other("private")));
        }
        if let Some(result) = state.result.take() {
            return Poll::Ready(result.map(|()| buf.len()));
        }
        state.partial.extend_from_slice(buf);
        while let Some(end) = state.partial.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = state.partial.drain(..=end).collect();
            let frame = serde_json::from_slice::<Value>(&line).expect("one JSON object per line");
            state.frames.push(object(frame));
        }
        // Recorded, not written: the callback is held until `release`.
        state.pending = Some(cx.waker().clone());
        drop(state);
        self.arrived.send_modify(|count| *count += 1);
        Poll::Pending
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// `wireDouble()`: a real wire over the two doubles. Every command runs as its own task, as
/// concurrent callers would; the double's helpers await exactly the step they name.
pub struct WireDouble {
    pub wire: Arc<PiWire<FakeStdout, HeldStdin>>,
    stdout: tokio::sync::Mutex<WriteHalf<SimplexStream>>,
    fail_reads: Arc<AtomicBool>,
    stdin: HeldStdin,
    events: Arc<Mutex<Vec<Record>>>,
    losses: Arc<AtomicUsize>,
    released: AtomicU64,
}

impl WireDouble {
    pub fn new() -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let losses = Arc::new(AtomicUsize::new(0));
        let (pipe, stdout) = simplex(64 * 1024);
        let fail_reads = Arc::new(AtomicBool::new(false));
        let stdin = HeldStdin {
            state: Arc::new(Mutex::new(HeldState::default())),
            arrived: watch::channel(0).0,
        };
        let wire = create_pi_wire(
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
            stdout: tokio::sync::Mutex::new(stdout),
            fail_reads,
            stdin,
            events,
            losses,
            released: AtomicU64::new(0),
        }
    }

    /// `f.wire.command(type, data)`; the promise is awaited through the handle.
    pub fn command(&self, command: &str, data: Value) -> JoinHandle<Option<Value>> {
        let owned = command.to_owned();
        let wire = Arc::clone(&self.wire);
        tokio::spawn(async move { wire.command(&owned, object(data)).await })
    }

    /// `f.wire.write(record)`.
    pub fn write(&self, record: Value) -> JoinHandle<ReplyOutcome> {
        let wire = Arc::clone(&self.wire);
        tokio::spawn(async move { wire.write(&object(record)).await })
    }

    /// `release()`: the callback of the next write fires without an error, then the stream drains.
    pub async fn release(&self) {
        self.finish_write(Ok(())).await;
    }

    /// `release(new Error('private'))`: the callback of the next write fires with that error.
    pub async fn release_error(&self) {
        self.finish_write(Err(io::Error::other("private"))).await;
    }

    /// `f.stdin.emit('error', …)` with a write in flight: that write fails.
    pub async fn stdin_error(&self) {
        self.release_error().await;
    }

    async fn finish_write(&self, result: io::Result<()>) {
        let index = self.released.fetch_add(1, Ordering::SeqCst);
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

    /// `f.stdin.write = () => { throw … }`: every later write throws.
    pub fn stdin_throws(&self) {
        self.locked().throwing = true;
    }

    fn arrived(&self, index: u64) -> impl Future<Output = ()> + Send + 'static {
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

    pub fn frame_id(&self, index: usize) -> Value {
        self.locked().frames[index]["id"].clone()
    }

    pub fn frames(&self) -> Vec<Record> {
        self.locked().frames.clone()
    }

    /// `respond(extra, index)`: a successful response to frame `index`; `extra` fields override.
    pub async fn respond_at(&self, extra: Value, index: usize) {
        let frame = self.frame(index).await;
        let mut response = object(json!({
            "type": "response", "id": frame["id"], "command": frame["type"], "success": true,
        }));
        response.extend(object(extra));
        let line = format!("{}\n", Value::Object(response));
        self.stdout_write(line.as_bytes()).await;
    }

    /// `respond(extra)`: a response to the latest frame, once the command just issued wrote it.
    pub async fn respond(&self, extra: Value) {
        self.settle().await;
        let index = self
            .frames()
            .len()
            .checked_sub(1)
            .expect("a command was written");
        self.respond_at(extra, index).await;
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

    /// `f.stdout.end(bytes)`: the chunk, then EOF.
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

    /// The TS `await Promise.resolve()` after an action: every task the action made runnable
    /// has run (`yield_now` hands the waker to the scheduler, which defers it until then).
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
