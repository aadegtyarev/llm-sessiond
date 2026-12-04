//! The Claude Code stream-json channel: `claude-wire.ts`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use llm_sessiond_api::NativeCommand;
use llm_sessiond_core::{CoreError, CoreErrorCode};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use uuid::Uuid;

/// A decoded JSONL record: always a plain JSON object (the TS `NativeRecord`).
pub type RecordValue = Map<String, Value>;

const READ_CHUNK: usize = 8 * 1024;

/// `claudeObject(value)`: the plain object itself, or `None` where TS substitutes an empty record:
/// null, arrays and every primitive have no fields.
pub fn claude_object(value: &Value) -> Option<&RecordValue> {
    value.as_object()
}

/// Creates the wire over the child's stdout and stdin. `event` receives every record that is not
/// a control response, `lost` runs once when the channel breaks. Neither callback runs under a
/// wire lock.
pub fn create_claude_wire<R, W>(
    reader: R,
    writer: W,
    event: impl Fn(&RecordValue) + Send + Sync + 'static,
    lost: impl Fn() + Send + Sync + 'static,
) -> Arc<ClaudeWire<R, W>>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let state = Arc::new(Mutex::new(WireState {
        broken: false,
        broken_signal: watch::channel(false).0,
        decoder: Decoder::default(),
        buffer: String::new(),
        pending: HashMap::new(),
    }));
    let lost = Arc::new(lost);
    let writer = Arc::new(AsyncMutex::new(Some(writer)));
    // The frames are queued in the order of the commands and handed to the pipe by one task, so
    // the native channel sees them in that order.
    let (writes, mut queued) = mpsc::unbounded_channel::<WriteJob>();
    tokio::spawn({
        let writer = Arc::clone(&writer);
        let state = Arc::clone(&state);
        let lost = Arc::clone(&lost);
        async move {
            while let Some(job) = queued.recv().await {
                let result = {
                    let mut slot = writer.lock().await;
                    match slot.as_mut() {
                        Some(writer) => write_frame(writer, &job.line).await,
                        None => Err(()),
                    }
                };
                if result.is_err() {
                    fail_wire(&state, &*lost);
                }
                if let Some(done) = job.done {
                    let _ = done.send(result);
                }
            }
        }
    });
    Arc::new(ClaudeWire {
        reader: AsyncMutex::new(reader),
        writer,
        writes,
        state,
        event: Arc::new(event),
        lost,
    })
}

/// One stream-json channel to a child: fatal streaming UTF-8 in, LF framing, correlation by the
/// nested `response.request_id`, and stdin backpressure. `R` is the child's stdout, `W` its
/// stdin.
pub struct ClaudeWire<R, W> {
    reader: AsyncMutex<R>,
    /// The pipe of the child; `None` once a stop closed stdin.
    writer: Arc<AsyncMutex<Option<W>>>,
    /// The frames to write, in the order of the commands.
    writes: mpsc::UnboundedSender<WriteJob>,
    state: Arc<Mutex<WireState>>,
    event: Arc<dyn Fn(&RecordValue) + Send + Sync>,
    lost: Arc<dyn Fn() + Send + Sync>,
}

/// One frame to write: the local write of the TS stream, and the result of the commands that
/// await it.
struct WriteJob {
    line: String,
    done: Option<oneshot::Sender<Result<(), ()>>>,
}

struct WireState {
    broken: bool,
    /// The channel break, as a signal for the local writes in flight: a broken channel resolves
    /// them with the unknown outcome, even while their write is not finished.
    broken_signal: watch::Sender<bool>,
    /// The fatal streaming UTF-8 decoder of the TS wire.
    decoder: Decoder,
    /// The decoded text of the frame that is not complete yet.
    buffer: String,
    /// The control requests in flight, by their request id.
    pending: HashMap<String, oneshot::Sender<Option<Value>>>,
}

/// `TextDecoder('utf-8', { fatal: true, ignoreBOM: true })`: the valid prefix is decoded, a
/// sequence cut by a segment boundary waits for the next segment, an invalid byte is an error.
#[derive(Default)]
struct Decoder {
    /// The bytes of a UTF-8 sequence cut by the end of a segment; they precede the next one.
    pending: Vec<u8>,
}

impl Decoder {
    /// `decoder.decode(segment, { stream: true })`: the decoded text, or the fatal error.
    fn decode(&mut self, segment: &[u8]) -> Result<String, ()> {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(segment);
        match std::str::from_utf8(&bytes) {
            Ok(text) => Ok(text.to_owned()),
            Err(error) if error.error_len().is_none() => {
                // An incomplete sequence at the end of the segment waits for the next one.
                let valid = error.valid_up_to();
                let text = std::str::from_utf8(&bytes[..valid])
                    .expect("from_utf8 validated this prefix")
                    .to_owned();
                self.pending = bytes[valid..].to_vec();
                Ok(text)
            }
            Err(_) => Err(()),
        }
    }
}

