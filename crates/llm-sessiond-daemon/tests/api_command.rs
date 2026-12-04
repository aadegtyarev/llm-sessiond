//! test/api-command.test.ts: the commands, their shape and their results.

mod common;

use std::sync::Arc;

use common::ApiFixture;
use llm_sessiond_core::{CoreError, CoreErrorCode, HarnessEvent, HarnessPort};
use llm_sessiond_test_support::{Deferred, RequestSpec, deferred, fake_port};
use serde_json::{Map, Value, json};

/// The command of one recorded call.
fn recorded(command: &llm_sessiond_api::NativeCommand) -> Value {
    Value::Object(command.0.clone())
}

/// `api compact: same command path {body}`.
async fn api_compact_same_command_path(body: Value) {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.unwrap();
    let result = json!({
        "id": "r", "type": "response", "command": "compact", "success": true,
        "data": { "summary": "whole", "firstKeptEntryId": "entry", "tokensBefore": 150000,
            "estimatedTokensAfter": 123, "usage": [1], "details": { "opaque": true } },
        "future": ["metadata"],
    });
    let answer = Arc::new(result.clone());
    port.set_command_operation(move |_| {
        let answer = Arc::clone(&answer);
        Box::pin(async move { Ok(Some((*answer).clone())) })
    });
    assert_eq!(
        api.client
            .request("/sessions/s/compact", Some(&body))
            .await
            .unwrap(),
        result
    );
    let mut as_command = body.as_object().unwrap().clone();
    as_command.insert("type".into(), json!("compact"));
    assert_eq!(
        api.client
            .request(
                "/sessions/s/command",
                Some(&Value::Object(as_command.clone()))
            )
            .await
            .unwrap(),
        result
    );
    let calls: Vec<Value> = port
        .commands()
        .iter()
        .map(|(_, command)| recorded(command))
        .collect();
    assert_eq!(
        calls,
        vec![Value::Object(as_command.clone()), Value::Object(as_command)]
    );
    api.close().await;
}

/// The generated cases of the TS loop: one test per body.
macro_rules! compact_cases {
    ($($name:ident => $body:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                api_compact_same_command_path($body).await;
            }
        )*
    };
}

compact_cases! {
    api_command_compact_same_command_path_empty => json!({}),
    api_command_compact_same_command_path_empty_instructions => json!({ "customInstructions": "" }),
    api_command_compact_same_command_path_preserve_details => json!({ "customInstructions": "preserve details" }),
}

/// `api {path}: auth/schema before effects; Native errors remain whole HTTP200`.
async fn api_command_auth_and_schema_before_effects(path: &str) {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.unwrap();
    let valid = if path == "compact" {
        json!({})
    } else {
        json!({ "type": "prompt" })
    };
    // Without a token there is no answer but the refusal.
    let spec = RequestSpec::post(&format!("/sessions/s/{path}")).with_json(&valid);
    let response = api.client.send(&spec).await.expect("an answer");
    assert_eq!(response.status, 401);
    let invalid: Vec<Value> = if path == "compact" {
        vec![
            json!({ "customInstructions": null }),
            json!({ "customInstructions": 4 }),
            json!({ "customInstructions": [] }),
            json!({ "type": "compact" }),
            json!({ "extra": true }),
            json!({ "customInstructions": "x", "extra": 1 }),
        ]
    } else {
        vec![
            json!({}),
            json!({ "type": "" }),
            json!({ "type": 1 }),
            json!({ "command": { "type": "prompt" } }),
        ]
    };
    for body in invalid {
        let response = api
            .client
            .request_status(&format!("/sessions/s/{path}"), Some(&body), 400)
            .await
            .expect("a refusal");
        assert_eq!(response, json!({ "error": { "code": "schema" } }));
    }
    assert!(port.commands().is_empty());
    // A native refusal is a whole answer, not an error of the API.
    let response = json!({
        "type": "response", "id": "error", "command": if path == "compact" { "compact" } else { "prompt" },
        "success": false, "error": "native refusal", "optional": { "busy": true },
    });
    let answer = Arc::new(response.clone());
    port.set_command_operation(move |_| {
        let answer = Arc::clone(&answer);
        Box::pin(async move { Ok(Some((*answer).clone())) })
    });
    assert_eq!(
        api.client
            .request(&format!("/sessions/s/{path}"), Some(&valid))
            .await
            .unwrap(),
        response
    );
    assert_eq!(port.commands().len(), 1);
    api.close().await;
}

/// The generated cases of the TS loop: one test per path.
macro_rules! auth_cases {
    ($($name:ident => $path:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                api_command_auth_and_schema_before_effects($path).await;
            }
        )*
    };
}

