//! The Pi RPC channel: `pi-wire.ts`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use llm_sessiond_core::ReplyOutcome;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use uuid::Uuid;

/// A decoded JSONL record: always a plain JSON object (the TS `RecordValue`).
pub type RecordValue = Map<String, Value>;

const READ_CHUNK: usize = 8 * 1024;

/// `object(value)`: the plain object itself, or `None` where TS substitutes an empty record: null,
/// arrays and every primitive have no fields.
pub fn object(value: &Value) -> Option<&RecordValue> {
    value.as_object()
}

/// Creates the wire over the child's stdout and stdin. `event` receives every record that is not a
/// response, `lost` runs once when the channel breaks. Neither callback runs under a wire lock.
pub fn create_pi_wire<R, W>(
    reader: R,
    writer: W,
    event: impl Fn(&RecordValue) + Send + Sync + 'static,
    lost: impl Fn() + Send + Sync + 'static,
) -> Arc<PiWire<R, W>> {
    Arc::new(PiWire {
        reader: AsyncMutex::new(reader),
        writer: AsyncMutex::new(Some(writer)),
        state: Mutex::new(WireState {
            broken: false,
            undecoded: Vec::new(),
            buffer: String::new(),
            pending: HashMap::new(),
            writes: HashMap::new(),
            next_write_id: 0,
        }),
        event: Arc::new(event),
        lost: Arc::new(lost),
    })
}

/// One JSONL channel to a child: strict streaming UTF-8 in, line framing, response correlation
/// by id, and stdin backpressure. `R` is the child's stdout, `W` its stdin.
pub struct PiWire<R, W> {
    reader: AsyncMutex<R>,
    /// `None` once a stop closed stdin.
    writer: AsyncMutex<Option<W>>,
    state: Mutex<WireState>,
    event: Arc<dyn Fn(&RecordValue) + Send + Sync>,
    lost: Arc<dyn Fn() + Send + Sync>,
}

struct WireState {
    broken: bool,
    /// The bytes of a UTF-8 sequence cut by a chunk boundary; they precede the next chunk.
    undecoded: Vec<u8>,
    /// Decoded text after the last newline.
    buffer: String,
    pending: HashMap<String, PendingRequest>,
    /// UI writes in flight, finished by [`PiWire::fail`].
    writes: HashMap<u64, oneshot::Sender<()>>,
    next_write_id: u64,
}

