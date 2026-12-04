//! test/claude-harness.test.ts: the Claude harness over the real fake child, and behind the real
//! core where the TS test uses it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use llm_sessiond_api::QuestionReply;
use llm_sessiond_claude_code::{ClaudeLaunch, create_claude_harness};
use llm_sessiond_core::{
    CoreError, CoreErrorCode, CoreEvent, HarnessEmitter, HarnessEvent, HarnessPort, HarnessPorts,
    Pending, PortOutcome, ReplyOutcome, SessionCore, SessionStatus, create_harness_registry,
};
use llm_sessiond_test_support::{command, rejects_code, view};
use serde_json::{Map, Value, json};

const FAKE_CLAUDE: &str = env!("CARGO_BIN_EXE_fake-claude-code");

/// The answer a subscriber issues from inside a publication, awaited after it.
type ImmediateAnswer = Arc<Mutex<Option<Pending<Result<Value, CoreError>>>>>;

/// `request(subtype, request_id)`: a control request of the TS tests.
fn request(subtype: &str, request_id: Option<&str>) -> Value {
    let mut record = Map::new();
    record.insert("type".into(), json!("control_request"));
    if let Some(request_id) = request_id {
        record.insert("request_id".into(), json!(request_id));
    }
    record.insert("request".into(), json!({ "subtype": subtype }));
    Value::Object(record)
}

/// `own(t, mode, stopDeadlineMs)`: the harness over the fake Claude child.
fn own(mode: &str, stop_deadline_ms: f64) -> Arc<dyn HarnessPort> {
    create_claude_harness(ClaudeLaunch {
        executable: Some(FAKE_CLAUDE.into()),
        prefix_args: vec![mode.to_owned()],
        stop_deadline_ms: Some(stop_deadline_ms),
        ..Default::default()
    })
    .expect("a valid launch")
}

fn noop_emitter() -> HarnessEmitter {
    Arc::new(|_event: HarnessEvent| {})
}

/// The events of one session, as the JSON the TS `deepEqual` compares.
fn harness_emitter(seen: Arc<Mutex<Vec<Value>>>) -> HarnessEmitter {
    Arc::new(move |event: HarnessEvent| {
        seen.lock()
            .unwrap()
            .push(serde_json::to_value(&event).expect("serializable"));
    })
}

/// `inspect(port, id)`: the `response.response` of an `inspect` control request.
async fn inspect(port: &Arc<dyn HarnessPort>, id: &str) -> Value {
    port.command(id, command(request("inspect", None)))
        .await
        .unwrap()
        .expect("the inspect answer")["response"]["response"]
        .clone()
}

/// `waitFor(read)`: the TS test-only event wait.
async fn wait_for<T>(read: impl Fn() -> Option<T>) -> T {
    for _ in 0..400 {
        if let Some(value) = read() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("test-only event wait exceeded");
}

/// A private directory of one test, removed and created again.
fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("claude-fake-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a temporary directory");
    dir
}

#[tokio::test(flavor = "current_thread")]
async fn claude_harness_lazy_construction_exact_argv_cwd_and_native_initialize_readiness() {
    let dir = temp_dir("marker");
    let marker = dir.join("marker");
    let port = create_claude_harness(ClaudeLaunch {
        executable: Some(FAKE_CLAUDE.into()),
        prefix_args: vec!["marker".into(), marker.to_string_lossy().into_owned()],
        cwd: Some(dir.clone()),
        stop_deadline_ms: Some(1000.0),
    })
    .expect("a valid launch");
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert!(
        std::fs::metadata(&marker).is_err(),
        "a child was spawned before start"
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    assert_eq!(
        port.start("local".to_owned(), harness_emitter(Arc::clone(&seen)))
            .await
            .unwrap(),
        PortOutcome::Confirmed
    );
    assert!(std::fs::metadata(&marker).is_ok());
    let observation = inspect(&port, "local").await;
    assert_eq!(
        observation["argv"],
        json!([
            "marker",
            marker.to_string_lossy(),
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--permission-prompts",
            "host"
        ])
    );
    assert_eq!(observation["cwd"], json!(dir.to_string_lossy()));
    let initialized = observation["initialized"].clone();
    assert_eq!(
        initialized,
        json!({ "type": "control_request", "request_id": initialized["request_id"],
            "request": { "subtype": "initialize", "hooks": null } })
    );
    assert!(initialized["request_id"].is_string());
    // No system or stderr display.
    assert_eq!(*seen.lock().unwrap(), Vec::<Value>::new());
    assert_eq!(
        port.start("local".to_owned(), noop_emitter())
            .await
            .unwrap(),
        PortOutcome::Rejected
    );
    assert_eq!(port.stop("local").await.unwrap(), PortOutcome::Confirmed);
}

async fn claude_harness_an_invalid_deadline_is_refused_without_spawn(deadline: f64) {
    match create_claude_harness(ClaudeLaunch {
        executable: Some("never-executed".into()),
        stop_deadline_ms: Some(deadline),
        ..Default::default()
    }) {
        Err(error) => assert_eq!(error, "invalid deadline"),
        Ok(_) => panic!("an invalid deadline must be refused"),
    }
}

macro_rules! deadline_cases {
    ($($name:ident => $deadline:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_harness_an_invalid_deadline_is_refused_without_spawn($deadline).await;
            }
        )*
    };
}