/// The outcome of one complete frame of the native stream.
enum Frame {
    /// The frame was delivered or correlated.
    Ok,
    /// The frame breaks the channel.
    Failed,
}

impl<R: AsyncRead + Unpin + Send + 'static, W: AsyncWrite + Unpin + Send + 'static>
    ClaudeWire<R, W>
{
    /// Reads stdout to its end; EOF fails the wire (the TS `end` event).
    pub async fn read_stdout(&self) {
        while self.read_chunk().await.is_some() {}
    }

    /// Reads one chunk of stdout and handles every frame in it, the TS `data` event, and returns
    /// the chunk length. `None`: the stream ended or failed to read and the wire failed.
    pub async fn read_chunk(&self) -> Option<usize> {
        let mut reader = self.reader.lock().await;
        let mut chunk = [0u8; READ_CHUNK];
        let read = match reader.read(&mut chunk).await {
            Ok(read) => read,
            Err(_) => {
                drop(reader);
                self.fail();
                return None;
            }
        };
        drop(reader);
        if read == 0 {
            // EOF always loses the channel, including trailing JSON/UTF8 fragments.
            self.fail();
            return None;
        }
        self.handle_chunk(&chunk[..read]);
        Some(read)
    }

    /// The TS `data` handler: one byte-LF at a time, so a corrupt later frame never erases a
    /// complete native answer or event that preceded it in the same chunk.
    fn handle_chunk(&self, chunk: &[u8]) {
        let mut events: Vec<RecordValue> = Vec::new();
        let mut failed = false;
        {
            let mut state = self.locked();
            if state.broken {
                return;
            }
            let mut offset = 0;
            while offset < chunk.len() {
                let newline = chunk[offset..].iter().position(|&byte| byte == b'\n');
                let end = match newline {
                    Some(index) => offset + index + 1,
                    None => chunk.len(),
                };
                let segment = &chunk[offset..end];
                offset = end;
                let text = match state.decoder.decode(segment) {
                    Ok(text) => text,
                    Err(()) => {
                        failed = true;
                        break;
                    }
                };
                state.buffer.push_str(&text);
                if newline.is_none() {
                    // Still decode the suffix now, so invalid UTF8 fails promptly.
                    break;
                }
                let mut line = std::mem::take(&mut state.buffer);
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
                if let Frame::Failed = state.frame(line, &mut events) {
                    failed = true;
                    break;
                }
            }
        }
        // The callbacks run without the wire lock: a subscriber may call back into the wire.
        for record in events {
            (self.event)(&record);
        }
        if failed {
            self.fail();
        }
    }

    /// `command(command)`: the whole native control response, `None` when the expected answer was
    /// lost, or the local `{kind:'written'}` of a one-way record. A rejected shape never reaches
    /// the native channel.
    pub async fn command(&self, command: &NativeCommand) -> Result<Option<Value>, CoreError> {
        let kind = command
            .0
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // The flat Pi compact/shortcut shapes are rejected before the write, never emulated.
        if kind == "compact" {
            return Err(rejected());
        }
        if kind == "control_request" {
            return self.control(command).await;
        }
        let line = encode(&Value::Object(command.0.clone()))?;
        match self.write_line(&line).await {
            Ok(()) => Ok(Some(written())),
            Err(()) => Err(CoreError::new(CoreErrorCode::HarnessUnknown)),
        }
    }

    /// `control(command)`: the native answer correlated by the nested `response.request_id`.
    /// A supplied string request id is preserved, otherwise one is generated; a duplicate
    /// in-flight id is rejected before the write.
    async fn control(&self, command: &NativeCommand) -> Result<Option<Value>, CoreError> {
        let subtype = command
            .0
            .get("request")
            .and_then(Value::as_object)
            .and_then(|request| request.get("subtype"))
            .is_some_and(Value::is_string);
        let request_id = match command.0.get("request_id") {
            None => None,
            Some(Value::String(request_id)) => Some(request_id.clone()),
            Some(_) => return Err(rejected()),
        };
        if !subtype {
            return Err(rejected());
        }
        let id = request_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        if self.locked().pending.contains_key(&id) {
            return Err(rejected());
        }
        let mut frame = command.0.clone();
        frame.insert("request_id".into(), Value::String(id.clone()));
        let line = encode(&Value::Object(frame))?;
        if self.broken() {
            return Ok(None);
        }
        let (finish, settled) = oneshot::channel();
        {
            let mut state = self.locked();
            if state.broken {
                return Ok(None);
            }
            // The request is registered before the write: a native answer that arrives during the
            // write is not lost.
            state.pending.insert(id, finish);
        }
        // The write is not awaited: the native answer resolves the command, the write only
        // reports the loss of the channel.
        if self.queue(line, None).is_err() {
            // The writer is gone: the channel is lost.
            self.fail();
        }
        Ok(settled.await.ok().flatten())
    }

    /// Closes the channel, once: the pending commands resolve with the answer they already
    /// received or with `None`, then `lost` is told.
    pub fn fail(&self) {
        fail_wire(&self.state, &*self.lost);
    }

    pub fn broken(&self) -> bool {
        self.locked().broken
    }

    /// `child.stdin.end()`, without waiting for a write in flight: `true` once the pipe is closed,
    /// `false` while a write still holds it. A write blocked on a full pipe must never delay the
    /// stop signal, so the caller signals anyway and closes stdin again afterwards.
    pub fn close_stdin_now(&self) -> bool {
        match self.writer.try_lock() {
            Ok(mut slot) => {
                slot.take();
                true
            }
            Err(_) => false,
        }
    }

    /// One JSON line on stdin: the write callback and its `drain` are one `write_all` and one
    /// `flush`, so a frame counts as written once tokio accepted all of it. A channel that breaks
    /// while the write is in flight ends the write with the unknown outcome.
    async fn write_line(&self, line: &str) -> Result<(), ()> {
        if self.broken() {
            return Err(());
        }
        let (done, mut result) = oneshot::channel();
        let mut broken = self.locked().broken_signal.subscribe();
        if self.queue(line.to_owned(), Some(done)).is_err() {
            self.fail();
            return Err(());
        }
        tokio::select! {
            result = &mut result => match result {
                Ok(result) => {
                    if result.is_err() || self.broken() {
                        return Err(());
                    }
                    Ok(())
                }
                Err(_) => {
                    self.fail();
                    Err(())
                }
            },
            // The channel broke before the write finished.
            _ = broken.wait_for(|broken| *broken) => Err(()),
        }
    }

    /// Hands the frame to the writer task, in the order of the commands.
    fn queue(
        &self,
        line: String,
        done: Option<oneshot::Sender<Result<(), ()>>>,
    ) -> Result<(), mpsc::error::SendError<WriteJob>> {
        self.writes.send(WriteJob { line, done })
    }

    fn locked(&self) -> MutexGuard<'_, WireState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl WireState {
    /// One complete native frame: a control response is correlated, every other record is an
    /// event. A frame that breaks the protocol fails the channel.
    fn frame(&mut self, line: String, events: &mut Vec<RecordValue>) -> Frame {
        let Ok(parsed) = serde_json::from_str::<Value>(&line) else {
            return Frame::Failed;
        };
        let Some(record) = parsed.as_object() else {
            return Frame::Failed;
        };
        let Some(kind) = record.get("type").and_then(Value::as_str) else {
            return Frame::Failed;
        };
        if kind == "control_response" {
            let Some(response) = record.get("response").and_then(Value::as_object) else {
                return Frame::Failed;
            };
            let Some(request_id) = response.get("request_id").and_then(Value::as_str) else {
                return Frame::Failed;
            };
            let subtype = response.get("subtype").and_then(Value::as_str);
            if subtype != Some("success") && subtype != Some("error") {
                return Frame::Failed;
            }
            // The whole control_response object is the answer, not its nested response.
            if let Some(finish) = self.pending.remove(request_id) {
                let _ = finish.send(Some(Value::Object(record.clone())));
            }
            return Frame::Ok;
        }
        if kind == "control_request" {
            let request_id = record.get("request_id").is_some_and(Value::is_string);
            let subtype = record
                .get("request")
                .and_then(Value::as_object)
                .and_then(|request| request.get("subtype"))
                .is_some_and(Value::is_string);
            if !request_id || !subtype {
                return Frame::Failed;
            }
        }
        if kind == "control_cancel_request"
            && !record.get("request_id").is_some_and(Value::is_string)
        {
            return Frame::Failed;
        }
        events.push(record.clone());
        Frame::Ok
    }
}

/// `child.stdin.write(line, callback)` and its `drain`: both must complete before the frame
/// counts as written.
async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) -> Result<(), ()> {
    writer.write_all(line.as_bytes()).await.map_err(|_| ())?;
    writer.flush().await.map_err(|_| ())
}

/// The channel break of the TS `fail()`: the pending commands resolve with `None`, then `lost`.
fn fail_wire(state: &Mutex<WireState>, lost: &dyn Fn()) {
    let pending = {
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.broken {
            return;
        }
        state.broken = true;
        state.broken_signal.send_replace(true);
        std::mem::take(&mut state.pending)
    };
    for (_, finish) in pending {
        let _ = finish.send(None);
    }
    lost();
}

/// `encode(record)`: a JSON line, or the TS `harness-rejected` of a value that cannot be
/// serialized.
fn encode(record: &Value) -> Result<String, CoreError> {
    let mut line = serde_json::to_string(record).map_err(|_| rejected())?;
    line.push('\n');
    Ok(line)
}

/// The local outcome of a one-way record: a written frame, never a native receipt.
fn written() -> Value {
    serde_json::json!({ "kind": "written" })
}

fn rejected() -> CoreError {
    CoreError::new(CoreErrorCode::HarnessRejected)
}
