//! The Claude Code `HarnessPort`: `claude-harness.ts`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use llm_sessiond_api::NativeCommand;
use llm_sessiond_core::{
    CommandResult, CoreError, CoreErrorCode, HarnessEmitter, HarnessEvent, HarnessPort, PortOutcome,
};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::events::{ClaudeEvents, create_claude_events};
use crate::process::{ClaudeExit, ClaudeLaunch, launch_claude};
use crate::wire::{ClaudeWire, RecordValue, claude_object, create_claude_wire};

/// The wire of a live session: the child's stdout and stdin behind one type.
type SessionWire =
    ClaudeWire<Box<dyn AsyncRead + Unpin + Send>, Box<dyn AsyncWrite + Unpin + Send>>;

/// A trusted Native Claude Code launch behind the core's port; the native stream is JSONL on the
/// child's own pipes, never shell arguments.
pub struct ClaudeHarness {
    launch: ClaudeLaunch,
    stop_deadline: Duration,
    /// One owned child per started session id; a session is never removed.
    sessions: Mutex<HashMap<String, Arc<ClaudeSession>>>,
}

/// `createClaudeHarness(config)`: the default stop deadline is 5000 ms and it must be finite and
/// greater than zero, or the harness is refused with `invalid deadline`.
pub fn create_claude_harness(config: ClaudeLaunch) -> Result<Arc<dyn HarnessPort>, String> {
    let stop_deadline_ms = config.stop_deadline_ms.unwrap_or(5_000.0);
    if !stop_deadline_ms.is_finite() || stop_deadline_ms <= 0.0 {
        return Err("invalid deadline".into());
    }
    Ok(Arc::new(ClaudeHarness {
        // An unrepresentable deadline overflows to about one millisecond, as the TS `setTimeout`
        // does: the stop resolves unknown instead of waiting for an exit forever.
        stop_deadline: Duration::try_from_secs_f64(stop_deadline_ms / 1_000.0)
            .unwrap_or(Duration::from_millis(1)),
        launch: config,
        sessions: Mutex::new(HashMap::new()),
    }))
}

#[async_trait]
impl HarnessPort for ClaudeHarness {
    async fn start(
        &self,
        session_id: String,
        emit: HarnessEmitter,
    ) -> Result<PortOutcome, CoreError> {
        let owned = {
            let mut sessions = self.locked();
            if sessions.contains_key(&session_id) {
                return Ok(PortOutcome::Rejected);
            }
            // A child that could not be spawned is an unknown outcome; the session is kept, like
            // the `close` event node emits after a failed spawn.
            let owned = ClaudeSession::launch(&self.launch, emit);
            sessions.insert(session_id, Arc::clone(&owned));
            owned
        };
        // The reader and all loss/exit observers are installed before the first write.
        let answer = owned
            .wire()
            .command(&initialize_command())
            .await
            .unwrap_or(None);
        let Some(answer) = answer else {
            return Ok(PortOutcome::Unknown);
        };
        let response = answer.get("response").and_then(claude_object);
        if response
            .and_then(|response| response.get("subtype"))
            .and_then(Value::as_str)
            == Some("error")
        {
            return Ok(PortOutcome::Rejected);
        }
        owned.set_ready();
        Ok(if owned.is_ready() {
            PortOutcome::Confirmed
        } else {
            PortOutcome::Unknown
        })
    }

    async fn command(
        &self,
        session_id: &str,
        command: NativeCommand,
    ) -> Result<Option<CommandResult>, CoreError> {
        let kind = command
            .0
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(owned) = self.owned(session_id).filter(|owned| owned.is_ready()) else {
            // Not ready: the transport lost the expected response, not a native refusal.
            if kind == "control_request" {
                return Ok(None);
            }
            return Err(CoreError::new(CoreErrorCode::HarnessUnknown));
        };
        owned.wire().command(&command).await
    }

    async fn stop(&self, session_id: &str) -> Result<PortOutcome, CoreError> {
        match self.owned(session_id) {
            Some(owned) => Ok(owned.stop(self.stop_deadline).await),
            None => Ok(PortOutcome::Rejected),
        }
    }
}

impl ClaudeHarness {
    fn owned(&self, session_id: &str) -> Option<Arc<ClaudeSession>> {
        self.locked().get(session_id).cloned()
    }

