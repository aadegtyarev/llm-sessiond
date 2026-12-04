use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use llm_sessiond_api::{NativeCommand, QuestionReply};
use serde_json::Value;
use tokio::sync::watch;

use crate::events::{
    EventPublisher, Subscriber, Subscription, create_event_publisher, session_view,
};
use crate::harness_registry::HarnessRegistry;
use crate::harness_session::{self, StopStep};
use crate::pending::{Pending, catch_panic, eager, poll_once};
use crate::types::{
    CoreError, CoreErrorCode, CoreEvent, HarnessEvent, PortOutcome, ReplyOutcome, SessionStatus,
    SessionView, ShutdownResult,
};

/// A full native record or the local `{kind: 'written'}`: always a JSON object.
pub type CommandResult = Value;

pub type HarnessEmitter = Arc<dyn Fn(HarnessEvent) + Send + Sync>;

/// `Err` is a TS `throw` from the port.
#[async_trait]
pub trait HarnessPort: Send + Sync {
    async fn start(
        &self,
        session_id: String,
        emit: HarnessEmitter,
    ) -> Result<PortOutcome, CoreError>;
    /// `Ok(None)` means expected-response loss, not a native refusal; a one-way write returns
    /// only local written, unsupported operations may throw `harness-rejected`.
    async fn command(
        &self,
        session_id: &str,
        command: NativeCommand,
    ) -> Result<Option<CommandResult>, CoreError>;
    async fn stop(&self, session_id: &str) -> Result<PortOutcome, CoreError>;
    /// Absent `reply` in TS means rejected; a successful local write is NOT evidence of native
    /// receipt or consumption.
    async fn reply(
        &self,
        _session_id: &str,
        _reply: QuestionReply,
    ) -> Result<ReplyOutcome, CoreError> {
        Ok(ReplyOutcome::Rejected)
    }
}

pub(crate) struct SessionRecord {
    pub(crate) id: String,
    pub(crate) port: Arc<dyn HarnessPort>,
    pub(crate) harness: Option<String>,
    pub(crate) status: SessionStatus,
    pub(crate) generation: u64,
    pub(crate) stop_requested: bool,
    pub(crate) stop_in_flight: bool,
    pub(crate) start_outcome_while_stopping: Option<PortOutcome>,
}

/// The mutable state of a [SessionCore], reachable only through [Shared::with]. It has no access
/// to the publisher: nothing can publish while the state mutex is held.
pub(crate) struct CoreState {
    pub(crate) sessions: Vec<SessionRecord>,
    shutdown: Option<watch::Sender<Option<ShutdownResult>>>,
}

impl CoreState {
    fn new() -> Self {
        CoreState {
            sessions: Vec::new(),
            shutdown: None,
        }
    }

    pub(crate) fn session(&self, session_id: &str) -> Option<&SessionRecord> {
        self.sessions
            .iter()
            .find(|session| session.id == session_id)
    }

    pub(crate) fn session_mut(&mut self, session_id: &str) -> Option<&mut SessionRecord> {
        self.sessions
            .iter_mut()
            .find(|session| session.id == session_id)
    }

    pub(crate) fn assert_open(&self) -> Result<(), CoreError> {
        if self.shutdown.is_some() {
            return Err(closed());
        }
        Ok(())
    }
}

/// What a [SessionCore] shares with the continuations it spawns: the state behind one plain
/// mutex and, outside that mutex, the event publisher.
pub(crate) struct Shared {
    state: Mutex<CoreState>,
    events: EventPublisher,
}

impl Shared {
    fn new() -> Self {
        Shared {
            state: Mutex::new(CoreState::new()),
            events: create_event_publisher(),
        }
    }

    /// The only way to the state. `f` runs under the mutex and only mutates the state and
    /// collects the events to publish into `out`; the guard is released before the collected
    /// events are published, right after `f` returns. The guard therefore never escapes, nothing
    /// is held across an `.await`, and subscribers never run under the mutex: their reentrant Core
    /// calls acquire it in turn. No task can run between `f` returning and the publication on the
    /// `current_thread` runtime, and every TS `publish`/`notify` is the last statement of its
    /// synchronous block, so the event order is the TS one.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut CoreState, &mut Vec<CoreEvent>) -> R) -> R {
        let (result, events) = {
            let mut state = self.locked();
            let mut events = Vec::new();
            (f(&mut state, &mut events), events)
        };
        for event in events {
            self.events.publish(event);
        }
        result
    }

    fn locked(&self) -> MutexGuard<'_, CoreState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn closed() -> CoreError {
    CoreError::new(CoreErrorCode::Closed)
}

fn session_not_found() -> CoreError {
    CoreError::new(CoreErrorCode::SessionNotFound)
}

fn invalid_state() -> CoreError {
    CoreError::new(CoreErrorCode::InvalidState)
}

fn outcome_error(outcome: PortOutcome) -> Option<CoreError> {
    match outcome {
        PortOutcome::Rejected => Some(CoreError::new(CoreErrorCode::HarnessRejected)),
        PortOutcome::Unknown => Some(CoreError::new(CoreErrorCode::HarnessUnknown)),
        PortOutcome::Confirmed => None,
    }
}

