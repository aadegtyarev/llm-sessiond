//! test/api-shutdown-state.test.ts: the admission gates of a shutdown and the one cleanup pass.

mod common;

use std::sync::Arc;

use common::ApiFixture;
use llm_sessiond_core::{HarnessPort, PortOutcome};
use llm_sessiond_test_support::{Deferred, RequestSpec, deferred, fake_port};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// `daemon rejects {operation} body completed after shutdown, with both admission gates intact`.
async fn api_shutdown_state_rejects_body_completed_after_shutdown(operation: &str) {
    let port = fake_port();
    let gate: Deferred<PortOutcome> = deferred();
    let entered: Deferred<()> = deferred();
    let gate_port = gate.clone();
    let entered_port = entered.clone();
    port.set_stop(move |_id| {
        entered_port.resolve(());
        let gate = gate_port.clone();
        Box::pin(async move { Ok(gate.wait().await) })
    });
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.unwrap();

    let path = if operation == "create" {
        "/sessions"
    } else {
        "/sessions/s/command"
    };
    let payload = if operation == "create" {
        r#"{"sessionId":"late"}"#
    } else {
        r#"{"type":"future","extra":1}"#
    };
    // A request whose body arrives in two parts: the daemon reads the first byte and waits.
    let mut socket = TcpStream::connect(("127.0.0.1", api.client.port()))
        .await
        .expect("the daemon accepts");
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        api.client.port(),
        api.token,
        payload.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.write_all(&payload.as_bytes()[..1]).await.unwrap();
    socket.flush().await.unwrap();
    // The barrier of the TS case is the `request` event of the pending request; here a later
    // request of the same listener is answered, which the accept loop and the single event thread
    // only reach after the pending connection was accepted and its handler started.
    assert_eq!(
        api.client.request("/sessions", None).await.unwrap(),
        json!([{ "sessionId": "s", "status": "running" }])
    );

    let closing = api.daemon.close();
    tokio::pin!(closing);
    tokio::select! {
        _ = entered.wait() => {}
        result = &mut closing => panic!("the close finished before the port cleanup: {result:?}"),
    }
    assert_eq!(port.stops(), ["s"]);
    // A fresh malformed body must be refused by the first gate, before JSON parsing.
    let spec = api
        .client
        .authorized(RequestSpec::post("/sessions").with_body("not-json"))
        .with_header("Content-Type", "application/json");
    let fresh = api.client.send(&spec).await.expect("an answer");
    assert_eq!(fresh.status, 503);
    assert_eq!(
        serde_json::from_slice::<Value>(&fresh.body).unwrap(),
        json!({ "error": { "code": "closed" } })
    );
    // The body of the pending request is completed after the shutdown started: the second gate.
    socket.write_all(&payload.as_bytes()[1..]).await.unwrap();
    socket.flush().await.unwrap();
    let mut answer = Vec::new();
    socket.read_to_end(&mut answer).await.unwrap();
    let answer = String::from_utf8(answer).expect("a text answer");
    let (head, body) = answer.split_once("\r\n\r\n").expect("a complete answer");
    assert!(
        head.starts_with("HTTP/1.1 503 "),
        "the pending request was refused: {head}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(body).unwrap(),
        json!({ "error": { "code": "closed" } })
    );
    // Neither gate let the request reach the Core.
    assert!(port.commands().is_empty());
    assert_eq!(port.starts(), ["s"]);
    assert_eq!(port.stops(), ["s"]);

    gate.resolve(PortOutcome::Confirmed);
    // The shutdown summary has no `late` session and no command: nothing was created.
    let summary = serde_json::to_value(closing.await).unwrap();
    assert_eq!(
        summary,
        json!({
            "stoppedSessionIds": ["s"],
            "uncertainSessionIds": [],
            "failedSessionIds": [],
        })
    );
    api.close().await;
}

/// The generated cases of the TS loop: one test per operation.
macro_rules! operation_cases {
    ($($name:ident => $operation:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                api_shutdown_state_rejects_body_completed_after_shutdown($operation).await;
            }
        )*
    };
}

operation_cases! {
    api_shutdown_state_rejects_create_body_completed_after_shutdown => "create",
    api_shutdown_state_rejects_command_body_completed_after_shutdown => "command",
}

#[tokio::test(flavor = "current_thread")]
async fn api_shutdown_state_public_close_and_http_shutdown_share_one_pending_cleanup() {
    let port = fake_port();
    let gate: Deferred<PortOutcome> = deferred();
    let entered: Deferred<()> = deferred();
    let gate_port = gate.clone();
    let entered_port = entered.clone();
    port.set_stop(move |_id| {
        entered_port.resolve(());
        let gate = gate_port.clone();
        Box::pin(async move { Ok(gate.wait().await) })
    });
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.unwrap();
    let client = api.client.clone();
    let shutdown = tokio::spawn(async move { client.request("/shutdown", Some(&json!({}))).await });
    entered.wait().await;
    // `Daemon::close` is an async fn, so calling it runs nothing: both closes are polled once
    // here, while the port stop of the one pass is still pending, which is where the TS case
    // asserts that no second pass was started.
    let mut first = Box::pin(api.daemon.close());
    let mut second = Box::pin(api.daemon.close());
    tokio::select! {
        biased;
        result = &mut first => panic!("the first close finished before the port cleanup: {result:?}"),
        result = &mut second => panic!("the second close finished before the port cleanup: {result:?}"),
        _ = entered.wait() => {}
    }
    assert_eq!(port.stops(), ["s"]);
    gate.resolve(PortOutcome::Confirmed);
    let summary = json!({
        "stoppedSessionIds": ["s"],
        "uncertainSessionIds": [],
        "failedSessionIds": [],
    });
    assert_eq!(shutdown.await.unwrap().expect("the summary"), summary);
    let (first, second) = tokio::join!(first, second);
    assert_eq!(serde_json::to_value(first).unwrap(), summary);
    assert_eq!(serde_json::to_value(second).unwrap(), summary);
    api.daemon.closed().await;
    assert_eq!(
        serde_json::to_value(api.daemon.close().await).unwrap(),
        summary
    );
    assert_eq!(port.stops(), ["s"]);
    api.close().await;
}
