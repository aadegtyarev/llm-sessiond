use std::sync::Arc;

use async_trait::async_trait;
use llm_sessiond_api::{NativeCommand, QuestionReply};
use serde_json::Value;
use tokio::sync::watch;

use crate::events::{
    EventPublisher, Subscriber, Subscription, create_event_publisher, session_view,
};
use crate::harness_registry::HarnessRegistry;
use crate::harness_session::{self, StopStep};
use crate::lock::CoreLock;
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

pub(crate) struct CoreState {
    pub(crate) sessions: Vec<SessionRecord>,
    pub(crate) publisher: EventPublisher,
    shutdown: Option<watch::Sender<Option<ShutdownResult>>>,
}

impl CoreState {
    pub(crate) fn new() -> Self {
        CoreState {
            sessions: Vec::new(),
            publisher: create_event_publisher(),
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

    pub(crate) fn publish(&self, event: CoreEvent) {
        self.publisher.publish(event);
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
    lock: Arc<CoreLock>,
    harnesses: Arc<dyn HarnessRegistry>,
}

impl SessionCore {
    /// Legacy single-port construction: create is allowed without a selector.
    pub fn with_port(port: Arc<dyn HarnessPort>) -> Self {
        SessionCore {
            lock: Arc::new(CoreLock::new(CoreState::new())),
            harnesses: Arc::new(crate::harness_registry::SinglePort { port }),
        }
    }

    pub fn with_registry(registry: Arc<dyn HarnessRegistry>) -> Self {
        SessionCore {
            lock: Arc::new(CoreLock::new(CoreState::new())),
            harnesses: registry,
        }
    }

    pub fn create(
        &self,
        session_id: &str,
        harness: Option<&str>,
    ) -> Result<SessionView, CoreError> {
        self.lock.with(|state| {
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
            let view = session_view(state.sessions.last().expect("just pushed"));
            state.publish(CoreEvent::Session {
                session: view.clone(),
            });
            Ok(view)
        })
    }

    pub fn get(&self, session_id: &str) -> Result<SessionView, CoreError> {
        self.lock.with(|state| {
            state.assert_open()?;
            Ok(session_view(
                state.session(session_id).ok_or_else(session_not_found)?,
            ))
        })
    }

    pub fn list(&self) -> Result<Vec<SessionView>, CoreError> {
        self.lock.with(|state| {
            state.assert_open()?;
            Ok(state.sessions.iter().map(session_view).collect())
        })
    }

    pub fn subscribe(&self, listener: Subscriber) -> Result<Subscription, CoreError> {
        self.lock.with(|state| {
            state.assert_open()?;
            Ok(state.publisher.subscribe(listener))
        })
    }

    pub fn start(&self, session_id: &str) -> Pending<Result<SessionView, CoreError>> {
        let prepared = self.lock.with(|state| {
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
        let lock = Arc::clone(&self.lock);
        let id = session_id.to_owned();
        eager(async move {
            let emit = harness_session::harness_emitter(Arc::clone(&lock), id.clone(), generation);
            // The port's own statements before its first await run here, then `starting` is published.
            let mut call = Box::pin(harness_session::call_port(port.start(id.clone(), emit)));
            let first = poll_once(call.as_mut());
            lock.with(|state| {
                state.publish(CoreEvent::Session {
                    session: session_view(state.session(&id).expect("sessions are never removed")),
                })
            });
            let outcome = match first {
                std::task::Poll::Ready(outcome) => outcome,
                std::task::Poll::Pending => call.await,
            };
            lock.with(|state| harness_session::finish_start(state, &id, generation, outcome))
        })
    }

    pub fn command(
        &self,
        session_id: &str,
        command: NativeCommand,
    ) -> Pending<Result<CommandResult, CoreError>> {
        let prepared = self.lock.with(|state| {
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
        let prepared = self.lock.with(|state| {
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
        let lock = Arc::clone(&self.lock);
        let id = session_id.to_owned();
        eager(async move {
            // Any port throw is unknown, never native consumption.
            let outcome = catch_panic(port.reply(&id, reply))
                .await
                .unwrap_or(Ok(ReplyOutcome::Unknown))
                .unwrap_or(ReplyOutcome::Unknown);
            Ok(lock.with(|state| {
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
            Done(Result<SessionView, CoreError>),
            Await {
                port: Arc<dyn HarnessPort>,
                stop_previously_requested: bool,
            },
        }
        let prepared = self.lock.with(|state| {
            state.assert_open()?;
            let CoreState {
                sessions,
                publisher,
                ..
            } = state;
            let session = sessions
                .iter_mut()
                .find(|session| session.id == session_id)
                .ok_or_else(session_not_found)?;
            Ok(match harness_session::stop_prefix(session, publisher) {
                StopStep::Done(PortOutcome::Confirmed) => Prepared::Done(Ok(session_view(session))),
                StopStep::Done(outcome) => {
                    Prepared::Done(Err(outcome_error(outcome).expect("unconfirmed outcome")))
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
        let prepared = match prepared {
            Err(error) => return Pending::Resolved(Err(error)),
            Ok(prepared) => prepared,
        };
        match prepared {
            Prepared::Done(result) => Pending::Resolved(result),
            Prepared::Await {
                port,
                stop_previously_requested,
            } => {
                let lock = Arc::clone(&self.lock);
                let id = session_id.to_owned();
                eager(async move {
                    let outcome = harness_session::call_port(port.stop(&id)).await;
                    lock.with(|state| {
                        let CoreState {
                            sessions,
                            publisher,
                            ..
                        } = state;
                        let session = sessions
                            .iter_mut()
                            .find(|session| session.id == id)
                            .expect("sessions are never removed");
                        let outcome = harness_session::stop_continue(
                            session,
                            stop_previously_requested,
                            outcome,
                            publisher,
                        );
                        match outcome_error(outcome) {
                            Some(error) => Err(error),
                            None => Ok(session_view(session)),
                        }
                    })
                })
            }
        }
    }

    pub fn shutdown(&self) -> Pending<ShutdownResult> {
        let (pending, pass) = self.lock.with(|state| {
            if let Some(sender) = &state.shutdown {
                return (Pending::Shared(sender.subscribe()), None);
            }
            let (sender, receiver) = watch::channel(None);
            state.shutdown = Some(sender.clone());
            let sessions: Vec<String> = state
                .sessions
                .iter()
                .map(|session| session.id.clone())
                .collect();
            (Pending::Shared(receiver), Some((sender, sessions)))
        });
        if let Some((sender, sessions)) = pass {
            let lock = Arc::clone(&self.lock);
            let _ = eager(async move {
                let _ = sender.send(Some(harness_session::stop_all(lock, sessions).await));
            });
        }
        pending
    }
}