auth_cases! {
    api_command_command_auth_and_schema_before_effects => "command",
    api_command_compact_auth_and_schema_before_effects => "compact",
}

/// `api {operation}: shape parity, validation precedes Core lookup and port effects`.
async fn api_command_shape_parity(operation: &str) {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.unwrap();
    let invalid: Vec<Value> = if operation == "command" {
        let mut bodies = vec![json!({})];
        for kind in [
            json!(""),
            json!(null),
            json!(0),
            json!(false),
            json!([]),
            json!({}),
        ] {
            let mut body = Map::new();
            body.insert("type".into(), kind);
            bodies.push(Value::Object(body));
        }
        bodies
    } else {
        let mut bodies = Vec::new();
        for value in [json!(null), json!(0), json!(false), json!([]), json!({})] {
            let mut body = Map::new();
            body.insert("customInstructions".into(), value);
            bodies.push(Value::Object(body));
        }
        bodies.extend([
            json!({ "type": "compact" }),
            json!({ "extra": true }),
            json!({ "customInstructions": "", "extra": true }),
        ]);
        bodies
    };
    for body in invalid {
        for id in ["s", "missing"] {
            let response = api
                .client
                .request_status(&format!("/sessions/{id}/{operation}"), Some(&body), 400)
                .await
                .expect("a refusal");
            assert_eq!(response, json!({ "error": { "code": "schema" } }));
        }
    }
    assert!(port.commands().is_empty());
    let valid: Vec<Value> = if operation == "command" {
        vec![
            json!({ "type": " \t\n" }),
            json!({ "type": "future_native", "arbitrary": { "nested": [1, null, "🙂"] } }),
            json!({ "type": "control_response", "response": { "request_id": "q",
                "response": { "behavior": "deny" } }, "extra": true }),
        ]
    } else {
        vec![
            json!({}),
            json!({ "customInstructions": "" }),
            json!({ "customInstructions": "preserve 🙂" }),
        ]
    };
    let count = valid.len();
    for body in valid {
        api.client
            .request(&format!("/sessions/s/{operation}"), Some(&body))
            .await
            .unwrap();
        let mut expected = body.as_object().unwrap().clone();
        if operation == "compact" {
            expected.insert("type".into(), json!("compact"));
        }
        let calls = port.commands();
        let last = calls.last().expect("the command was recorded");
        assert_eq!(last.0, "s");
        assert_eq!(recorded(&last.1), Value::Object(expected));
    }
    assert_eq!(port.commands().len(), count);
    api.close().await;
}

/// The generated cases of the TS loop: one test per operation.
macro_rules! shape_cases {
    ($($name:ident => $operation:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                api_command_shape_parity($operation).await;
            }
        )*
    };
}

shape_cases! {
    api_command_command_shape_parity => "command",
    api_command_compact_shape_parity => "compact",
}

