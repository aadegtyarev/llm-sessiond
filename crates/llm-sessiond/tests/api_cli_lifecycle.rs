//! `test/api-cli-lifecycle.test.ts`: the real client process against the real daemon.
//!
//! Every case is the whole path — the binary, its stdin, its stdout, its exit code and the
//! effects on the Core behind the listener.

mod common;

use std::sync::Arc;

use serde_json::{Value, json};

use llm_sessiond_api::NativeCommand;
use llm_sessiond_core::{HarnessEvent, HarnessPort, PortOutcome, ReplyOutcome};
use llm_sessiond_test_support::{Deferred, deferred, fake_port};

use common::ApiFixture;

#[tokio::test(flavor = "current_thread")]
async fn api_cli_command_valid_stdin_below_the_body_limit_is_not_expanded_past_the_api_boundary() {
    let input = format!(
        "{{\"type\":\"future_native\",\"values\":[{}]}}",
        vec!["1e20"; 4000].join(",")
    );
    let command: Value = serde_json::from_str(&input).expect("a JSON command");
    // The TS case asserts that a re-serialization of this input is far over the body limit; in
    // this port `1e20` keeps its short form, so the boundary is the original payload itself.
    assert_eq!(input.len(), 20_035);
    let response = json!({
        "id": "boundary-r",
        "type": "response",
        "command": "future_native",
        "success": true,
        "data": { "accepted": true },
        "metadata": { "optional": ["preserved"] }
    });
    let port = fake_port();
    let answer = response.clone();
    port.set_command_operation(move |_| {
        let answer = answer.clone();
        Box::pin(async move { Ok(Some(answer)) })
    });
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.expect("the session runs");
    let outcome = api.launch(&["command", "s"], input.as_bytes()).done().await;
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stderr, "");
    assert_eq!(outcome.stdout, format!("{response}\n"));
    assert_eq!(
        port.commands(),
        vec![(
            "s".to_owned(),
            NativeCommand(command.as_object().unwrap().clone())
        )]
    );
    assert!(port.stops().is_empty());
    api.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_shutdown_http_200_uncertainty_stays_whole_json_and_exit_0() {
    let port = fake_port();
    port.set_stop(|_| Box::pin(async { Ok(PortOutcome::Unknown) }));
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.expect("the session runs");
    let outcome = api.launch(&["shutdown"], b"").done().await;
    assert_eq!(outcome.code, Some(0));
    assert_eq!(outcome.stderr, "");
    assert_eq!(
        serde_json::from_str::<Value>(outcome.stdout.trim_end()).expect("a JSON summary"),
        json!({
            "stoppedSessionIds": [],
            "uncertainSessionIds": ["s"],
            "failedSessionIds": []
        })
    );
    api.close().await;
}

