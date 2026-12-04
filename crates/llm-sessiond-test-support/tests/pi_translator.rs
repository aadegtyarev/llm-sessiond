//! test/pi-translator.test.ts: the Pi harness behind the real core, over the fake Pi child.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use llm_sessiond_api::{QuestionMethod, QuestionReply};
use llm_sessiond_core::{
    CoreError, CoreErrorCode, CoreEvent, NativeQuestion, Pending, ReplyOutcome, SessionCore,
    SessionStatus, ShutdownResult, ToolEvent,
};
use llm_sessiond_pi::{PiLaunch, create_pi_harness};
use llm_sessiond_test_support::{command, deferred, event_recorder, rejects_code};
use serde_json::{Value, json};

const FAKE_PI: &str = env!("CARGO_BIN_EXE_fake-pi");

type Reply = Pending<Result<ReplyOutcome, CoreError>>;

/// `fixture(t, flags)`: the harness over the fake Pi with a 1000 ms stop deadline.
fn fixture(flags: &[&str]) -> Arc<SessionCore> {
    let harness = create_pi_harness(PiLaunch {
        executable: Some(FAKE_PI.into()),
        prefix_args: flags.iter().map(|flag| flag.to_string()).collect(),
        stop_deadline_ms: Some(1000.0),
        ..Default::default()
    })
    .unwrap();
    Arc::new(SessionCore::with_port(harness))
}

/// The `t.after` of the fixture: shutdown owns every child; nobody is left uncertain or failed.
async fn closed(core: &SessionCore) {
    let result = core.shutdown().await;
    assert_eq!(result.uncertain_session_ids, Vec::<String>::new());
    assert_eq!(result.failed_session_ids, Vec::<String>::new());
}