    fn locked(&self) -> MutexGuard<'_, HashMap<String, Arc<ClaudeSession>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The readiness request of the TS harness: the native `initialize` of the start handshake.
fn initialize_command() -> NativeCommand {
    let mut request = Map::new();
    request.insert("subtype".into(), Value::String("initialize".into()));
    request.insert("hooks".into(), Value::Null);
    let mut command = Map::new();
    command.insert("type".into(), Value::String("control_request".into()));
    command.insert("request".into(), Value::Object(request));
    NativeCommand(command)
}

/// One session's child: its emitter, its wire, its display and the flags that gate them.
struct ClaudeSession {
    emit: HarnessEmitter,
    /// Bound right after the spawn: the display's emitter needs the session and the session the
    /// display.
    events: OnceLock<ClaudeEvents>,
    wire: OnceLock<Arc<SessionWire>>,
    exit: Arc<ClaudeExit>,
    /// Set by stop: nothing is published and nothing is ready from here on.
    stopping: AtomicBool,
    ready: AtomicBool,
}

impl ClaudeSession {
    /// `session(emit)`: the child, its exit tracker, its display and its wire. A child that could
    /// not be spawned is a session whose channel is already lost and whose exit is observed.
    fn launch(config: &ClaudeLaunch, emit: HarnessEmitter) -> Arc<Self> {
        let process = launch_claude(config);
        let exit = match &process {
            Ok(process) => Arc::clone(&process.exit),
            Err(_) => ClaudeExit::spawn_failed(),
        };
        let session = Arc::new(ClaudeSession {
            emit,
            events: OnceLock::new(),
            wire: OnceLock::new(),
            exit,
            stopping: AtomicBool::new(false),
            ready: AtomicBool::new(false),
        });
        let events = create_claude_events({
            let session = Arc::clone(&session);
            move |event| session.publish(event)
        });
        let _ = session.events.set(events);
        match process {
            Ok(process) => {
                let wire = create_claude_wire(
                    Box::new(process.stdout) as Box<dyn AsyncRead + Unpin + Send>,
                    Box::new(process.stdin) as Box<dyn AsyncWrite + Unpin + Send>,
                    {
                        let session = Arc::clone(&session);
                        move |record| session.on_record(record)
                    },
                    {
                        let session = Arc::clone(&session);
                        move || session.display().clear()
                    },
                );
                let _ = session.wire.set(Arc::clone(&wire));
                tokio::spawn({
                    let wire = Arc::clone(&wire);
                    async move { wire.read_stdout().await }
                });
                tokio::spawn(drain_stderr(process.stderr, Arc::clone(&wire)));
                // The TS wire fails on the child's `exit` and `close` events.
                tokio::spawn({
                    let (exit, wire) = (Arc::clone(&process.exit), Arc::clone(&wire));
                    async move {
                        exit.observed().await;
                        wire.fail();
                    }
                });
            }
            Err(_) => {
                let wire = create_claude_wire(
                    Box::new(tokio::io::empty()) as Box<dyn AsyncRead + Unpin + Send>,
                    Box::new(tokio::io::sink()) as Box<dyn AsyncWrite + Unpin + Send>,
                    {
                        let session = Arc::clone(&session);
                        move |record| session.on_record(record)
                    },
                    {
                        let session = Arc::clone(&session);
                        move || session.display().clear()
                    },
                );
                let _ = session.wire.set(Arc::clone(&wire));
                // The spawn failure lost the channel at once.
                wire.fail();
            }
        }
        session
    }

    fn wire(&self) -> &Arc<SessionWire> {
        self.wire.get().expect("bound by launch")
    }

    fn display(&self) -> &ClaudeEvents {
        self.events.get().expect("bound by launch")
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
            && !self.stopping.load(Ordering::SeqCst)
            && !self.wire().broken()
            && !self.exit.exited()
    }

    fn set_ready(&self) {
        self.ready.store(true, Ordering::SeqCst);
    }

    /// The display's emitter: a stopped or lost channel publishes nothing.
    fn publish(&self, event: HarnessEvent) {
        if !self.stopping.load(Ordering::SeqCst) && !self.wire().broken() {
            (self.emit)(event);
        }
    }

    /// The wire's `event`: the native records of one stream.
    fn on_record(&self, record: &RecordValue) {
        self.display().event(&Value::Object(record.clone()));
    }

    /// Stop closes the route and keeps the child for the explicit cleanup: stdin ends and SIGTERM
    /// goes to it; only an observed exit confirms.
    async fn stop(&self, deadline: Duration) -> PortOutcome {
        self.stopping.store(true, Ordering::SeqCst);
        self.wire().fail();
        // stdin ends before the signal, as in TS, but never waits: a write blocked on a full pipe
        // must not delay the signal of our own child.
        let closed = self.wire().close_stdin_now();
        let outcome = self.exit.stop(deadline).await;
        if !closed {
            self.wire().close_stdin_now();
        }
        outcome
    }
}

/// `child.stderr.resume()`: read to the end and discard; a read error loses the channel.
async fn drain_stderr(mut stderr: tokio::process::ChildStderr, wire: Arc<SessionWire>) {
    let mut sink = [0u8; 4096];
    loop {
        match stderr.read(&mut sink).await {
            Ok(0) => return,
            Ok(_) => {}
            Err(_) => {
                wire.fail();
                return;
            }
        }
    }
}