deadline_cases! {
    claude_harness_a_zero_deadline_is_refused_without_spawn => 0.0,
    claude_harness_a_negative_deadline_is_refused_without_spawn => -1.0,
    claude_harness_an_infinite_deadline_is_refused_without_spawn => f64::INFINITY,
    claude_harness_a_nan_deadline_is_refused_without_spawn => f64::NAN,
}

async fn claude_harness_native_initialize_retains_the_owned_child(
    mode: &str,
    expected: PortOutcome,
) {
    let port = own(mode, 1000.0);
    assert_eq!(
        port.start("local".to_owned(), noop_emitter())
            .await
            .unwrap(),
        expected
    );
    assert_eq!(
        port.start("local".to_owned(), noop_emitter())
            .await
            .unwrap(),
        PortOutcome::Rejected
    );
    assert_eq!(port.stop("local").await.unwrap(), PortOutcome::Confirmed);
}

macro_rules! readiness_cases {
    ($($name:ident => $mode:literal, $expected:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_harness_native_initialize_retains_the_owned_child($mode, $expected).await;
            }
        )*
    };
}

readiness_cases! {
    claude_harness_a_native_initialize_error_retains_the_owned_child =>
        "ready-error", PortOutcome::Rejected,
    claude_harness_a_native_initialize_loss_retains_the_owned_child =>
        "ready-loss", PortOutcome::Unknown,
}