fn stopped_view() -> ShutdownResult {
    ShutdownResult {
        stopped_session_ids: vec!["s".into()],
        uncertain_session_ids: Vec::new(),
        failed_session_ids: Vec::new(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pi_translator_independent_connections_defaults_and_complete_response_metadata() {
    let core = fixture(&[]);
    for id in ["a", "b"] {
        core.create(id, None).unwrap();
        core.start(id).await.unwrap();
    }
    let a = core
        .command("a", command(json!({ "type": "get_state" })))
        .await
        .unwrap();
    let b = core
        .command("b", command(json!({ "type": "get_state" })))
        .await
        .unwrap();
    let state = &a["data"];
    assert_ne!(state["pid"], b["data"]["pid"]);
    assert_eq!(state["argv"], json!(["--mode", "rpc"]));
    // As in TS, this proves the removal only where the parent environment defines the variable
    // (`set_var` is not available to an edition 2024 test without `unsafe`).
    assert_eq!(state["packageDir"], Value::Null);
    assert_eq!(a["optionalMetadata"], json!({ "fixture": true }));
    closed(&core).await;
}

async fn readiness_never_claims_running_and_still_permits_owned_cleanup(flag: &str) {
    let flag = format!("--fixture-readiness-{flag}");
    let core = fixture(&[&flag]);
    core.create("s", None).unwrap();
    rejects_code(core.start("s"), CoreErrorCode::HarnessUnknown).await;
    assert_eq!(core.get("s").unwrap().status, SessionStatus::Unknown);
    assert_eq!(core.stop("s").await.unwrap().status, SessionStatus::Stopped);
    closed(&core).await;
}

#[derive(Clone, Copy)]
enum Cleanup {
    Stop,
    Shutdown,
}

async fn cleanup_during_pending_readiness(cleanup: Cleanup) {
    let core = fixture(&["--fixture-readiness-held"]);
    let entered = deferred::<()>();
    let seen: Arc<Mutex<Vec<CoreEvent>>> = Arc::default();
    let subscription = core
        .subscribe({
            let (entered, seen) = (entered.clone(), seen.clone());
            Arc::new(move |event: &CoreEvent| {
                seen.lock().unwrap().push(event.clone());
                if matches!(event, CoreEvent::Notification { .. }) {
                    entered.resolve(());
                }
            })
        })
        .unwrap();
    core.create("s", None).unwrap();
    let starting = core.start("s");
    entered.wait().await;
    match cleanup {
        Cleanup::Stop => assert_eq!(core.stop("s").await.unwrap().status, SessionStatus::Stopped),
        Cleanup::Shutdown => assert_eq!(core.shutdown().await, stopped_view()),
    }
    assert_ne!(starting.await.unwrap().status, SessionStatus::Running);
    assert!(!seen.lock().unwrap().iter().any(|event| {
        matches!(event, CoreEvent::Session { session } if session.status == SessionStatus::Running)
    }));
    drop(subscription);
    closed(&core).await;
}

#[tokio::test(flavor = "current_thread")]
async fn pi_translator_startup_question_is_routed_before_get_state_response_and_accepts_immediate_no_ack_reply()
 {
    let core = fixture(&["--fixture-startup-question"]);
    let reply: Arc<Mutex<Option<Reply>>> = Arc::default();
    let subscription = core
        .subscribe({
            let (core, reply) = (core.clone(), reply.clone());
            Arc::new(move |event: &CoreEvent| {
                if let CoreEvent::Question {
                    question: NativeQuestion::Confirm { request_id, .. },
                    ..
                } = event
                {
                    assert_eq!(core.get("s").unwrap().status, SessionStatus::Starting);
                    *reply.lock().unwrap() = Some(core.reply(
                        "s",
                        QuestionReply::Confirm {
                            request_id: request_id.clone(),
                            confirmed: true,
                        },
                    ));
                }
            })
        })
        .unwrap();
    core.create("s", None).unwrap();
    assert_eq!(
        core.start("s").await.unwrap().status,
        SessionStatus::Running
    );
    let reply = reply
        .lock()
        .unwrap()
        .take()
        .expect("the question was published");
    assert_eq!(reply.await.unwrap(), ReplyOutcome::Written);
    drop(subscription);
    closed(&core).await;
}

async fn busy_delayed_reverse_responses_and_arbitrary_native_command_fields(disposition: &str) {
    let core = fixture(&[]);
    core.create("s", None).unwrap();
    core.start("s").await.unwrap();
    let seen: Arc<Mutex<Vec<CoreEvent>>> = Arc::default();
    let subscription = core.subscribe(event_recorder(seen.clone())).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let prompt = json!({ "type": "prompt", "id": "client-cannot-own-rpc-id", "message": "text",
        "disposition": disposition, "delayMs": 150, "observations": true,
        "streamingBehavior": "followUp", "optional": { "values": [1] } });
    let first = {
        let (done, core) = (Arc::clone(&done), Arc::clone(&core));
        let prompt = command(prompt.clone());
        tokio::spawn(async move {
            let response = core.command("s", prompt).await;
            done.store(true, Ordering::SeqCst);
            response
        })
    };
    let second = core
        .command(
            "s",
            command(json!({ "type": "future_native_command", "sessionPath": "/native/owns/this" })),
        )
        .await
        .unwrap();
    assert_eq!(second["command"], "future_native_command");
    assert!(!done.load(Ordering::SeqCst), "done");
    let response = first.await.unwrap().unwrap();
    let mut received = prompt.as_object().expect("an object").clone();
    received.insert("id".into(), response["id"].clone());
    assert_eq!(
        response["data"],
        json!({ "disposition": disposition, "received": received, "pid": second["data"]["pid"] })
    );
    assert_ne!(response["id"], prompt["id"]);
    assert_ne!(second["id"], response["id"]);
    {
        let seen = seen.lock().unwrap();
        let texts: Vec<Value> = seen
            .iter()
            .filter(|event| matches!(event, CoreEvent::Text { .. }))
            .map(|event| serde_json::to_value(event).expect("serializable"))
            .collect();
        assert_eq!(
            texts,
            [json!({ "type": "text", "sessionId": "s", "text": "🙂 fixture text" })]
        );
        assert!(
            !serde_json::to_string(&*seen)
                .expect("serializable")
                .contains("private")
        );
    }
    assert_eq!(core.get("s").unwrap().status, SessionStatus::Running);
    drop(subscription);
    closed(&core).await;
}

async fn cleanup_closes_pending_responses_without_invented_native_result(cleanup: Cleanup) {
    let core = fixture(&[]);
    core.create("s", None).unwrap();
    core.start("s").await.unwrap();
    let entered = deferred::<()>();
    let subscription = core
        .subscribe({
            let entered = entered.clone();
            Arc::new(move |event: &CoreEvent| {
                if matches!(event, CoreEvent::Tool { tool: ToolEvent::Start { tool_call_id, .. }, .. }
                    if tool_call_id == "compact-pending")
                {
                    entered.resolve(());
                }
            })
        })
        .unwrap();
    let waiting = rejects_code(
        core.command(
            "s",
            command(json!({ "type": "compact", "customInstructions": "hold" })),
        ),
        CoreErrorCode::HarnessUnknown,
    );
    entered.wait().await;
    match cleanup {
        Cleanup::Stop => assert_eq!(core.stop("s").await.unwrap().status, SessionStatus::Stopped),
        Cleanup::Shutdown => assert_eq!(core.shutdown().await, stopped_view()),
    }
    waiting.await;
    drop(subscription);
    closed(&core).await;
}

async fn loss_or_exit_maps_missing_response_to_unknown_then_observed_exit_cleanup(kind: &str) {
    let core = fixture(&[]);
    core.create("s", None).unwrap();
    core.start("s").await.unwrap();
    // TS asserts both as HTTP 409 `{ error: { code: 'harness-unknown' } }` through the daemon;
    // that mapping belongs to the daemon stage, so the core codes are asserted here.
    rejects_code(
        core.command("s", command(json!({ "type": kind }))),
        CoreErrorCode::HarnessUnknown,
    )
    .await;
    rejects_code(
        core.command("s", command(json!({ "type": "compact" }))),
        CoreErrorCode::HarnessUnknown,
    )
    .await;
    assert_eq!(core.stop("s").await.unwrap().status, SessionStatus::Stopped);
    closed(&core).await;
}

#[tokio::test(flavor = "current_thread")]
async fn pi_translator_immediate_subscriber_reply_has_no_fabricated_rpc_ack_or_query_fence() {
    let core = fixture(&[]);
    core.create("s", None).unwrap();
    core.start("s").await.unwrap();
    let replies: Arc<Mutex<Vec<Reply>>> = Arc::default();
    let subscription = core
        .subscribe({
            let (core, replies) = (core.clone(), replies.clone());
            Arc::new(move |event: &CoreEvent| {
                if let CoreEvent::Question { question, .. } = event {
                    let cancelled = match question {
                        NativeQuestion::Confirm { request_id, .. } => QuestionReply::Cancelled {
                            request_id: request_id.clone(),
                            method: QuestionMethod::Confirm,
                        },
                        NativeQuestion::Select { request_id, .. } => QuestionReply::Cancelled {
                            request_id: request_id.clone(),
                            method: QuestionMethod::Select,
                        },
                        NativeQuestion::Input { request_id, .. } => QuestionReply::Cancelled {
                            request_id: request_id.clone(),
                            method: QuestionMethod::Input,
                        },
                    };
                    replies.lock().unwrap().push(core.reply("s", cancelled));
                }
            })
        })
        .unwrap();
    core.command(
        "s",
        command(json!({ "type": "prompt", "observations": true })),
    )
    .await
    .unwrap();
    let replies = replies.lock().unwrap().drain(..).collect::<Vec<_>>();
    assert_eq!(replies.len(), 3);
    let mut outcomes = Vec::new();
    for reply in replies {
        outcomes.push(reply.await.unwrap());
    }
    assert_eq!(
        outcomes,
        [
            ReplyOutcome::Written,
            ReplyOutcome::Written,
            ReplyOutcome::Written
        ]
    );
    let after = core
        .command(
            "s",
            command(json!({ "type": "prompt", "message": "no injected streamingBehavior" })),
        )
        .await
        .unwrap();
    assert_eq!(
        after["data"]["received"],
        json!({ "type": "prompt", "message": "no injected streamingBehavior", "id": after["id"] })
    );
    drop(subscription);
    closed(&core).await;
}

/// The generated cases of the TS loops: one test per case, named by its scenario.
macro_rules! scenario_cases {
    ($body:ident: $($name:ident => $case:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                $body($case).await;
            }
        )*
    };
}

scenario_cases!(readiness_never_claims_running_and_still_permits_owned_cleanup:
    pi_translator_readiness_loss_never_claims_running_and_still_permits_owned_cleanup => "loss",
    pi_translator_readiness_refusal_never_claims_running_and_still_permits_owned_cleanup => "refusal",
    pi_translator_readiness_malformed_never_claims_running_and_still_permits_owned_cleanup => "malformed",
);

scenario_cases!(cleanup_during_pending_readiness:
    pi_translator_actual_stop_during_pending_readiness_cannot_resurrect_source => Cleanup::Stop,
    pi_translator_actual_shutdown_during_pending_readiness_cannot_resurrect_source => Cleanup::Shutdown,
);

scenario_cases!(busy_delayed_reverse_responses_and_arbitrary_native_command_fields:
    pi_translator_busy_started_delayed_reverse_responses_and_arbitrary_native_command_fields => "started",
    pi_translator_busy_queued_delayed_reverse_responses_and_arbitrary_native_command_fields => "queued",
    pi_translator_busy_handled_delayed_reverse_responses_and_arbitrary_native_command_fields => "handled",
);

scenario_cases!(cleanup_closes_pending_responses_without_invented_native_result:
    pi_translator_actual_stop_closes_pending_responses_without_invented_native_result => Cleanup::Stop,
    pi_translator_actual_shutdown_closes_pending_responses_without_invented_native_result => Cleanup::Shutdown,
);

scenario_cases!(loss_or_exit_maps_missing_response_to_unknown_then_observed_exit_cleanup:
    pi_translator_actual_fixture_loss_maps_missing_response_to_unknown_then_observed_exit_cleanup => "fixture_loss",
    pi_translator_actual_fixture_exit_maps_missing_response_to_unknown_then_observed_exit_cleanup => "fixture_exit",
);