/// `api-cli reply {kind}`: HTTP200 and exit 0 without a native ACK and without a hidden command.
async fn reply_case(kind: ReplyOutcome, name: &str) {
    let port = fake_port();
    port.set_reply(move |_, _| Box::pin(async move { Ok(kind) }));
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.expect("the session runs");
    let answer = json!({ "requestId": "q".repeat(1025), "method": "input", "value": "explicit" });
    let outcome = api
        .launch(&["reply", "s"], answer.to_string().as_bytes())
        .done()
        .await;
    assert_eq!(outcome.code, Some(0), "{name}");
    assert_eq!(
        outcome.stdout,
        format!("{{\"kind\":\"{name}\"}}\n"),
        "{name}"
    );
    assert_eq!(outcome.stderr, "", "{name}");
    assert!(port.commands().is_empty(), "{name}");
    assert!(port.stops().is_empty(), "{name}");
    assert_eq!(
        api.client
            .request("/sessions/s", None)
            .await
            .expect("the session"),
        json!({ "sessionId": "s", "status": "running" }),
        "{name}"
    );
    api.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_reply_written_is_http_200_exit_0_without_a_native_ack() {
    reply_case(ReplyOutcome::Written, "written").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_reply_unknown_is_http_200_exit_0_without_a_hidden_command() {
    reply_case(ReplyOutcome::Unknown, "unknown").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_reply_rejected_is_http_200_exit_0_without_a_hidden_command() {
    reply_case(ReplyOutcome::Rejected, "rejected").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_auth_full_api_401_before_effects_without_token_or_config_diagnostics() {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.expect("the session runs");
    api.write_config(
        json!({ "token": "b".repeat(43), "port": api.daemon.port() })
            .to_string()
            .as_bytes(),
    );
    let outcome = api
        .launch(
            &["command", "s"],
            b"{\"type\":\"prompt\",\"message\":\"not sent\"}",
        )
        .done()
        .await;
    assert_eq!(outcome.code, Some(1));
    assert_eq!(outcome.stdout, "{\"error\":{\"code\":\"auth\"}}\n");
    assert_eq!(outcome.stderr, "");
    assert!(port.commands().is_empty());
    assert!(port.stops().is_empty());
    api.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_disconnect_killed_clients_neither_stop_retry_abort_nor_replay() {
    let port = fake_port();
    let entered: Deferred<()> = deferred();
    let gate: Deferred<Value> = deferred();
    let finished: Deferred<()> = deferred();
    let (hook_entered, hook_gate, hook_finished) =
        (entered.clone(), gate.clone(), finished.clone());
    port.set_command_operation(move |_| {
        let (entered, gate, finished) = (
            hook_entered.clone(),
            hook_gate.clone(),
            hook_finished.clone(),
        );
        Box::pin(async move {
            entered.resolve(());
            let response = gate.wait().await;
            finished.resolve(());
            Ok(Some(response))
        })
    });
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.expect("the session runs");
    let events = api.launch(&["events"], b"");
    let pending = api.launch(&["command", "s"], b"{\"type\":\"compact\"}");
    let response = json!({
        "id": "r",
        "type": "response",
        "command": "compact",
        "success": true,
        "data": { "summary": "done" }
    });

    events.next(|frame| frame["event"] == json!("ready")).await;
    entered.wait().await;
    port.emit(
        "s",
        HarnessEvent::Text {
            text: "past".to_owned(),
        },
    );
    events
        .next(|frame| frame["event"] == json!("core") && frame["data"]["type"] == json!("text"))
        .await;
    pending.cleanup().await;
    events.cleanup().await;
    let calls = port.commands();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "s");
    assert_eq!(
        Value::Object(calls[0].1.0.clone()),
        json!({ "type": "compact" })
    );
    assert!(port.stops().is_empty());

    gate.resolve(response);
    finished.wait().await;
    let current = api.launch(&["get", "s"], b"").done().await;
    assert_eq!(current.code, Some(0));
    assert_eq!(
        serde_json::from_str::<Value>(current.stdout.trim_end()).expect("a JSON view"),
        json!({ "sessionId": "s", "status": "running" })
    );

    // A new stream has no history: only the frames that arrive after it.
    let reconnected = api.launch(&["events"], b"");
    reconnected
        .next(|frame| frame["event"] == json!("ready"))
        .await;
    port.emit(
        "s",
        HarnessEvent::Text {
            text: "future".to_owned(),
        },
    );
    reconnected
        .next(|frame| {
            frame["event"] == json!("core")
                && frame["data"]["type"] == json!("text")
                && frame["data"]["text"] == json!("future")
        })
        .await;
    assert_eq!(api.launch(&["stop", "s"], b"").done().await.code, Some(0));
    reconnected
        .next(|frame| {
            frame["event"] == json!("core")
                && frame["data"]["type"] == json!("session")
                && frame["data"]["session"]["status"] == json!("stopped")
        })
        .await;
    assert_eq!(api.launch(&["shutdown"], b"").done().await.code, Some(0));
    let last = reconnected.done().await;
    assert_eq!(last.code, Some(0));
    assert_eq!(last.stderr, "");
    let frames: Vec<Value> = last
        .stdout
        .trim_end()
        .split('\n')
        .map(|line| serde_json::from_str(line).expect("a JSON frame"))
        .collect();
    assert_eq!(
        frames,
        vec![
            json!({ "event": "ready", "data": {} }),
            json!({ "event": "core", "data": { "type": "text", "sessionId": "s", "text": "future" } }),
            json!({ "event": "core", "data": { "type": "session", "session": { "sessionId": "s", "status": "stopped" } } }),
        ]
    );
    assert_eq!(port.commands().len(), 1);
    assert_eq!(port.stops(), ["s"]);
    api.close().await;
}