struct PendingRequest {
    command: String,
    /// A whole response that arrived before its write completed, kept for the write callback.
    response: Option<Value>,
    written: bool,
    finish: oneshot::Sender<Option<Value>>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> PiWire<R, W> {
    /// Reads stdout to its end; EOF and read errors fail the wire (the TS `end` and `error`
    /// events). One caller at a time.
    pub async fn read_stdout(&self) {
        while self.read_chunk().await.is_some() {}
    }

    /// Reads one chunk of stdout and handles every complete line in it, the TS `data` event, and
    /// returns the chunk length. `None`: the stream ended or failed to read and the wire failed.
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
            self.fail();
            return None;
        }
        self.handle_chunk(&chunk[..read]);
        Some(read)
    }

    fn handle_chunk(&self, chunk: &[u8]) {
        let lines = {
            let mut state = self.locked();
            if state.broken {
                return;
            }
            if !state.decode(chunk) {
                drop(state);
                self.fail();
                return;
            }
            state.take_lines()
        };
        for line in &lines {
            if self.broken() {
                break;
            }
            self.handle_line(line);
        }
    }

    fn handle_line(&self, line: &str) {
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            self.fail();
            return;
        };
        // A non-object parses to the TS empty record, which has no string `type`.
        let Some(record) = object(&parsed) else {
            self.fail();
            return;
        };
        let Some(kind) = record.get("type").and_then(Value::as_str) else {
            self.fail();
            return;
        };
        if kind != "response" {
            (self.event)(record);
            return;
        }
        let string_field = |name: &str| record.get(name).and_then(Value::as_str);
        let (Some(id), Some(command)) = (string_field("id"), string_field("command")) else {
            self.fail();
            return;
        };
        if !record.get("success").is_some_and(Value::is_boolean) {
            self.fail();
            return;
        }
        let mut state = self.locked();
        if state.broken {
            return;
        }
        let Some(request) = state.pending.get_mut(id) else {
            // Late or unrelated replies never claim a newer command.
            return;
        };
        if request.command != command {
            drop(state);
            self.fail();
            return;
        }
        if request.response.is_some() {
            // One response per command.
            drop(state);
            self.fail();
            return;
        }
        request.response = Some(Value::Object(record.clone()));
        if request.written {
            let request = state.pending.remove(id).expect("present above");
            let _ = request.finish.send(request.response);
        }
    }

    /// `command(type, data)`: the whole native response, or `None` when the channel was lost
    /// before it arrived. Resolves only once the request was written to stdin and the response
    /// was received, in either order; a response received before a later loss is still returned.
    /// No deadline: waiting never breaks the channel.
    pub async fn command(&self, command: &str, data: RecordValue) -> Option<Value> {
        // The id exists before the write and overrides any `id` or `type` the caller passed.
        let id = Uuid::new_v4().to_string();
        let mut frame = data;
        frame.insert("type".into(), Value::String(command.to_owned()));
        frame.insert("id".into(), Value::String(id.clone()));
        let (finish, mut settled) = oneshot::channel();
        {
            let mut state = self.locked();
            if state.broken {
                return None;
            }
            state.pending.insert(
                id.clone(),
                PendingRequest {
                    command: command.to_owned(),
                    response: None,
                    written: false,
                    finish,
                },
            );
        }
        let line = json_line(&Value::Object(frame));
        let written = self.send_command(&id, &line);
        tokio::pin!(written);
        tokio::select! {
            response = &mut settled => response.ok().flatten(),
            // The write completed; from here only the response or a loss can finish the command.
            _ = &mut written => settled.await.ok().flatten(),
        }
    }

    /// UI responses have no command ACK: `written` once the local write completed, `unknown` when
    /// the channel broke first. A written frame is not evidence of native receipt or consumption.
    pub async fn write(&self, record: &RecordValue) -> ReplyOutcome {
        let (lost, mut lost_rx) = oneshot::channel();
        let write_id = {
            let mut state = self.locked();
            if state.broken {
                return ReplyOutcome::Unknown;
            }
            let write_id = state.next_write_id;
            state.next_write_id += 1;
            state.writes.insert(write_id, lost);
            write_id
        };
        let line = json_line(&Value::Object(record.clone()));
        let sent = self.send_line(&line);
        tokio::pin!(sent);
        tokio::select! {
            // A loss that already happened wins over a write that completed meanwhile.
            biased;
            _ = &mut lost_rx => ReplyOutcome::Unknown,
            sent = &mut sent => {
                self.locked().writes.remove(&write_id);
                match sent {
                    // `send_line` failed the wire itself.
                    Err(()) => ReplyOutcome::Unknown,
                    Ok(()) if self.broken() => ReplyOutcome::Unknown,
                    Ok(()) => ReplyOutcome::Written,
                }
            }
        }
    }

    /// Closes the channel, once: pending commands resolve with a response they already received
    /// or with `None`, pending UI writes with unknown, then `lost` is told.
    pub fn fail(&self) {
        let (requests, writes) = {
            let mut state = self.locked();
            if state.broken {
                return;
            }
            state.broken = true;
            (
                std::mem::take(&mut state.pending),
                std::mem::take(&mut state.writes),
            )
        };
        for (_, request) in requests {
            let _ = request.finish.send(request.response);
        }
        for (_, lost) in writes {
            let _ = lost.send(());
        }
        (self.lost)();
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

    /// One JSON line on stdin. The TS write callback and its `drain` are one `write_all`, so a
    /// frame is written once tokio accepted all of it; writes never interleave.
    async fn send_line(&self, line: &str) -> Result<(), ()> {
        let result = {
            let mut slot = self.writer.lock().await;
            match slot.as_mut() {
                Some(writer) => writer.write_all(line.as_bytes()).await.map_err(|_| ()),
                None => Err(()),
            }
        };
        if result.is_err() {
            self.fail();
        }
        result
    }

    async fn send_command(&self, id: &str, line: &str) {
        if self.send_line(line).await.is_err() {
            return;
        }
        let mut state = self.locked();
        // A loss already resolved and removed a command it found pending.
        if let Some(request) = state.pending.get_mut(id) {
            match request.response.take() {
                // The response arrived before the write completed.
                Some(response) => {
                    let request = state.pending.remove(id).expect("present above");
                    let _ = request.finish.send(Some(response));
                }
                None => request.written = true,
            }
        }
    }

    fn locked(&self) -> MutexGuard<'_, WireState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl WireState {
    /// `TextDecoder('utf-8', { fatal: true, ignoreBOM: true })` chunk by chunk: the valid prefix
    /// is decoded, a sequence cut at the end waits for the next chunk, an invalid byte is an
    /// error. `false` is that error.
    fn decode(&mut self, chunk: &[u8]) -> bool {
        self.undecoded.extend_from_slice(chunk);
        match std::str::from_utf8(&self.undecoded) {
            Ok(text) => {
                self.buffer.push_str(text);
                self.undecoded.clear();
                true
            }
            Err(error) => {
                let Some(_) = error.error_len() else {
                    let valid = error.valid_up_to();
                    let text = std::str::from_utf8(&self.undecoded[..valid])
                        .expect("from_utf8 validated this prefix");
                    self.buffer.push_str(text);
                    self.undecoded.drain(..valid);
                    return true;
                };
                false
            }
        }
    }

    /// The complete lines of the buffer, each without its `\n` and one trailing `\r`.
    fn take_lines(&mut self) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(end) = self.buffer.find('\n') {
            let mut line: String = self.buffer.drain(..end + 1).collect();
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
            lines.push(line);
        }
        lines
    }
}

fn json_line(record: &Value) -> String {
    let mut line = serde_json::to_string(record).expect("a JSON value always serializes");
    line.push('\n');
    line
}
