//! test/api-disconnect.test.ts: a command whose client is gone.

mod common;

use std::sync::Arc;

use common::ApiFixture;
use llm_sessiond_core::{HarnessEvent, HarnessPort};
use llm_sessiond_test_support::{Deferred, RequestSpec, deferred, fake_port};
use serde_json::{Value, json};

#[tokio::test(flavor = "current_thread")]
async fn api_disconnect_command_keeps_no_cancellation_retry_stop_or_history_replay() {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    let entered: Deferred<()> = deferred();
    let gate: Deferred<Value> = deferred();
    let finished: Deferred<()> = deferred();
    let gate_port = gate.clone();
    let entered_port = entered.clone();
    let finished_port = finished.clone();
    port.set_command_operation(move |_| {
        let entered = entered_port.clone();
        let gate = gate_port.clone();
        let finished = finished_port.clone();
        Box::pin(async move {
            entered.resolve(());
            let response = gate.wait().await;
            finished.resolve(());
            Ok(Some(response))
        })
    });
    let native_response = json!({ "type": "response", "id": "held-id", "command": "prompt",
        "success": true, "data": { "disposition": "handled" }, "optionalMetadata": { "preserved": true } });
    let mut initial = api.client.stream().await.expect("an event stream");
    api.running("s").await.unwrap();
    port.emit(
        "s",
        HarnessEvent::Text {
            text: "before-disconnect".into(),
        },
    );
    initial
        .next(|frame| {
            frame.event == "core"
                && frame.data["type"] == json!("text")
                && frame.data["text"] == json!("before-disconnect")
        })
        .await
        .expect("the frame of the session");
    let command = json!({ "type": "prompt", "message": "held", "streamingBehavior": "followUp" });
    let client = api.client.clone();
    let spec = client
        .authorized(RequestSpec::post("/sessions/s/command"))
        .with_json(&command);
    let request = tokio::spawn(async move { client.send(&spec).await });
    entered.wait().await;
    // The client is gone: the request fails, the command is not cancelled and nothing is retried.
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    initial.close();
    assert_eq!(
        api.client.request("/sessions/s", None).await.unwrap(),
        json!({ "sessionId": "s", "status": "running" })
    );
    let calls = port.commands();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "s");
    assert_eq!(Value::Object(calls[0].1 .0.clone()), command);
    assert!(port.stops().is_empty());
    port.emit(
        "s",
        HarnessEvent::Text {
            text: "while-disconnected".into(),
        },
    );
    gate.resolve(native_response);
    finished.wait().await;
    assert_eq!(
        api.client.request("/sessions/s", None).await.unwrap(),
        json!({ "sessionId": "s", "status": "running" })
    );
    let calls = port.commands();
    assert_eq!(calls.len(), 1);
    assert_eq!(Value::Object(calls[0].1 .0.clone()), command);
    assert!(port.stops().is_empty());
    // A new stream has no history: only the frames that arrive after it.
    let mut reconnected = api.client.stream().await.expect("an event stream");
    assert_eq!(reconnected.events().len(), 1);
    assert_eq!(reconnected.events()[0].event, "ready");
    assert_eq!(reconnected.events()[0].data, json!({}));
    port.emit(
        "s",
        HarnessEvent::Text {
            text: "future-only".into(),
        },
    );
    reconnected
        .next(|frame| {
            frame.event == "core"
                && frame.data["type"] == json!("text")
                && frame.data["text"] == json!("future-only")
        })
        .await
        .expect("the frame of the session");
    let stopped = api
        .client
        .request("/sessions/s/stop", Some(&json!({})))
        .await
        .unwrap();
    reconnected
        .next(|frame| {
            frame.event == "core"
                && frame.data["type"] == json!("session")
                && frame.data["session"]["status"] == json!("stopped")
        })
        .await
        .expect("the frame of the stop");
    let frames: Vec<Value> = reconnected
        .events()
        .iter()
        .map(|frame| json!({ "event": frame.event, "data": frame.data }))
        .collect();
    assert_eq!(
        frames,
        vec![
            json!({ "event": "ready", "data": {} }),
            json!({ "event": "core", "data": { "type": "text", "sessionId": "s", "text": "future-only" } }),
            json!({ "event": "core", "data": { "type": "session", "session": stopped } }),
        ]
    );
    let calls = port.commands();
    assert_eq!(calls.len(), 1);
    assert_eq!(Value::Object(calls[0].1 .0.clone()), command);
    assert_eq!(port.stops(), ["s"]);
    assert_eq!(
        api.client
            .request("/shutdown", Some(&json!({})))
            .await
            .unwrap(),
        json!({ "stoppedSessionIds": [], "uncertainSessionIds": [], "failedSessionIds": [] })
    );
    api.daemon.closed().await;
    reconnected.close();
    api.close().await;
}
