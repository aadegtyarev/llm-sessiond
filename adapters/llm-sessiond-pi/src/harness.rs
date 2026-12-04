//! The Pi `HarnessPort`: `pi-harness.ts`.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use llm_sessiond_api::{NativeCommand, QuestionReply};
use llm_sessiond_core::{
    CommandResult, CoreError, HarnessEmitter, HarnessEvent, HarnessPort, InteractionEvent,
    PortOutcome, ReplyOutcome,
};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

use crate::process::{PiExit, PiLaunch, launch_pi};
use crate::questions::{PiQuestions, UiWrite};
use crate::wire::{PiWire, RecordValue, create_pi_wire};

/// A trusted Native Pi 1.5 launch behind the core's port; text is RPC data, never shell arguments.
pub struct PiHarness {
    launch: PiLaunch,
    stop_deadline: Duration,
    /// One owned child per started session id; a session is never removed.
    sessions: Mutex<HashMap<String, Arc<PiSession>>>,
}

/// `createPiHarness(config)`: the default stop deadline is 5000 ms and it must be finite and
/// greater than zero, or the harness is refused with `invalid deadline`.
pub fn create_pi_harness(config: PiLaunch) -> Result<Arc<dyn HarnessPort>, String> {
    let stop_deadline_ms = config.stop_deadline_ms.unwrap_or(5_000.0);
    if !stop_deadline_ms.is_finite() || stop_deadline_ms <= 0.0 {
        return Err("invalid deadline".into());
    }
    Ok(Arc::new(PiHarness {
        // A huge but finite deadline is not representable as a duration and must not panic; the
        // TS `setTimeout` overflows to about one millisecond there, so the stop resolves
        // `unknown` instead of waiting for an exit that may never come.
        stop_deadline: Duration::try_from_secs_f64(stop_deadline_ms / 1_000.0)
            .unwrap_or(Duration::from_millis(1)),
        launch: config,
        sessions: Mutex::new(HashMap::new()),
    }))
}

#[async_trait]
impl HarnessPort for PiHarness {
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
            // A child that could not be spawned is an unknown outcome.
            let owned = match PiSession::launch(&self.launch, emit) {
                Ok(owned) => owned,
                Err(_) => return Ok(PortOutcome::Unknown),
            };
            sessions.insert(session_id, Arc::clone(&owned));
            owned
        };
        // Readiness needs a correlated successful get_state with object data, not the spawn.
        let response = owned.wire().command("get_state", RecordValue::new()).await;
        let ready = response.as_ref().is_some_and(|response| {
            response.get("success") == Some(&Value::Bool(true))
                && response.get("data").is_some_and(Value::is_object)
        });
        if !ready {
            return Ok(PortOutcome::Unknown);
        }
        owned.ready.store(true, Ordering::SeqCst);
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
        let Some(owned) = self.owned(session_id).filter(|owned| owned.is_ready()) else {
            // Not ready: the transport lost the expected response, not a native refusal.
            return Ok(None);
        };
        let kind = command
            .0
            .get("type")
            .and_then(Value::as_str)
            .expect("a native command has a string type")
            .to_owned();
        // Type and parameters go through without allowlist or defaults; the whole response comes back.
        Ok(owned.wire().command(&kind, command.0).await)
    }

    async fn reply(
        &self,
        session_id: &str,
        reply: QuestionReply,
    ) -> Result<ReplyOutcome, CoreError> {
        let Some(owned) = self.owned(session_id) else {
            return Ok(ReplyOutcome::Rejected);
        };
        if owned.wire().broken() || owned.exit.exited() {
            return Ok(ReplyOutcome::Unknown);
        }
        Ok(owned.questions().reply(&reply).await)
    }

    async fn stop(&self, session_id: &str) -> Result<PortOutcome, CoreError> {
        match self.owned(session_id) {
            Some(owned) => Ok(owned.stop(self.stop_deadline).await),
            None => Ok(PortOutcome::Rejected),
        }
    }
}