pub struct SessionCore {
    shared: Arc<Shared>,
    harnesses: Arc<dyn HarnessRegistry>,
}

impl SessionCore {
    /// Legacy single-port construction: create is allowed without a selector.
    pub fn with_port(port: Arc<dyn HarnessPort>) -> Self {
        SessionCore {
            shared: Arc::new(Shared::new()),
            harnesses: Arc::new(crate::harness_registry::SinglePort { port }),
        }
    }

    pub fn with_registry(registry: Arc<dyn HarnessRegistry>) -> Self {
        SessionCore {
            shared: Arc::new(Shared::new()),
            harnesses: registry,
        }
    }

    pub fn create(
        &self,
        session_id: &str,
        harness: Option<&str>,
    ) -> Result<SessionView, CoreError> {
        self.shared.with(|state, out| {
            state.assert_open()?;
            if state.session(session_id).is_some() {
                return Err(CoreError::new(CoreErrorCode::DuplicateSession));
            }
            // The port is pinned before the create publication; map changes affect future creates only.
            let port = self
                .harnesses
                .resolve(harness)
                .ok_or_else(|| CoreError::new(CoreErrorCode::HarnessRejected))?;
            state.sessions.push(harness_session::create_session_record(
                session_id, port, harness,
            ));
            out.push(CoreEvent::Session {
                session: session_view(state.sessions.last().expect("just pushed")),
            });
            Ok(())
        })?;
        // TS reads the view after the publication (`return sessionView(record)`).
        Ok(self.projection(session_id))
    }

    /// `sessionView(session)` in TS: the current projection without an admission check.
    fn projection(&self, session_id: &str) -> SessionView {
        self.shared.with(|state, _out| {
            session_view(
                state
                    .session(session_id)
                    .expect("sessions are never removed"),
            )
        })
    }

    pub fn get(&self, session_id: &str) -> Result<SessionView, CoreError> {
        self.shared.with(|state, _out| {
            state.assert_open()?;
            Ok(session_view(
                state.session(session_id).ok_or_else(session_not_found)?,
            ))
        })
    }

    pub fn list(&self) -> Result<Vec<SessionView>, CoreError> {
        self.shared.with(|state, _out| {
            state.assert_open()?;
            Ok(state.sessions.iter().map(session_view).collect())
        })
    }

    pub fn subscribe(&self, listener: Subscriber) -> Result<Subscription, CoreError> {
        self.shared.with(|state, _out| state.assert_open())?;
        Ok(self.shared.events.subscribe(listener))
    }

    pub fn start(&self, session_id: &str) -> Pending<Result<SessionView, CoreError>> {
        let prepared = self.shared.with(|state, _out| {
            state.assert_open()?;
            let session = state
                .session_mut(session_id)
                .ok_or_else(session_not_found)?;
            if session.status != SessionStatus::Created || session.stop_in_flight {
                return Err(invalid_state());
            }
            let generation = harness_session::start_prefix(session);
            Ok((Arc::clone(&session.port), generation))
        });
        let (port, generation) = match prepared {
            Err(error) => return Pending::Resolved(Err(error)),
            Ok(prepared) => prepared,
        };
        let shared = Arc::clone(&self.shared);
        let id = session_id.to_owned();
        eager(async move {
            let emit =
                harness_session::harness_emitter(Arc::clone(&shared), id.clone(), generation);
            // The port's own statements before its first await run here, then `starting` is published.
            let mut call = Box::pin(harness_session::call_port(port.start(id.clone(), emit)));
            let first = poll_once(call.as_mut());
            shared.with(|state, out| {
                out.push(CoreEvent::Session {
                    session: session_view(state.session(&id).expect("sessions are never removed")),
                })
            });
            let outcome = match first {
                std::task::Poll::Ready(outcome) => outcome,
                std::task::Poll::Pending => call.await,
            };
            let outcome = shared.with(|state, out| {
                harness_session::finish_start(state, &id, generation, outcome, out)
            })?;
            // TS: `if (!outcome) return sessionView(session); if (outcome.kind !== 'confirmed') throw …`.
            if let Some(error) = outcome.and_then(outcome_error) {
                return Err(error);
            }
            Ok(shared.with(|state, _out| {
                session_view(state.session(&id).expect("sessions are never removed"))
            }))
        })
    }

    pub fn command(
        &self,
        session_id: &str,
        command: NativeCommand,
    ) -> Pending<Result<CommandResult, CoreError>> {
        let prepared = self.shared.with(|state, _out| {
            state.assert_open()?;
            let session = state.session(session_id).ok_or_else(session_not_found)?;
            if session.status != SessionStatus::Running || session.stop_requested {
                return Err(invalid_state());
            }
            Ok(Arc::clone(&session.port))
        });
        let port = match prepared {
            Err(error) => return Pending::Resolved(Err(error)),
            Ok(port) => port,
        };
        let id = session_id.to_owned();
        eager(async move {
            // Only the transport may report loss. Native refusals are ordinary responses.
            match catch_panic(port.command(&id, command)).await {
                Ok(Ok(Some(response))) => Ok(response),
                Ok(Ok(None)) => Err(CoreError::new(CoreErrorCode::HarnessUnknown)),
                Ok(Err(error)) if error.code == CoreErrorCode::HarnessRejected => Err(error),
                Ok(Err(_)) | Err(_) => Err(CoreError::new(CoreErrorCode::HarnessUnknown)),
            }
        })
    }