#[tokio::test(flavor = "current_thread")]
async fn claude_harness_initialize_has_no_wait_deadline_and_stop_closes_pending_readiness() {
    let port = own("ready-pending", 1000.0);
    let started = tokio::spawn({
        let port = Arc::clone(&port);
        async move { port.start("local".to_owned(), noop_emitter()).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!started.is_finished(), "done");
    assert_eq!(port.stop("local").await.unwrap(), PortOutcome::Confirmed);
    assert_eq!(started.await.unwrap().unwrap(), PortOutcome::Unknown);
}

#[tokio::test(flavor = "current_thread")]
async fn claude_harness_independent_children_reverse_controls_and_native_errors_as_data() {
    let port = own("normal", 1000.0);
    let local = Arc::new(Mutex::new(Vec::new()));
    let other = Arc::new(Mutex::new(Vec::new()));
    port.start("local".to_owned(), harness_emitter(Arc::clone(&local)))
        .await
        .unwrap();
    port.start("other".to_owned(), harness_emitter(Arc::clone(&other)))
        .await
        .unwrap();
    assert_ne!(
        inspect(&port, "local").await["pid"],
        inspect(&port, "other").await["pid"]
    );
    // The TS calls run their statements before the first `await`; a spawned task does the same
    // after one yield.
    let a = tokio::spawn({
        let port = Arc::clone(&port);
        async move {
            port.command("local", command(request("hold", Some("native-a"))))
                .await
        }
    });
    let b = tokio::spawn({
        let port = Arc::clone(&port);
        async move {
            port.command("local", command(request("hold", Some("native-b"))))
                .await
        }
    });
    tokio::task::yield_now().await;
    let permission = json!({ "type": "control_response", "response": { "subtype": "success",
        "request_id": "permission-native",
        "response": { "behavior": "deny", "message": "operator decision" } } });
    let writes = vec![
        json!({ "type": "user", "message": { "role": "user", "content": "one" } }),
        json!({ "type": "user", "message": { "role": "user", "content": "two" } }),
        permission.clone(),
    ];
    for write in &writes {
        assert_eq!(
            port.command("local", command(write.clone()))
                .await
                .unwrap()
                .unwrap(),
            json!({ "kind": "written" })
        );
    }
    let interrupt = port
        .command(
            "local",
            command(request("interrupt", Some("explicit-interrupt"))),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        interrupt["response"]["request_id"],
        json!("explicit-interrupt")
    );
    let native_error = port
        .command("local", command(request("native_error", None)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(native_error["metadata"], json!({ "native": true }));
    assert_eq!(native_error["response"]["subtype"], json!("error"));
    port.command("local", command(request("release", None)))
        .await
        .unwrap()
        .unwrap();
    let replies = [
        a.await.unwrap().unwrap().unwrap(),
        b.await.unwrap().unwrap().unwrap(),
    ];
    assert_eq!(
        replies.map(|reply| reply["response"]["request_id"].clone()),
        [json!("native-a"), json!("native-b")]
    );
    let result = wait_for(|| {
        local
            .lock()
            .unwrap()
            .iter()
            .find(|event| event["type"] == json!("native-record"))
            .cloned()
    })
    .await;
    assert_eq!(
        result,
        json!({ "type": "native-record", "record": { "type": "result", "subtype": "success",
            "is_error": false, "result": "explicit permission received",
            "echoedAnswer": permission, "session_id": "native-history" } })
    );
    assert_eq!(*other.lock().unwrap(), Vec::<Value>::new());
    assert_eq!(port.stop("local").await.unwrap(), PortOutcome::Confirmed);
    assert_eq!(inspect(&port, "other").await["argv"][0], json!("normal"));
    rejects_code(
        port.command("other", command(json!({ "type": "compact" }))),
        CoreErrorCode::HarnessRejected,
    )
    .await;
    assert_eq!(port.stop("other").await.unwrap(), PortOutcome::Confirmed);
}

#[tokio::test(flavor = "current_thread")]
async fn claude_harness_a_full_permission_request_permits_an_immediate_explicit_answer() {
    let port = own("normal", 1000.0);
    let ports: HarnessPorts = Arc::new(Mutex::new(BTreeMap::from([(
        "opaque-native".to_owned(),
        Arc::clone(&port) as Arc<dyn HarnessPort>,
    )])));
    let core = Arc::new(SessionCore::with_registry(create_harness_registry(
        ports,
        "opaque-native",
    )));
    core.create("local", Some("opaque-native")).unwrap();
    core.create("other", Some("opaque-native")).unwrap();
    core.start("local").await.unwrap();
    core.start("other").await.unwrap();
    let permission = json!({ "type": "control_request", "request_id": "permission-complex",
        "session_id": "other",
        "request": { "subtype": "can_use_tool", "tool_name": "Read", "tool_use_id": "genuine-tool",
            "input": { "paths": ["a", "b"], "nested": { "safe": false } },
            "permission_suggestions": [{ "type": "addRules", "rules": [{ "toolName": "Read" }] }],
            "future": [1] } });
    let answer = json!({ "type": "control_response", "response": { "subtype": "success",
        "request_id": "permission-complex",
        "response": { "behavior": "allow", "updatedInput": { "paths": ["operator-selected"] },
            "updatedPermissions": [] } } });
    let cancellation = json!({ "type": "control_cancel_request",
        "request_id": "permission-complex", "future": true });
    let result = json!({ "type": "result", "session_id": "other",
        "subtype": "error_during_execution", "is_error": true, "errors": ["native error"],
        "usage": { "input_tokens": 3 }, "modelUsage": { "native": [1] }, "future": [true] });
    let records: Arc<Mutex<Vec<Value>>> = Arc::default();
    let immediate: ImmediateAnswer = Arc::default();
    let subscription = core
        .subscribe({
            let (core, records, immediate, answer) = (
                Arc::clone(&core),
                Arc::clone(&records),
                Arc::clone(&immediate),
                answer.clone(),
            );
            Arc::new(move |event: &CoreEvent| {
                let CoreEvent::NativeRecord { record, session_id } = event else {
                    return;
                };
                assert_eq!(session_id, "local");
                // TS proves the record frozen (`Object.isFrozen`); a Rust event is an owned value.
                records.lock().unwrap().push(record.clone());
                if record["type"] == json!("control_request") {
                    *immediate.lock().unwrap() =
                        Some(core.command("local", command(answer.clone())));
                }
            })
        })
        .unwrap();
    assert_eq!(
        core.command(
            "local",
            command(json!({ "type": "fixture_emit",
                "records": [permission.clone(), cancellation.clone(), result.clone()] }))
        )
        .await
        .unwrap(),
        json!({ "kind": "written" })
    );
    wait_for(|| {
        records
            .lock()
            .unwrap()
            .iter()
            .any(|record| record.get("echoedAnswer").is_some())
            .then_some(())
    })
    .await;
    let immediate = immediate
        .lock()
        .unwrap()
        .take()
        .expect("the immediate answer was issued");
    assert_eq!(immediate.await.unwrap(), json!({ "kind": "written" }));
    let records = records.lock().unwrap().clone();
    assert_eq!(
        records
            .iter()
            .filter(|record| record.get("echoedAnswer").is_none())
            .cloned()
            .collect::<Vec<Value>>(),
        vec![permission, cancellation, result]
    );
    assert_eq!(
        records
            .iter()
            .find(|record| record.get("echoedAnswer").is_some())
            .expect("the echoed answer")["echoedAnswer"],
        answer
    );
    assert_eq!(
        core.reply(
            "local",
            QuestionReply::Confirm {
                request_id: "permission-complex".into(),
                confirmed: true,
            }
        )
        .await
        .unwrap(),
        ReplyOutcome::Rejected
    );
    assert_eq!(
        core.get("other").unwrap(),
        view("other", SessionStatus::Running, Some("opaque-native"))
    );
    drop(subscription);
    core.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn claude_harness_native_text_and_tools_reach_the_bound_local_core_source() {
    let port = own("normal", 1000.0);
    let core = Arc::new(SessionCore::with_port(port));
    core.create("local", None).unwrap();
    core.start("local").await.unwrap();
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let subscription = core
        .subscribe({
            let seen = Arc::clone(&seen);
            Arc::new(move |event: &CoreEvent| {
                if matches!(event, CoreEvent::Session { .. }) {
                    return;
                }
                let value = serde_json::to_value(event).expect("serializable");
                assert_eq!(value["sessionId"], json!("local"));
                seen.lock().unwrap().push(value);
            })
        })
        .unwrap();
    let records = vec![
        json!({ "type": "stream_event", "session_id": "unrelated-history", "event": {
            "type": "content_block_delta", "index": 0,
            "delta": { "type": "text_delta", "text": "actual 🙂" } } }),
        json!({ "type": "stream_event", "event": { "type": "content_block_delta", "index": 0,
            "delta": { "type": "thinking_delta", "thinking": "private" } } }),
        json!({ "type": "assistant", "message": { "content": [
            { "type": "text", "text": "final duplicate" },
            { "type": "tool_use", "id": "native-tool", "name": "Read",
                "input": { "path": "file" } }] } }),
        json!({ "type": "system", "text": "private" }),
        json!({ "type": "result", "is_error": false, "subtype": "success",
            "future": "turn-not-background-end" }),
        json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": "native-tool",
                "content": "native tool output", "is_error": false }] } }),
        json!({ "type": "result", "is_error": true, "errors": ["native full error"],
            "marker": "done" }),
    ];
    core.command(
        "local",
        command(json!({ "type": "fixture_emit", "records": records })),
    )
    .await
    .unwrap();
    wait_for(|| {
        seen.lock()
            .unwrap()
            .iter()
            .find(|event| {
                event["type"] == json!("native-record")
                    && event["record"]["marker"] == json!("done")
            })
            .cloned()
    })
    .await;
    let events = seen.lock().unwrap().clone();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == json!("text"))
            .cloned()
            .collect::<Vec<Value>>(),
        [json!({ "type": "text", "sessionId": "local", "text": "actual 🙂" })]
    );
    // TS proves the tool args frozen (`Object.isFrozen`); a Rust event is an owned value.
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == json!("tool"))
            .cloned()
            .collect::<Vec<Value>>(),
        [
            json!({ "type": "tool", "sessionId": "local", "phase": "start",
                "toolCallId": "native-tool", "toolName": "Read", "args": { "path": "file" } }),
            json!({ "type": "tool", "sessionId": "local", "phase": "end",
                "toolCallId": "native-tool", "toolName": "Read",
                "result": "native tool output", "isError": false }),
        ]
    );
    assert!(
        !serde_json::to_string(&events)
            .expect("serializable")
            .contains("private")
    );
    drop(subscription);
    core.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn claude_harness_unknown_cleanup_retains_ownership_and_a_retry_uses_the_observed_exit() {
    let port = own("ignore-term", 100.0);
    port.start("local".to_owned(), noop_emitter())
        .await
        .unwrap();
    // The child this port owns, as the TS test records before it terminates the fake itself; the
    // Rust fake exits on its own, so the port's own SIGTERM is the only signal ever sent.
    assert!(inspect(&port, "local").await["pid"].is_u64());
    let pending = tokio::spawn({
        let port = Arc::clone(&port);
        async move { port.command("local", command(request("hold", None))).await }
    });
    tokio::task::yield_now().await;
    assert_eq!(port.stop("local").await.unwrap(), PortOutcome::Unknown);
    assert_eq!(pending.await.unwrap().unwrap(), None);
    assert_eq!(
        port.start("local".to_owned(), noop_emitter())
            .await
            .unwrap(),
        PortOutcome::Rejected
    );
    rejects_code(
        port.command("local", command(json!({ "type": "user" }))),
        CoreErrorCode::HarnessUnknown,
    )
    .await;
    // The fake keeps running through stdin EOF and SIGTERM and exits by itself two seconds later:
    // the explicit retry observes that exit.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut retry = port.stop("local").await.unwrap();
    while retry != PortOutcome::Confirmed {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the owned fake never exited"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        retry = port.stop("local").await.unwrap();
    }
    assert_eq!(port.stop("local").await.unwrap(), PortOutcome::Confirmed);
}

