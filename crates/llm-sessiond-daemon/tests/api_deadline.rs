//! docs/api-reference.md «Пределы»: the 15 s request timeout is not a native response deadline.
//!
//! Both cases run on a paused clock, so the deadline passes without the test waiting for it.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ApiFixture;
use llm_sessiond_core::HarnessPort;
use llm_sessiond_test_support::{Deferred, deferred, fake_port};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The deadline of the request receipt, and more than it.
const PAST_THE_DEADLINE: Duration = Duration::from_secs(30);

/// A body that never arrives is answered with a bare 408 once the deadline passed.
#[tokio::test(start_paused = true)]
async fn api_deadline_body_that_never_arrives_is_answered_408() {
    let api = ApiFixture::start(fake_port() as Arc<dyn HarnessPort>).await;
    let payload = r#"{"sessionId":"late"}"#;
    let mut socket = TcpStream::connect(("127.0.0.1", api.client.port()))
        .await
        .expect("the daemon accepts");
    // The head promises a body the client never sends.
    let head = format!(
        "POST /sessions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        api.client.port(),
        api.token,
        payload.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    socket.flush().await.unwrap();
    let mut answer = Vec::new();
    socket.read_to_end(&mut answer).await.unwrap();
    let answer = String::from_utf8(answer).expect("a text answer");
    let (head, body) = answer.split_once("\r\n\r\n").expect("a complete answer");
    assert!(
        head.starts_with("HTTP/1.1 408 "),
        "the request was refused: {head}"
    );
    assert!(body.is_empty(), "the answer of the parser is bare: {body}");
    // Nothing reached the Core: the session was not created.
    assert_eq!(
        api.client.request("/sessions", None).await.unwrap(),
        json!([])
    );
    api.close().await;
}

/// A route that outlives the deadline still answers: the effect and its answer are not cut off.
#[tokio::test(start_paused = true)]
async fn api_deadline_route_slower_than_the_request_timeout_still_answers_200() {
    let port = fake_port();
    let entered: Deferred<()> = deferred();
    let gate: Deferred<Value> = deferred();
    let entered_port = entered.clone();
    let gate_port = gate.clone();
    port.set_command_operation(move |_| {
        let entered = entered_port.clone();
        let gate = gate_port.clone();
        Box::pin(async move {
            entered.resolve(());
            Ok(Some(gate.wait().await))
        })
    });
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    api.running("s").await.unwrap();
    let client = api.client.clone();
    let command = tokio::spawn(async move {
        client
            .request("/sessions/s/command", Some(&json!({ "type": "prompt" })))
            .await
    });
    entered.wait().await;
    // The whole request deadline passes while the port holds the command.
    tokio::time::sleep(PAST_THE_DEADLINE).await;
    let native_response = json!({ "type": "response", "id": "slow", "command": "prompt",
        "success": true, "data": { "disposition": "handled" } });
    gate.resolve(native_response.clone());
    assert_eq!(command.await.unwrap().expect("the answer"), native_response);
    assert_eq!(port.commands().len(), 1);
    api.close().await;
}
