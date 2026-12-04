//! test/api-session-id.test.ts: the ids a URL would normalize away, and the ones it would not.

mod common;

use std::sync::Arc;

use common::ApiFixture;
use llm_sessiond_core::HarnessPort;
use llm_sessiond_test_support::fake_port;
use serde_json::{Value, json};

/// `daemon rejects URL-normalized session ID {id} before state/events/Port effects`.
async fn api_session_id_rejects_url_normalized_id_before_effects(id: &str) {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    let mut stream = api.client.stream().await.expect("an event stream");
    assert_eq!(
        api.client
            .request_status("/sessions", Some(&json!({ "sessionId": id })), 400)
            .await
            .expect("a refusal"),
        json!({ "error": { "code": "schema" } })
    );
    assert_eq!(
        api.client.request("/sessions", None).await.unwrap(),
        json!([])
    );
    // Observing this later session event is a causal delivery barrier, not a sleep.
    let sentinel = api
        .client
        .request("/sessions", Some(&json!({ "sessionId": "fence.session" })))
        .await
        .unwrap();
    stream
        .next(|frame| {
            frame.event == "core"
                && frame.data["type"] == json!("session")
                && frame.data["session"]["sessionId"] == json!("fence.session")
        })
        .await
        .expect("the frame of the fence session");
    let frames: Vec<Value> = stream
        .events()
        .iter()
        .map(|frame| json!({ "event": frame.event, "data": frame.data }))
        .collect();
    assert_eq!(
        frames,
        vec![
            json!({ "event": "ready", "data": {} }),
            json!({ "event": "core", "data": { "type": "session", "session": sentinel } }),
        ]
    );
    assert_eq!(
        api.client.request("/sessions", None).await.unwrap(),
        json!([sentinel])
    );
    // No emitter of the fake port ever existed: nothing reached a harness.
    assert!(port.starts().is_empty());
    assert!(port.commands().is_empty());
    assert!(port.stops().is_empty());
    stream.close();
    api.close().await;
}

/// The generated cases of the TS loop: one test per id.
macro_rules! normalized_cases {
    ($($name:ident => $id:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                api_session_id_rejects_url_normalized_id_before_effects($id).await;
            }
        )*
    };
}

normalized_cases! {
    api_session_id_rejects_url_normalized_dot => ".",
    api_session_id_rejects_url_normalized_dot_dot => "..",
}

/// `daemon dot-containing session ID {id} stays addressable for Native commands`.
async fn api_session_id_dot_containing_id_stays_addressable(id: &str) {
    let port = fake_port();
    let api = ApiFixture::start(port.clone() as Arc<dyn HarnessPort>).await;
    let stream = api.client.stream().await.expect("an event stream");
    assert_eq!(api.running(id).await.unwrap()["sessionId"], json!(id));
    assert_eq!(
        api.client
            .request(&format!("/sessions/{id}"), None)
            .await
            .unwrap()["status"],
        json!("running")
    );
    for message in [".", ".."] {
        let answer = api
            .client
            .request(
                &format!("/sessions/{id}/command"),
                Some(&json!({ "type": "prompt", "message": message })),
            )
            .await
            .unwrap();
        assert_eq!(answer["success"], json!(true));
    }
    let messages: Vec<Value> = port
        .commands()
        .iter()
        .map(|(_, command)| command.0["message"].clone())
        .collect();
    assert_eq!(messages, vec![json!("."), json!("..")]);
    assert_eq!(
        api.client
            .request(&format!("/sessions/{id}/stop"), Some(&json!({})))
            .await
            .unwrap()["status"],
        json!("stopped")
    );
    stream.close();
    api.close().await;
}

/// The generated cases of the TS loop: one test per id.
macro_rules! dot_cases {
    ($($name:ident => $id:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                api_session_id_dot_containing_id_stays_addressable($id).await;
            }
        )*
    };
}

dot_cases! {
    api_session_id_dot_prefix_stays_addressable => ".prefix",
    api_session_id_dot_suffix_stays_addressable => "suffix.",
    api_session_id_dot_inside_stays_addressable => "a..b",
    api_session_id_dot_only_three_stays_addressable => "...",
    api_session_id_dot_underscore_dash_stays_addressable => "._-",
}