async fn claude_harness_a_loss_never_manufactures_a_native_failure(operation: &str) {
    let port = own("normal", 1000.0);
    let seen = Arc::new(Mutex::new(Vec::new()));
    port.start("local".to_owned(), harness_emitter(Arc::clone(&seen)))
        .await
        .unwrap();
    let pending = tokio::spawn({
        let port = Arc::clone(&port);
        async move { port.command("local", command(request("hold", None))).await }
    });
    tokio::task::yield_now().await;
    assert_eq!(
        port.command("local", command(json!({ "type": operation })))
            .await
            .unwrap(),
        Some(json!({ "kind": "written" }))
    );
    assert_eq!(pending.await.unwrap().unwrap(), None);
    rejects_code(
        port.command("local", command(json!({ "type": "user" }))),
        CoreErrorCode::HarnessUnknown,
    )
    .await;
    assert_eq!(*seen.lock().unwrap(), Vec::<Value>::new());
    assert_eq!(port.stop("local").await.unwrap(), PortOutcome::Confirmed);
}

macro_rules! loss_cases {
    ($($name:ident => $operation:literal),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_harness_a_loss_never_manufactures_a_native_failure($operation).await;
            }
        )*
    };
}

loss_cases! {
    claude_harness_a_malformed_frame_loses_the_pending_answer => "fixture_malformed",
    claude_harness_a_stdout_eof_loses_the_pending_answer => "fixture_eof",
    claude_harness_a_child_exit_loses_the_pending_answer => "fixture_exit",
}

