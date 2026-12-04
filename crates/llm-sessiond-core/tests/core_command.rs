use std::sync::{Arc, Mutex};

use llm_sessiond_core::{
    CoreError, CoreErrorCode, CoreEvent, HarnessEvent, Pending, PortOutcome, SessionCore,
    SessionStatus, ShutdownResult,
};
use llm_sessiond_test_support::{
    Running, command, deferred, event_recorder, fake_port, rejects_code, running, view,
};
use serde_json::{Value, json};

#[tokio::test(flavor = "current_thread")]
async fn core_command_concurrent_full_responses_are_not_run_or_input_outcomes() {
    let Running { core, port } = running().await;
    let a = deferred::<Option<Value>>();
    let b = deferred::<Option<Value>>();
    port.set_command_operation({
        let (a, b) = (a.clone(), b.clone());
        move |command| {
            let gate = if command.0["type"] == "compact" {
                a.clone()
            } else {
                b.clone()
            };
            Box::pin(async move { Ok(gate.wait().await) })
        }
    });
    let first = core.command(
        "s1",
        command(json!({ "type": "compact", "customInstructions": "all" })),
    );
    let second = core.command(
        "s1",
        command(json!({ "type": "prompt", "message": "busy", "streamingBehavior": "steer" })),
    );
    let response = json!({
        "type": "response", "id": "b", "command": "prompt", "success": false,
        "error": "native refusal", "optional": { "details": [1] },
    });
    b.resolve(Some(response.clone()));
    assert_eq!(second.await.unwrap(), response);
    a.resolve(Some(json!({
        "type": "response", "id": "a", "command": "compact", "success": true,
        "data": { "summary": "whole", "usage": { "tokens": 12 } },
    })));
    assert_eq!(first.await.unwrap()["id"], "a");
    assert_eq!(
        core.get("s1").unwrap(),
        view("s1", SessionStatus::Running, None)
    );
    let types: Vec<Value> = port
        .commands()
        .into_iter()
        .map(|(_, command)| command.0["type"].clone())
        .collect();
    assert_eq!(types, [json!("compact"), json!("prompt")]);
    core.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn core_command_detached_immutable_parameters_responses_and_safe_loss_errors() {
    let Running { core, port } = running().await;
    let sent = command(json!({ "type": "unknown_new_command", "arbitrary": { "values": [1] } }));
    let reply = json!({
        "type": "response", "id": "r", "command": "unknown_new_command", "success": true, "data": { "values": [2] },
    });
    // The port owns its copy of the parameters: mutating it cannot reach the caller's command
    // (TS asserts a frozen, detached object).
    let answer = reply.clone();
    port.set_command_operation(move |mut received| {
        let answer = answer.clone();
        received.0.get_mut("arbitrary").unwrap()["values"]
            .as_array_mut()
            .unwrap()
            .push(json!(3));
        Box::pin(async move { Ok(Some(answer)) })
    });
    let result = core.command("s1", sent.clone()).await.unwrap();
    assert_eq!(result, reply);
    assert_eq!(sent.0["arbitrary"], json!({ "values": [1] }));
    for (mode, code) in [
        ("null", CoreErrorCode::HarnessUnknown),
        ("throw", CoreErrorCode::HarnessUnknown),
        ("unsupported", CoreErrorCode::HarnessRejected),
    ] {
        match mode {
            "null" => port.set_command_operation(|_| Box::pin(async { Ok(None) })),
            // Any private error thrown by the port: the diagnostics never leave it.
            "throw" => port.set_command_operation(|_| {
                Box::pin(async { Err(CoreError::new(CoreErrorCode::SessionNotFound)) })
            }),
            "unsupported" => port.set_command_operation(|_| {
                Box::pin(async { Err(CoreError::new(CoreErrorCode::HarnessRejected)) })
            }),
            _ => unreachable!(),
        }
        rejects_code(
            core.command("s1", command(json!({ "type": "compact" }))),
            code,
        )
        .await;
    }
    assert_eq!(port.commands().len(), 4); // No automatic proof, restart or retry.
    core.shutdown().await;
}

async fn lifecycle_stop_start_ack(outcome: PortOutcome, ack_first: bool) {
    let port = fake_port();
    let core = Arc::new(SessionCore::with_port(port.clone() as _));
    let start = deferred::<PortOutcome>();
    let stop = deferred::<PortOutcome>();
    port.set_start({
        let start = start.clone();
        move |_, _| {
            let start = start.clone();
            Box::pin(async move { Ok(start.wait().await) })
        }
    });
    port.set_stop({
        let stop = stop.clone();
        move |_| {
            let stop = stop.clone();
            Box::pin(async move { Ok(stop.wait().await) })
        }
    });
    core.create("s", None).unwrap();
    let mut starting = Some(core.start("s"));
    let stopping = core.stop("s");
    let checked = async {
        match outcome {
            PortOutcome::Confirmed => {
                stopping.await.unwrap();
            }
            PortOutcome::Rejected => rejects_code(stopping, CoreErrorCode::HarnessRejected).await,
            PortOutcome::Unknown => rejects_code(stopping, CoreErrorCode::HarnessUnknown).await,
        }
    };
    let started = if ack_first {
        start.resolve(PortOutcome::Confirmed);
        // TS: `assert.equal((await starting).status, 'starting')`. The ACK alone leaves the
        // session starting while the stop is in flight.
        let view = starting.take().unwrap().await.unwrap();
        assert_eq!(view.status, SessionStatus::Starting);
        Some(view)
    } else {
        None
    };
    stop.resolve(outcome);
    checked.await;
    start.resolve(PortOutcome::Confirmed);
    if started.is_none() {
        starting.take().unwrap().await.unwrap();
    }
    assert_eq!(
        core.get("s").unwrap().status,
        match outcome {
            PortOutcome::Rejected => SessionStatus::Running,
            PortOutcome::Confirmed => SessionStatus::Stopped,
            PortOutcome::Unknown => SessionStatus::Unknown,
        }
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subscription = core.subscribe(event_recorder(seen.clone())).unwrap();
    port.emit(
        "s",
        HarnessEvent::Text {
            text: "late".into(),
        },
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        usize::from(outcome == PortOutcome::Rejected)
    );
    drop(subscription);
    port.set_stop(|_| Box::pin(async { Ok(PortOutcome::Confirmed) }));
    core.shutdown().await;
}

macro_rules! lifecycle_case {
    ($name:ident, $outcome:expr, $ack_first:expr) => {
        #[tokio::test(flavor = "current_thread")]
        async fn $name() {
            lifecycle_stop_start_ack($outcome, $ack_first).await;
        }
    };
}
lifecycle_case!(
    lifecycle_stop_confirmed_start_ack_after_stop,
    PortOutcome::Confirmed,
    false
);
lifecycle_case!(
    lifecycle_stop_confirmed_start_ack_before_stop,
    PortOutcome::Confirmed,
    true
);
lifecycle_case!(
    lifecycle_stop_unknown_start_ack_after_stop,
    PortOutcome::Unknown,
    false
);
lifecycle_case!(
    lifecycle_stop_unknown_start_ack_before_stop,
    PortOutcome::Unknown,
    true
);
lifecycle_case!(
    lifecycle_stop_rejected_start_ack_after_stop,
    PortOutcome::Rejected,
    false
);
lifecycle_case!(
    lifecycle_stop_rejected_start_ack_before_stop,
    PortOutcome::Rejected,
    true
);

#[tokio::test(flavor = "current_thread")]
async fn core_lifecycle_local_projections_admission_reentrant_shutdown_and_no_legacy_input_controller()
 {
    let port = fake_port();
    let core = Arc::new(SessionCore::with_port(port.clone() as _));
    core.create("s", None).unwrap();
    assert_eq!(
        core.create("s", None).unwrap_err().code,
        CoreErrorCode::DuplicateSession
    );
    rejects_code(
        core.command("s", command(json!({ "type": "prompt" }))),
        CoreErrorCode::InvalidState,
    )
    .await;
    rejects_code(
        core.command("absent", command(json!({ "type": "prompt" }))),
        CoreErrorCode::SessionNotFound,
    )
    .await;
    core.start("s").await.unwrap();
    rejects_code(core.start("s"), CoreErrorCode::InvalidState).await;
    // TS proves the projections frozen (`Object.assign` throws); Rust values are owned copies.
    assert_eq!(
        core.list().unwrap(),
        [view("s", SessionStatus::Running, None)]
    );
    let waiting = deferred::<Option<Value>>();
    port.set_command_operation({
        let waiting = waiting.clone();
        move |_| {
            let waiting = waiting.clone();
            Box::pin(async move { Ok(waiting.wait().await) })
        }
    });
    let command_handle = core.command("s", command(json!({ "type": "compact" })));
    let lost = rejects_code(command_handle, CoreErrorCode::HarnessUnknown);
    let nested: Arc<Mutex<Option<Pending<ShutdownResult>>>> = Arc::new(Mutex::new(None));
    let subscription = core
        .subscribe({
            let (core, nested) = (core.clone(), nested.clone());
            Arc::new(move |event: &CoreEvent| {
                if let CoreEvent::Session { session } = event
                    && session.status == SessionStatus::Stopped
                {
                    *nested.lock().unwrap() = Some(core.shutdown());
                }
            })
        })
        .unwrap();
    let shutdown = core.shutdown();
    assert_eq!(core.shutdown(), shutdown);
    // `wait` consumes its handle: the memoized result is awaited through an equal fresh call.
    core.shutdown().await;
    // The subscriber's reentrant call during the single pass returned the memoized handle.
    assert!(matches!(nested.lock().unwrap().take(), Some(handle) if handle == shutdown));
    assert_eq!(core.shutdown(), shutdown);
    waiting.resolve(None);
    lost.await;
    for error in [
        core.create("x", None).map(|_| ()),
        core.get("s").map(|_| ()),
        core.list().map(|_| ()),
        core.subscribe(event_recorder(Arc::default())).map(|_| ()),
    ] {
        assert_eq!(error.unwrap_err().code, CoreErrorCode::Closed);
    }
    rejects_code(core.start("s"), CoreErrorCode::Closed).await;
    rejects_code(core.stop("s"), CoreErrorCode::Closed).await;
    rejects_code(
        core.command("s", command(json!({ "type": "abort" }))),
        CoreErrorCode::Closed,
    )
    .await;
    rejects_code(
        core.reply(
            "s",
            llm_sessiond_core::QuestionReply::Input {
                request_id: "q".into(),
                value: "x".into(),
            },
        ),
        CoreErrorCode::Closed,
    )
    .await;
    drop(subscription);
}
