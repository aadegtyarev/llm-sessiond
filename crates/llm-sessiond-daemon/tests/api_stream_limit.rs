//! docs/events.md «Пределы»: the streams one daemon serves at the same time.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::ApiFixture;
use llm_sessiond_core::HarnessPort;
use llm_sessiond_daemon::STREAM_CLIENTS;
use llm_sessiond_test_support::fake_port;
use serde_json::json;

/// How long a stream may take to end after the daemon shut down.
const CLOSE_DEADLINE: Duration = Duration::from_secs(5);

#[tokio::test(flavor = "current_thread")]
async fn api_stream_limit_refuses_the_stream_after_the_last_one_and_shutdown_ends_them_all() {
    let api = ApiFixture::start(fake_port() as Arc<dyn HarnessPort>).await;
    let mut streams = Vec::new();
    for index in 0..STREAM_CLIENTS {
        let stream = api.client.open_events().await.expect("an event stream");
        assert_eq!(stream.status(), 200, "the stream {index} is open");
        streams.push(stream);
    }
    // The limit is a refusal, not a queue of waiting clients.
    let refused = api
        .client
        .request_status("/events", None, 503)
        .await
        .expect("a refusal");
    assert_eq!(refused, json!({ "error": { "code": "stream-limit" } }));
    // The refused request did not disturb the sessions behind the open streams.
    assert_eq!(
        api.client.request("/sessions", None).await.unwrap(),
        json!([])
    );
    // The shutdown ends every stream it serves; none of them is left open.
    api.client
        .request("/shutdown", Some(&json!({})))
        .await
        .expect("the summary of the shutdown");
    for mut stream in streams {
        tokio::time::timeout(CLOSE_DEADLINE, stream.read_to_end())
            .await
            .expect("the stream ended")
            .expect("the bytes of the stream");
    }
    api.daemon.closed().await;
    api.close().await;
}
