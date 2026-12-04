//! test/api-overflow.test.ts: a paused consumer overflows only its own stream.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ApiFixture;
use llm_sessiond_core::{HarnessEvent, HarnessPort};
use llm_sessiond_test_support::fake_port;
use serde_json::json;

/// How long the slow stream may take to be closed after the bounded workload.
const LOSS_DEADLINE: Duration = Duration::from_secs(5);

/// A paused TCP consumer competes with an actively reading HTTP/SSE consumer.
#[tokio::test(flavor = "current_thread")]
async fn api_overflow_closes_only_the_slow_consumer_and_keeps_core_and_fast_stream_usable() {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    let mut fast = api.client.stream().await.expect("the fast stream");
    let mut slow = api.client.open_events().await.expect("the slow stream");
    assert_eq!(slow.status(), 200);
    api.running("s").await.unwrap();
    // A finite producer budget, not a sleep or an assumed socket buffer size. The fast receipt of
    // each marker causally paces the writes while the slow consumer stays paused.
    for index in 0..512 {
        let marker = format!("{index}:");
        let text = format!("{marker}{}", "x".repeat(32_768));
        port.emit("s", HarnessEvent::Text { text });
        fast.next(|frame| {
            frame.event == "core"
                && frame.data["type"] == json!("text")
                && frame.data["text"]
                    .as_str()
                    .is_some_and(|text| text.starts_with(&marker))
        })
        .await
        .expect("the frame of the fast stream");
    }
    // The slow consumer reads now; its stream was closed by the daemon, not truncated.
    tokio::time::timeout(LOSS_DEADLINE, slow.read_to_end())
        .await
        .expect("the slow stream is closed after the bounded overflow workload")
        .expect("the bytes the slow stream received");
    assert_eq!(
        api.client.request("/sessions/s", None).await.unwrap()["status"],
        json!("running")
    );
    assert_eq!(
        api.client
            .request(
                "/sessions/s/command",
                Some(&json!({ "type": "prompt", "message": "still usable" }))
            )
            .await
            .unwrap()["success"],
        json!(true)
    );
    port.emit(
        "s",
        HarnessEvent::Text {
            text: "after-overflow".into(),
        },
    );
    fast.next(|frame| {
        frame.event == "core"
            && frame.data["type"] == json!("text")
            && frame.data["text"] == json!("after-overflow")
    })
    .await
    .expect("the frame of the fast stream");
    assert_eq!(port.commands().len(), 1);
    slow.close();
    fast.close();
    api.close().await;
}