impl PiHarness {
    fn owned(&self, session_id: &str) -> Option<Arc<PiSession>> {
        self.locked().get(session_id).cloned()
    }

    fn locked(&self) -> MutexGuard<'_, HashMap<String, Arc<PiSession>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One session's child: its emitter, its wire, its question router and the flags that gate them.
struct PiSession {
    emit: HarnessEmitter,
    exit: Arc<PiExit>,
    /// Bound right after the spawn: the wire's callbacks need the router and the router the wire.
    wire: OnceLock<Arc<PiWire<ChildStdout, ChildStdin>>>,
    questions: OnceLock<Arc<PiQuestions>>,
    /// Set by stop: nothing is published and nothing is ready from here on.
    stopping: AtomicBool,
    ready: AtomicBool,
}

impl PiSession {
    fn launch(config: &PiLaunch, emit: HarnessEmitter) -> io::Result<Arc<Self>> {
        let process = launch_pi(config)?;
        let session = Arc::new(PiSession {
            emit,
            exit: Arc::clone(&process.exit),
            wire: OnceLock::new(),
            questions: OnceLock::new(),
            stopping: AtomicBool::new(false),
            ready: AtomicBool::new(false),
        });
        let questions = PiQuestions::new(
            {
                let session = Arc::clone(&session);
                move |event: InteractionEvent| session.publish(event.into())
            },
            {
                let session = Arc::clone(&session);
                Arc::new(move |record| {
                    let wire = Arc::clone(session.wire());
                    Box::pin(async move { wire.write(&record).await })
                        as Pin<Box<dyn Future<Output = ReplyOutcome> + Send>>
                }) as UiWrite
            },
        );
        let _ = session.questions.set(Arc::new(questions));
        let wire = create_pi_wire(
            process.stdout,
            process.stdin,
            {
                let session = Arc::clone(&session);
                move |record| session.on_record(record)
            },
            {
                let session = Arc::clone(&session);
                move || session.questions().invalidate()
            },
        );
        let _ = session.wire.set(Arc::clone(&wire));
        tokio::spawn({
            let wire = Arc::clone(&wire);
            async move { wire.read_stdout().await }
        });
        tokio::spawn(drain_stderr(process.stderr));
        // The TS wire fails on the child's `exit` and `close` events.
        tokio::spawn({
            let (exit, wire) = (Arc::clone(&process.exit), Arc::clone(&wire));
            async move {
                exit.observed().await;
                wire.fail();
            }
        });
        Ok(session)
    }

    fn wire(&self) -> &Arc<PiWire<ChildStdout, ChildStdin>> {
        self.wire.get().expect("bound by launch")
    }

    fn questions(&self) -> &Arc<PiQuestions> {
        self.questions.get().expect("bound by launch")
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
            && !self.stopping.load(Ordering::SeqCst)
            && !self.wire().broken()
            && !self.exit.exited()
    }

    fn publish(&self, event: HarnessEvent) {
        if !self.stopping.load(Ordering::SeqCst) && !self.wire().broken() {
            (self.emit)(event);
        }
    }

    /// The wire's `event`: whitelisted observations and assistant text deltas. Thinking, stderr
    /// and raw RPC never become display.
    fn on_record(&self, record: &RecordValue) {
        self.questions().event(record);
        let text = record
            .get("assistantMessageEvent")
            .and_then(crate::wire::object)
            .filter(|delta| {
                delta.get("type").and_then(Value::as_str) == Some("text_delta")
                    && delta.get("delta").is_some_and(Value::is_string)
            })
            .and_then(|delta| delta.get("delta"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if record.get("type").and_then(Value::as_str) == Some("message_update")
            && let Some(text) = text
        {
            self.publish(HarnessEvent::Text { text });
        }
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

/// `child.stderr.resume()`: read to the end and discard.
async fn drain_stderr(mut stderr: ChildStderr) {
    let mut sink = [0u8; 4096];
    loop {
        match stderr.read(&mut sink).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}
