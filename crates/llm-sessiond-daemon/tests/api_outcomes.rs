//! test/api-outcomes.test.ts: the replies, the shutdown summary and the startup question.

mod common;

use std::sync::{Arc, Mutex};

use common::ApiFixture;
use llm_sessiond_core::{
    HarnessEmitter, HarnessEvent, HarnessPort, NativeQuestion, PortOutcome, ReplyOutcome,
};
use llm_sessiond_test_support::{Deferred, deferred, fake_port};
use serde_json::{Value, json};

#[tokio::test(flavor = "current_thread")]
async fn api_outcomes_validates_replies_before_core_and_preserves_written_rejected_unknown() {
    let port = fake_port();
    let outcome = Arc::new(Mutex::new(ReplyOutcome::Written));
    let replies: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&replies);
    let scripted = Arc::clone(&outcome);
    port.set_reply(move |id, reply| {
        recorded
            .lock()
            .unwrap()
            .push((id.to_owned(), serde_json::to_value(&reply).unwrap()));
        let outcome = *scripted.lock().unwrap();
        Box::pin(async move { Ok(outcome) })
    });
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.unwrap();
    for body in [
        json!({}),
        json!({ "requestId": "", "method": "input", "value": "" }),
        json!({ "requestId": "q", "method": "confirm", "value": true }),
        json!({ "requestId": "q", "method": "input", "value": "x", "cancelled": true }),
        json!({ "requestId": "q", "method": "input", "value": 1 }),
        json!({ "requestId": "q", "method": "other", "cancelled": true }),
    ] {
        assert_eq!(
            api.client
                .request_status("/sessions/s/reply", Some(&body), 400)
                .await
                .expect("a refusal"),
            json!({ "error": { "code": "schema" } })
        );
    }
    assert_eq!(replies.lock().unwrap().len(), 0);
    for (kind, name) in [
        (ReplyOutcome::Written, "written"),
        (ReplyOutcome::Rejected, "rejected"),
        (ReplyOutcome::Unknown, "unknown"),
    ] {
        *outcome.lock().unwrap() = kind;
        assert_eq!(
            api.client
                .request(
                    "/sessions/s/reply",
                    Some(&json!({ "requestId": "q", "method": "confirm", "confirmed": true }))
                )
                .await
                .unwrap(),
            json!({ "kind": name })
        );
        assert_eq!(
            api.client.request("/sessions/s", None).await.unwrap(),
            json!({ "sessionId": "s", "status": "running" })
        );
    }
    assert_eq!(replies.lock().unwrap().len(), 3);
    api.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_outcomes_shutdown_closes_admission_and_reports_uncertain_and_failed_cleanup() {
    let port = fake_port();
    let gate: Deferred<PortOutcome> = deferred();
    let entered: Deferred<()> = deferred();
    let stops: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&stops);
    let gate_port = gate.clone();
    let entered_port = entered.clone();
    port.set_stop(move |id| {
        let id = id.to_owned();
        recorded.lock().unwrap().push(id.clone());
        let gate = gate_port.clone();
        let entered = entered_port.clone();
        Box::pin(async move {
            if id == "a" {
                entered.resolve(());
                return Ok(gate.wait().await);
            }
            Ok(PortOutcome::Rejected)
        })
    });
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("a").await.unwrap();
    api.running("b").await.unwrap();
    let client = api.client.clone();
    let shutdown = tokio::spawn(async move { client.request("/shutdown", Some(&json!({}))).await });
    entered.wait().await;
    // Admission is closed from the first statement of the shutdown, not when its cleanup is over.
    assert_eq!(
        api.client
            .request_status("/sessions", None, 503)
            .await
            .expect("a refusal"),
        json!({ "error": { "code": "closed" } })
    );
    assert_eq!(
        api.client
            .request_status("/sessions", Some(&json!({ "sessionId": "late" })), 503)
            .await
            .expect("a refusal"),
        json!({ "error": { "code": "closed" } })
    );
    gate.resolve(PortOutcome::Unknown);
    assert_eq!(
        shutdown.await.unwrap().expect("the summary"),
        json!({
            "stoppedSessionIds": [],
            "uncertainSessionIds": ["a"],
            "failedSessionIds": ["b"],
        })
    );
    assert_eq!(*stops.lock().unwrap(), vec!["a".to_owned(), "b".to_owned()]);
    api.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_outcomes_permits_immediate_reply_to_startup_question_before_start_ack() {
    let port = fake_port();
    let ready: Deferred<PortOutcome> = deferred();
    let emitted: Arc<Mutex<Option<HarnessEmitter>>> = Arc::new(Mutex::new(None));
    let captured = Arc::clone(&emitted);
    let held = ready.clone();
    port.set_start(move |_id, emit| {
        *captured.lock().unwrap() = Some(Arc::clone(&emit));
        emit(HarnessEvent::Question {
            question: NativeQuestion::Input {
                request_id: "startup-q".into(),
                title: "startup".into(),
                timeout: None,
                placeholder: None,
            },
        });
        let held = held.clone();
        Box::pin(async move { Ok(held.wait().await) })
    });
    let released = ready.clone();
    port.set_reply(move |_id, _reply| {
        released.resolve(PortOutcome::Confirmed);
        Box::pin(async { Ok(ReplyOutcome::Written) })
    });
    port.set_command_operation(|_| Box::pin(async { Ok(None) }));
    port.set_stop(|_| Box::pin(async { Ok(PortOutcome::Confirmed) }));
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    let mut stream = api.client.stream().await.expect("an event stream");
    api.client
        .request("/sessions", Some(&json!({ "sessionId": "s" })))
        .await
        .unwrap();
    let client = api.client.clone();
    let start =
        tokio::spawn(async move { client.request("/sessions/s/start", Some(&json!({}))).await });
    stream
        .next(|frame| frame.event == "core" && frame.data["type"] == json!("question"))
        .await
        .expect("the question of the startup");
    assert!(emitted.lock().unwrap().is_some());
    assert_eq!(
        api.client
            .request(
                "/sessions/s/reply",
                Some(&json!({ "requestId": "startup-q", "method": "input", "value": "explicit" }))
            )
            .await
            .unwrap(),
        json!({ "kind": "written" })
    );
    assert_eq!(start.await.unwrap().unwrap()["status"], json!("running"));
    stream.close();
    api.close().await;
}