#[tokio::test(flavor = "current_thread")]
async fn claude_harness_an_idle_exit_fact_survives_until_explicit_cleanup() {
    let port = own("normal", 1000.0);
    let core = Arc::new(SessionCore::with_port(port));
    core.create("local", None).unwrap();
    core.start("local").await.unwrap();
    // The TS test awaits the write without asserting it: the fake may exit before the write is
    // reported as written.
    let _ = core
        .command("local", command(json!({ "type": "fixture_exit" })))
        .await;
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert_eq!(core.get("local").unwrap().status, SessionStatus::Running);
    rejects_code(
        core.command("local", command(request("inspect", None))),
        CoreErrorCode::HarnessUnknown,
    )
    .await;
    assert_eq!(
        core.stop("local").await.unwrap().status,
        SessionStatus::Stopped
    );
    core.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn claude_harness_a_missing_trusted_executable_is_unknown_not_readiness() {
    let missing = temp_dir("missing").join("nonexistent-claude-fixture-executable");
    let port = create_claude_harness(ClaudeLaunch {
        executable: Some(missing.to_string_lossy().into_owned()),
        stop_deadline_ms: Some(100.0),
        ..Default::default()
    })
    .expect("a valid launch");
    assert_eq!(
        port.start("local".to_owned(), noop_emitter())
            .await
            .unwrap(),
        PortOutcome::Unknown
    );
    // No session was registered: nothing owns a child that could be stopped.
    assert_eq!(port.stop("local").await.unwrap(), PortOutcome::Rejected);
    // And the same start is unknown again, not the rejection of a duplicate id.
    assert_eq!(
        port.start("local".to_owned(), noop_emitter())
            .await
            .unwrap(),
        PortOutcome::Unknown
    );
}
