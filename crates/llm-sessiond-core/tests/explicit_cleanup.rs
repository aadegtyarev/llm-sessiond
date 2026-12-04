use std::sync::{Arc, Mutex};

use llm_sessiond_api::NativeCommand;
use llm_sessiond_core::{
    CoreErrorCode, CoreEvent, HarnessEvent, PortOutcome, SessionCore, SessionStatus, ShutdownResult,
};
use llm_sessiond_test_support::{
    Deferred, FakePort, command, deferred, event_recorder, fake_port, rejects_code,
};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Starting,
    StartingAck,
    Running,
    PendingCommand,
}

/// The result of the first (uncertain) stop.
#[derive(Clone, Copy, Debug, PartialEq)]
enum First {
    Unknown,
    Throw,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cleanup {
    Stop,
    Shutdown,
}

/// The result of the explicit cleanup that follows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Next {
    Confirmed,
    Rejected,
    Unknown,
    Throw,
}

fn ids(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

fn prompt() -> NativeCommand {
    command(json!({ "type": "prompt", "message": "private" }))
}

/// `port.stop` of the scenario: the first stop waits for the gate and ends uncertainly (`first`),
/// every later one answers `next`; a throw is a panic inside the port, which Core maps to unknown.
fn stop_script(port: Arc<FakePort>, first_stop: Deferred<PortOutcome>, first: First, next: Next) {
    let scripted = Arc::clone(&port);
    let gate = first_stop.clone();
    port.set_stop(move |_| {
        let port = Arc::clone(&scripted);
        let first_stop = gate.clone();
        Box::pin(async move {
            if port.stops().len() == 1 {
                first_stop.wait().await;
                if first == First::Throw {
                    panic!("private");
                }
                return Ok(PortOutcome::Unknown);
            }
            if next == Next::Throw {
                panic!("private");
            }
            Ok(match next {
                Next::Confirmed => PortOutcome::Confirmed,
                Next::Rejected => PortOutcome::Rejected,
                Next::Unknown => PortOutcome::Unknown,
                Next::Throw => unreachable!("thrown above"),
            })
        })
    })
}

async fn uncertain_stop_then_explicit_cleanup(
    state: State,
    first: First,
    cleanup: Cleanup,
    next: Next,
) {
    let port = fake_port();
    let core = SessionCore::with_port(port.clone() as _);
    let start_result = deferred::<PortOutcome>();
    let command_result = deferred::<Option<Value>>();
    let first_stop = deferred::<PortOutcome>();
    core.create("s", None).unwrap();
    let starting = matches!(state, State::Starting | State::StartingAck);
    if starting {
        port.set_start({
            let start_result = start_result.clone();
            move |_, _| {
                let start_result = start_result.clone();
                Box::pin(async move { Ok(start_result.wait().await) })
            }
        });
    }
    let start_task = core.start("s");
    // TS awaits `startTask` early for the settled states and again at the end; `wait` consumes its
    // handle, so the first view is kept instead.
    let mut start_task = Some(start_task);
    let mut start_view = None;
    if !starting {
        start_view = Some(start_task.take().unwrap().await.unwrap());
    }
    port.set_command_operation({
        let command_result = command_result.clone();
        move |_| {
            let command_result = command_result.clone();
            Box::pin(async move { Ok(command_result.wait().await) })
        }
    });
    let command_task = (state == State::PendingCommand)
        .then(|| rejects_code(core.command("s", prompt()), CoreErrorCode::HarnessUnknown));
    stop_script(port.clone(), first_stop.clone(), first, next);
    let stop_task = rejects_code(core.stop("s"), CoreErrorCode::HarnessUnknown);
    if state == State::StartingAck {
        start_result.resolve(PortOutcome::Confirmed);
        start_view = Some(start_task.take().unwrap().await.unwrap());
        assert_eq!(start_view.as_ref().unwrap().status, SessionStatus::Starting);
    }
    first_stop.resolve(PortOutcome::Confirmed);
    stop_task.await;
    assert_eq!(port.stops(), ["s"]); // No automatic retry.
    assert_eq!(core.get("s").unwrap().status, SessionStatus::Unknown);
    rejects_code(core.command("s", prompt()), CoreErrorCode::InvalidState).await;
    let events: Arc<Mutex<Vec<CoreEvent>>> = Arc::default();
    let subscription = core.subscribe(event_recorder(events.clone())).unwrap();
    match cleanup {
        Cleanup::Shutdown => {
            let result = core.shutdown().await;
            assert_eq!(
                result,
                ShutdownResult {
                    stopped_session_ids: ids(if next == Next::Confirmed { &["s"] } else { &[] }),
                    uncertain_session_ids: ids(if matches!(next, Next::Unknown | Next::Throw) {
                        &["s"]
                    } else {
                        &[]
                    }),
                    failed_session_ids: ids(if next == Next::Rejected { &["s"] } else { &[] }),
                }
            );
        }
        Cleanup::Stop => {
            if next == Next::Confirmed {
                assert_eq!(core.stop("s").await.unwrap().status, SessionStatus::Stopped);
            } else {
                rejects_code(
                    core.stop("s"),
                    if next == Next::Rejected {
                        CoreErrorCode::HarnessRejected
                    } else {
                        CoreErrorCode::HarnessUnknown
                    },
                )
                .await;
            }
            assert_eq!(
                core.get("s").unwrap().status,
                if next == Next::Confirmed {
                    SessionStatus::Stopped
                } else {
                    SessionStatus::Unknown
                }
            );
            rejects_code(core.command("s", prompt()), CoreErrorCode::InvalidState).await;
        }
    }
    assert_eq!(port.stops(), ["s", "s"]);
    let event_count = events.lock().unwrap().len();
    port.emit(
        "s",
        HarnessEvent::Text {
            text: "stale".into(),
        },
    );
    start_result.resolve(PortOutcome::Confirmed);
    let start_view = match start_task.take() {
        Some(task) => task.await.unwrap(),
        None => start_view.expect("start already awaited"),
    };
    if state == State::Starting {
        assert_ne!(start_view.status, SessionStatus::Running);
    }
    command_result.resolve(None);
    if let Some(command_task) = command_task {
        command_task.await;
    }
    assert_eq!(events.lock().unwrap().len(), event_count);
    assert_eq!(port.stops(), ["s", "s"]);
    drop(subscription);
}

macro_rules! explicit_cleanup_case {
    ($state:ident, $first:ident, $cleanup:ident, $next:ident, $name:ident) => {
        #[tokio::test(flavor = "current_thread")]
        async fn $name() {
            uncertain_stop_then_explicit_cleanup(
                State::$state,
                First::$first,
                Cleanup::$cleanup,
                Next::$next,
            )
            .await;
        }
    };
}

/// The four `next` outcomes of one `(state, first, cleanup)` triple.
macro_rules! next_cases {
    ($state:ident, $first:ident, $cleanup:ident; $confirmed:ident, $rejected:ident, $unknown:ident, $throw:ident) => {
        explicit_cleanup_case!($state, $first, $cleanup, Confirmed, $confirmed);
        explicit_cleanup_case!($state, $first, $cleanup, Rejected, $rejected);
        explicit_cleanup_case!($state, $first, $cleanup, Unknown, $unknown);
        explicit_cleanup_case!($state, $first, $cleanup, Throw, $throw);
    };
}

next_cases!(Starting, Unknown, Stop;
    starting_unknown_stop_then_explicit_stop_confirmed,
    starting_unknown_stop_then_explicit_stop_rejected,
    starting_unknown_stop_then_explicit_stop_unknown,
    starting_unknown_stop_then_explicit_stop_throw);
next_cases!(Starting, Unknown, Shutdown;
    starting_unknown_stop_then_explicit_shutdown_confirmed,
    starting_unknown_stop_then_explicit_shutdown_rejected,
    starting_unknown_stop_then_explicit_shutdown_unknown,
    starting_unknown_stop_then_explicit_shutdown_throw);
next_cases!(Starting, Throw, Stop;
    starting_throw_stop_then_explicit_stop_confirmed,
    starting_throw_stop_then_explicit_stop_rejected,
    starting_throw_stop_then_explicit_stop_unknown,
    starting_throw_stop_then_explicit_stop_throw);
next_cases!(Starting, Throw, Shutdown;
    starting_throw_stop_then_explicit_shutdown_confirmed,
    starting_throw_stop_then_explicit_shutdown_rejected,
    starting_throw_stop_then_explicit_shutdown_unknown,
    starting_throw_stop_then_explicit_shutdown_throw);
next_cases!(StartingAck, Unknown, Stop;
    starting_ack_unknown_stop_then_explicit_stop_confirmed,
    starting_ack_unknown_stop_then_explicit_stop_rejected,
    starting_ack_unknown_stop_then_explicit_stop_unknown,
    starting_ack_unknown_stop_then_explicit_stop_throw);
next_cases!(StartingAck, Unknown, Shutdown;
    starting_ack_unknown_stop_then_explicit_shutdown_confirmed,
    starting_ack_unknown_stop_then_explicit_shutdown_rejected,
    starting_ack_unknown_stop_then_explicit_shutdown_unknown,
    starting_ack_unknown_stop_then_explicit_shutdown_throw);
next_cases!(StartingAck, Throw, Stop;
    starting_ack_throw_stop_then_explicit_stop_confirmed,
    starting_ack_throw_stop_then_explicit_stop_rejected,
    starting_ack_throw_stop_then_explicit_stop_unknown,
    starting_ack_throw_stop_then_explicit_stop_throw);
next_cases!(StartingAck, Throw, Shutdown;
    starting_ack_throw_stop_then_explicit_shutdown_confirmed,
    starting_ack_throw_stop_then_explicit_shutdown_rejected,
    starting_ack_throw_stop_then_explicit_shutdown_unknown,
    starting_ack_throw_stop_then_explicit_shutdown_throw);
next_cases!(Running, Unknown, Stop;
    running_unknown_stop_then_explicit_stop_confirmed,
    running_unknown_stop_then_explicit_stop_rejected,
    running_unknown_stop_then_explicit_stop_unknown,
    running_unknown_stop_then_explicit_stop_throw);
next_cases!(Running, Unknown, Shutdown;
    running_unknown_stop_then_explicit_shutdown_confirmed,
    running_unknown_stop_then_explicit_shutdown_rejected,
    running_unknown_stop_then_explicit_shutdown_unknown,
    running_unknown_stop_then_explicit_shutdown_throw);
next_cases!(Running, Throw, Stop;
    running_throw_stop_then_explicit_stop_confirmed,
    running_throw_stop_then_explicit_stop_rejected,
    running_throw_stop_then_explicit_stop_unknown,
    running_throw_stop_then_explicit_stop_throw);
next_cases!(Running, Throw, Shutdown;
    running_throw_stop_then_explicit_shutdown_confirmed,
    running_throw_stop_then_explicit_shutdown_rejected,
    running_throw_stop_then_explicit_shutdown_unknown,
    running_throw_stop_then_explicit_shutdown_throw);
next_cases!(PendingCommand, Unknown, Stop;
    pending_command_unknown_stop_then_explicit_stop_confirmed,
    pending_command_unknown_stop_then_explicit_stop_rejected,
    pending_command_unknown_stop_then_explicit_stop_unknown,
    pending_command_unknown_stop_then_explicit_stop_throw);
next_cases!(PendingCommand, Unknown, Shutdown;
    pending_command_unknown_stop_then_explicit_shutdown_confirmed,
    pending_command_unknown_stop_then_explicit_shutdown_rejected,
    pending_command_unknown_stop_then_explicit_shutdown_unknown,
    pending_command_unknown_stop_then_explicit_shutdown_throw);
next_cases!(PendingCommand, Throw, Stop;
    pending_command_throw_stop_then_explicit_stop_confirmed,
    pending_command_throw_stop_then_explicit_stop_rejected,
    pending_command_throw_stop_then_explicit_stop_unknown,
    pending_command_throw_stop_then_explicit_stop_throw);
next_cases!(PendingCommand, Throw, Shutdown;
    pending_command_throw_stop_then_explicit_shutdown_confirmed,
    pending_command_throw_stop_then_explicit_shutdown_rejected,
    pending_command_throw_stop_then_explicit_shutdown_unknown,
    pending_command_throw_stop_then_explicit_shutdown_throw);