#[tokio::test(flavor = "current_thread")]
async fn api_command_no_allowlist_file_guards_defaults_or_automatic_proof_requests() {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.unwrap();
    let commands = [
        json!({ "type": "prompt", "message": "no streaming default" }),
        json!({ "type": "switch_session", "sessionPath": "/Pi/chooses/history.jsonl" }),
        json!({ "type": "new_session" }),
        json!({ "type": "set_model", "provider": "any", "modelId": "native-owned", "persist": true }),
        json!({ "type": "abort" }),
        json!({ "type": "future_native_command", "metadata": [1] }),
    ];
    for command in commands {
        let answer = api
            .client
            .request("/sessions/s/command", Some(&command))
            .await
            .unwrap();
        assert_eq!(answer["success"], json!(true));
        let calls = port.commands();
        let last = calls.last().expect("the command was recorded");
        assert_eq!(last.0, "s");
        assert_eq!(recorded(&last.1), command);
    }
    assert_eq!(port.commands().len(), 6);
    for route in [
        "send", "cancel", "model", "settings", "reload", "register", "delete",
    ] {
        let response = api
            .client
            .request_status(&format!("/sessions/s/{route}"), Some(&json!({})), 404)
            .await
            .expect("a refusal");
        assert_eq!(response, json!({ "error": { "code": "route" } }));
    }
    api.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_command_delayed_concurrent_requests_resolve_independently() {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.unwrap();
    let started: Deferred<()> = deferred();
    let first: Deferred<Value> = deferred();
    let gate = started.clone();
    let held = first.clone();
    port.set_command_operation(move |command| {
        let started = gate.clone();
        let first = held.clone();
        Box::pin(async move {
            if command.0.get("type") == Some(&json!("compact")) {
                started.resolve(());
                return Ok(Some(first.wait().await));
            }
            Ok(Some(
                json!({ "type": "response", "id": "second", "command": command.0["type"],
                "success": true, "data": { "disposition": "queued" } }),
            ))
        })
    });
    let client = api.client.clone();
    let compact = tokio::spawn(async move {
        client
            .request("/sessions/s/compact", Some(&json!({})))
            .await
            .expect("an answer")
    });
    started.wait().await;
    // An event of the session is not the answer of the command.
    port.emit(
        "s",
        HarnessEvent::Text {
            text: "intermediate".into(),
        },
    );
    let second = api
        .client
        .request("/sessions/s/command", Some(&json!({ "type": "abort" })))
        .await
        .unwrap();
    assert_eq!(second["id"], json!("second"));
    assert!(
        !compact.is_finished(),
        "the compact command is still pending"
    );
    first.resolve(
        json!({ "type": "response", "id": "first", "command": "compact",
        "success": true, "data": { "summary": "done" } }),
    );
    assert_eq!(compact.await.unwrap()["id"], json!("first"));
    api.close().await;
}

/// `api compact: {mode} maps only absent response to safe 409`.
async fn api_compact_only_absent_response_maps_to_safe_409(mode: &str) {
    let port = fake_port();
    let mode = mode.to_owned();
    let gate = mode.clone();
    port.set_command_operation(move |_| {
        let mode = gate.clone();
        Box::pin(async move {
            match mode.as_str() {
                // The port refuses the operation itself.
                "unsupported" => Err(CoreError::new(CoreErrorCode::HarnessRejected)),
                // The port failed in a way the daemon must not report.
                "exception" => panic!("private config/diagnostics"),
                // The response was lost.
                _ => Ok(None),
            }
        })
    });
    let token = "a".repeat(43);
    let daemon = llm_sessiond_daemon::listen_daemon(&token, 0, port as Arc<dyn HarnessPort>)
        .await
        .expect("the daemon listens");
    let client = llm_sessiond_test_support::ApiClient::new(daemon.port(), &token);
    client
        .request("/sessions", Some(&json!({ "sessionId": "s" })))
        .await
        .unwrap();
    client
        .request("/sessions/s/start", Some(&json!({})))
        .await
        .unwrap();
    let response = client
        .request_status("/sessions/s/compact", Some(&json!({})), 409)
        .await
        .expect("a refusal");
    let code = if mode == "unsupported" {
        "harness-rejected"
    } else {
        "harness-unknown"
    };
    assert_eq!(response, json!({ "error": { "code": code } }));
    daemon.close().await;
    daemon.closed().await;
}

/// The generated cases of the TS loop: one test per mode.
macro_rules! outcome_cases {
    ($($name:ident => $mode:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                api_compact_only_absent_response_maps_to_safe_409($mode).await;
            }
        )*
    };
}

outcome_cases! {
    api_command_compact_unsupported_maps_to_safe_409 => "unsupported",
    api_command_compact_loss_maps_to_safe_409 => "loss",
    api_command_compact_exception_maps_to_safe_409 => "exception",
}

/// `api command: full prompt {disposition} and unmodified client parameters`.
async fn api_command_full_prompt_and_unmodified_parameters(disposition: &str) {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.unwrap();
    let command = json!({ "type": "prompt", "message": "busy", "streamingBehavior": "followUp",
        "images": [{ "data": "opaque" }] });
    let response = json!({ "type": "response", "id": "native-id", "command": "prompt", "success": true,
        "data": { "disposition": disposition, "optional": { "usage": [1] } }, "metadata": { "future": true } });
    let answer = Arc::new(response.clone());
    port.set_command_operation(move |_| {
        let answer = Arc::clone(&answer);
        Box::pin(async move { Ok(Some((*answer).clone())) })
    });
    assert_eq!(
        api.client
            .request("/sessions/s/command", Some(&command))
            .await
            .unwrap(),
        response
    );
    let calls = port.commands();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "s");
    assert_eq!(recorded(&calls[0].1), command);
    api.close().await;
}

/// The generated cases of the TS loop: one test per disposition.
macro_rules! disposition_cases {
    ($($name:ident => $disposition:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                api_command_full_prompt_and_unmodified_parameters($disposition).await;
            }
        )*
    };
}

disposition_cases! {
    api_command_full_prompt_started => "started",
    api_command_full_prompt_queued => "queued",
    api_command_full_prompt_handled => "handled",
    api_command_full_prompt_future_native_value => "future-native-value",
}