    /// Reply to a native question, not a new model input. Written is local only.
    pub fn reply(
        &self,
        session_id: &str,
        reply: QuestionReply,
    ) -> Pending<Result<ReplyOutcome, CoreError>> {
        let prepared = self.shared.with(|state, _out| {
            state.assert_open()?;
            let session = state.session(session_id).ok_or_else(session_not_found)?;
            if session.stop_requested
                || !matches!(
                    session.status,
                    SessionStatus::Starting | SessionStatus::Running
                )
            {
                return Err(invalid_state());
            }
            Ok((Arc::clone(&session.port), session.generation))
        });
        let (port, generation) = match prepared {
            Err(error) => return Pending::Resolved(Err(error)),
            Ok(prepared) => prepared,
        };
        let shared = Arc::clone(&self.shared);
        let id = session_id.to_owned();
        eager(async move {
            // Any port throw is unknown, never native consumption.
            let outcome = catch_panic(port.reply(&id, reply))
                .await
                .unwrap_or(Ok(ReplyOutcome::Unknown))
                .unwrap_or(ReplyOutcome::Unknown);
            Ok(shared.with(|state, _out| {
                let session = state.session(&id).expect("sessions are never removed");
                // A late result after stop or a generation change is unknown, never a native receipt.
                if session.generation != generation || session.stop_requested {
                    ReplyOutcome::Unknown
                } else {
                    outcome
                }
            }))
        })
    }

    pub fn stop(&self, session_id: &str) -> Pending<Result<SessionView, CoreError>> {
        enum Prepared {
            Done(Result<(), CoreError>),
            Await {
                port: Arc<dyn HarnessPort>,
                stop_previously_requested: bool,
            },
        }
        let prepared = self.shared.with(|state, out| {
            state.assert_open()?;
            let session = state
                .session_mut(session_id)
                .ok_or_else(session_not_found)?;
            Ok(match harness_session::stop_prefix(session, out) {
                StopStep::Done(outcome) => {
                    Prepared::Done(outcome_error(outcome).map_or(Ok(()), Err))
                }
                StopStep::Await {
                    port,
                    stop_previously_requested,
                } => Prepared::Await {
                    port,
                    stop_previously_requested,
                },
            })
        });
        match prepared {
            Err(error) => Pending::Resolved(Err(error)),
            // A local stop published its event already; the view is read after it, as in TS.
            Ok(Prepared::Done(result)) => {
                Pending::Resolved(result.map(|()| self.projection(session_id)))
            }
            Ok(Prepared::Await {
                port,
                stop_previously_requested,
            }) => {
                let shared = Arc::clone(&self.shared);
                let id = session_id.to_owned();
                eager(async move {
                    let outcome = harness_session::call_port(port.stop(&id)).await;
                    let outcome = shared.with(|state, out| {
                        let session = state.session_mut(&id).expect("sessions are never removed");
                        harness_session::stop_continue(
                            session,
                            stop_previously_requested,
                            outcome,
                            out,
                        )
                    });
                    match outcome_error(outcome) {
                        Some(error) => Err(error),
                        None => Ok(shared.with(|state, _out| {
                            session_view(state.session(&id).expect("sessions are never removed"))
                        })),
                    }
                })
            }
        }
    }

    /// Closes admission synchronously; the single cleanup pass itself is deferred like the TS
    /// microtask (`Promise.resolve().then(...)`): the task is spawned, not polled here. Every call
    /// returns a handle to the one memoized result.
    pub fn shutdown(&self) -> Pending<ShutdownResult> {
        enum Memoized {
            Existing(watch::Receiver<Option<ShutdownResult>>),
            Fresh {
                sender: watch::Sender<Option<ShutdownResult>>,
                receiver: watch::Receiver<Option<ShutdownResult>>,
                sessions: Vec<String>,
            },
        }
        let memoized = self.shared.with(|state, _out| match &state.shutdown {
            Some(sender) => Memoized::Existing(sender.subscribe()),
            None => {
                let (sender, receiver) = watch::channel(None);
                state.shutdown = Some(sender.clone());
                // Admission is closed from here on, so no session can be added to this list.
                let sessions = state
                    .sessions
                    .iter()
                    .map(|session| session.id.clone())
                    .collect();
                Memoized::Fresh {
                    sender,
                    receiver,
                    sessions,
                }
            }
        });
        match memoized {
            Memoized::Existing(receiver) => Pending::Shared(receiver),
            Memoized::Fresh {
                sender,
                receiver,
                sessions,
            } => {
                let shared = Arc::clone(&self.shared);
                tokio::spawn(async move {
                    let _ = sender.send(Some(harness_session::stop_all(shared, sessions).await));
                });
                Pending::Shared(receiver)
            }
        }
    }
}
