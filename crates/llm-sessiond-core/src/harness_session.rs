use std::sync::Arc;

use crate::core::{CoreState, HarnessEmitter, HarnessPort, SessionRecord};
use crate::events::{EventPublisher, accept_harness_event, session_view};
use crate::lock::CoreLock;
use crate::pending::catch_panic;
use crate::types::{
    CoreError, CoreErrorCode, CoreEvent, PortOutcome, SessionStatus, SessionView, ShutdownResult,
};

pub(crate) fn create_session_record(
    id: &str,
    port: Arc<dyn HarnessPort>,
    harness: Option<&str>,
) -> SessionRecord {
    SessionRecord {
        id: id.to_owned(),
        port,
        harness: harness.map(str::to_owned),
        status: SessionStatus::Created,
        generation: 0,
        stop_requested: false,
        stop_in_flight: false,
        start_outcome_while_stopping: None,
    }
}

/// The emitter handed to a port start: harness events pass the generation/status/stop gates and
/// reach subscribers with the Core-side `sessionId`.
pub(crate) fn harness_emitter(
    lock: Arc<CoreLock>,
    session_id: String,
    generation: u64,
) -> HarnessEmitter {
    Arc::new(move |event| {
        lock.with(|state| {
            let Some(session) = state.session(&session_id) else {
                return;
            };
            accept_harness_event(session, generation, event, &|event| state.publish(event));
        })
    })
}

pub(crate) fn start_prefix(session: &mut SessionRecord) -> u64 {
    session.status = SessionStatus::Starting;
    session.generation
}

/// The statements after `await port.start(...)`: `Ok` is the view, `Err` the thrown CoreError.
pub(crate) fn finish_start(
    state: &mut CoreState,
    session_id: &str,
    generation: u64,
    outcome: PortOutcome,
) -> Result<SessionView, CoreError> {
    let session = state
        .session_mut(session_id)
        .expect("sessions are never removed");
    if session.generation != generation || session.status != SessionStatus::Starting {
        return Ok(session_view(session));
    }
    if session.stop_requested {
        session.start_outcome_while_stopping = Some(outcome);
        return Ok(session_view(session));
    }
    session.status = started_status(outcome);
    let view = session_view(session);
    state.publish(CoreEvent::Session {
        session: view.clone(),
    });
    match outcome {
        PortOutcome::Confirmed => Ok(view),
        PortOutcome::Rejected => Err(CoreError::new(CoreErrorCode::HarnessRejected)),
        PortOutcome::Unknown => Err(CoreError::new(CoreErrorCode::HarnessUnknown)),
    }
}

fn started_status(outcome: PortOutcome) -> SessionStatus {
    match outcome {
        PortOutcome::Confirmed => SessionStatus::Running,
        PortOutcome::Rejected => SessionStatus::Failed,
        PortOutcome::Unknown => SessionStatus::Unknown,
    }
}

pub(crate) enum StopStep {
    Done(PortOutcome),
    Await {
        port: Arc<dyn HarnessPort>,
        stop_previously_requested: bool,
    },
}

pub(crate) fn stop_prefix(session: &mut SessionRecord, publisher: &EventPublisher) -> StopStep {
    match session.status {
        SessionStatus::Created => {
            session.status = SessionStatus::Stopped;
            session.stop_requested = true;
            session.generation += 1;
            publisher.publish(CoreEvent::Session {
                session: session_view(session),
            });
            StopStep::Done(PortOutcome::Confirmed)
        }
        SessionStatus::Stopped => StopStep::Done(PortOutcome::Rejected),
        _ if session.stop_in_flight => StopStep::Done(PortOutcome::Unknown),
        _ => {
            let stop_previously_requested = session.stop_requested;
            session.stop_requested = true;
            session.stop_in_flight = true;
            StopStep::Await {
                port: Arc::clone(&session.port),
                stop_previously_requested,
            }
        }
    }
}

/// The statements after `await port.stop(...)`; returns the outcome kind.
pub(crate) fn stop_continue(
    session: &mut SessionRecord,
    stop_previously_requested: bool,
    outcome: PortOutcome,
    publisher: &EventPublisher,
) -> PortOutcome {
    session.stop_in_flight = false;
    if outcome == PortOutcome::Rejected {
        // A rejected cleanup cannot undo uncertainty from an earlier stop.
        session.stop_requested = stop_previously_requested;
        let start_outcome = session.start_outcome_while_stopping.take();
        if let Some(start_outcome) = start_outcome
            && session.status == SessionStatus::Starting
        {
            session.status = started_status(start_outcome);
            publisher.publish(CoreEvent::Session {
                session: session_view(session),
            });
        }
        return outcome;
    }
    session.start_outcome_while_stopping = None;
    session.generation += 1;
    session.status = if outcome == PortOutcome::Confirmed {
        SessionStatus::Stopped
    } else {
        SessionStatus::Unknown
    };
    publisher.publish(CoreEvent::Session {
        session: session_view(session),
    });
    outcome
}

pub(crate) async fn stop_all(lock: Arc<CoreLock>, sessions: Vec<String>) -> ShutdownResult {
    let mut result = ShutdownResult {
        stopped_session_ids: Vec::new(),
        uncertain_session_ids: Vec::new(),
        failed_session_ids: Vec::new(),
    };
    for id in sessions {
        enum Step {
            Skip,
            Done(PortOutcome),
            Await {
                port: Arc<dyn HarnessPort>,
                stop_previously_requested: bool,
            },
        }
        let step = lock.with(|state| {
            let CoreState {
                sessions,
                publisher,
                ..
            } = state;
            let session = sessions
                .iter_mut()
                .find(|session| session.id == id)
                .expect("sessions are never removed");
            // The single pass skips only stopped sessions.
            if session.status == SessionStatus::Stopped {
                return Step::Skip;
            }
            match stop_prefix(session, publisher) {
                StopStep::Done(outcome) => Step::Done(outcome),
                StopStep::Await {
                    port,
                    stop_previously_requested,
                } => Step::Await {
                    port,
                    stop_previously_requested,
                },
            }
        });
        let outcome = match step {
            Step::Skip => continue,
            Step::Done(outcome) => outcome,
            Step::Await {
                port,
                stop_previously_requested,
            } => {
                let outcome = call_port(port.stop(&id)).await;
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
                    stop_continue(session, stop_previously_requested, outcome, publisher)
                })
            }
        };
        match outcome {
            PortOutcome::Confirmed => result.stopped_session_ids.push(id),
            PortOutcome::Unknown => result.uncertain_session_ids.push(id),
            PortOutcome::Rejected => result.failed_session_ids.push(id),
        }
    }
    result
}

/// Any port throw is an unknown outcome; private reasons never leave the port.
pub(crate) async fn call_port(
    outcome: impl std::future::Future<Output = Result<PortOutcome, CoreError>>,
) -> PortOutcome {
    catch_panic(outcome)
        .await
        .unwrap_or(Ok(PortOutcome::Unknown))
        .unwrap_or(PortOutcome::Unknown)
}
