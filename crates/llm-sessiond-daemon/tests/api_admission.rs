//! test/api-admission.test.ts: the token, the transport rules and the body limits.

mod common;

use std::sync::Arc;

use common::{ApiFixture, TOKEN};
use llm_sessiond_api::BODY_LIMIT;
use llm_sessiond_core::HarnessPort;
use llm_sessiond_test_support::{RequestSpec, fake_port};
use serde_json::{Value, json};

/// The answer of a request, read as the JSON it is.
async fn answer(response: llm_sessiond_test_support::HttpResponse) -> Value {
    serde_json::from_slice(&response.body).expect("the answer is JSON")
}

/// `daemon auth required before routing: {path}`.
async fn daemon_auth_required_before_routing(path: &str) {
    let api = ApiFixture::start(fake_port() as Arc<dyn HarnessPort>).await;
    let wrong = [
        "".to_owned(),
        "Bearer short".to_owned(),
        format!("Bearer {}", "x".repeat(43)),
        format!("Basic {TOKEN}"),
        format!("Bearer {TOKEN}, other"),
    ];
    for authorization in wrong {
        let spec = RequestSpec::get(path).with_header("Authorization", &authorization);
        let response = api.client.send(&spec).await.expect("an answer");
        assert_eq!(response.status, 401, "for {authorization:?}");
        assert_eq!(
            answer(response).await,
            json!({ "error": { "code": "auth" } })
        );
    }
    assert_eq!(
        api.client.request("/sessions", None).await.unwrap(),
        json!([])
    );
    api.close().await;
}

/// The generated cases of the TS loop: one test per path.
macro_rules! admission_cases {
    ($($name:ident => $path:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                daemon_auth_required_before_routing($path).await;
            }
        )*
    };
}

admission_cases! {
    api_admission_auth_required_before_routing_sessions => "/sessions",
    api_admission_auth_required_before_routing_events => "/events",
    api_admission_auth_required_before_routing_shutdown => "/shutdown",
    api_admission_auth_required_before_routing_unknown => "/unknown",
}

#[tokio::test(flavor = "current_thread")]
async fn api_admission_rejects_malformed_transport_json_dto_oversize_before_effects() {
    let api = ApiFixture::start(fake_port() as Arc<dyn HarnessPort>).await;
    for (body, code) in [
        ("{", "json"),
        ("null", "schema"),
        ("[]", "schema"),
        (r#"{"sessionId":"a","rawRpc":{}}"#, "schema"),
    ] {
        let spec = api
            .client
            .authorized(RequestSpec::post("/sessions").with_body(body.as_bytes()))
            .with_header("Content-Type", "application/json");
        let response = api.client.send(&spec).await.expect("an answer");
        assert_eq!(response.status, 400, "for {body}");
        assert_eq!(answer(response).await, json!({ "error": { "code": code } }));
    }
    for value in [
        json!(""),
        json!("../x"),
        json!("x/y"),
        json!("x".repeat(129)),
        json!(1),
        json!(null),
    ] {
        let response = api
            .client
            .request_status("/sessions", Some(&json!({ "sessionId": value })), 400)
            .await
            .expect("a refusal");
        assert_eq!(response, json!({ "error": { "code": "schema" } }));
    }
    // A body without the content type of the API is refused before it is read.
    let spec = api.client.authorized(RequestSpec::post("/sessions"));
    let response = api.client.send(&spec).await.expect("an answer");
    assert_eq!(response.status, 415);
    assert_eq!(
        answer(response).await,
        json!({ "error": { "code": "content-type" } })
    );
    // A body over the limit is refused before the Core sees it.
    let response = api
        .client
        .request_status(
            "/sessions",
            Some(&json!({ "sessionId": "oversize", "text": "x".repeat(BODY_LIMIT) })),
            413,
        )
        .await
        .expect("a refusal");
    assert_eq!(response, json!({ "error": { "code": "body-too-large" } }));
    // A query, an origin, an encoded path and an unknown method are transport refusals.
    let response = api
        .client
        .request_status("/sessions?token=not-a-credential", None, 400)
        .await
        .expect("a refusal");
    assert_eq!(response, json!({ "error": { "code": "transport" } }));
    let spec = api
        .client
        .authorized(RequestSpec::get("/sessions"))
        .with_header("Origin", "http://example.test");
    let response = api.client.send(&spec).await.expect("an answer");
    assert_eq!(response.status, 400);
    assert_eq!(
        answer(response).await,
        json!({ "error": { "code": "transport" } })
    );
    let response = api
        .client
        .request_status("/sessions/%73", None, 400)
        .await
        .expect("a refusal");
    assert_eq!(response, json!({ "error": { "code": "transport" } }));
    let spec = api
        .client
        .authorized(RequestSpec::new("DELETE", "/sessions"));
    let response = api.client.send(&spec).await.expect("an answer");
    assert_eq!(response.status, 405);
    assert_eq!(
        answer(response).await,
        json!({ "error": { "code": "method" } })
    );
    assert_eq!(
        api.client.request("/sessions", None).await.unwrap(),
        json!([])
    );
    api.close().await;
}

/// `daemon raw admission: {scenario}`.
async fn daemon_raw_admission(scenario: &str) {
    let api = ApiFixture::start(fake_port() as Arc<dyn HarnessPort>).await;
    let mut spec = api.client.authorized(RequestSpec::post("/sessions"));
    match scenario {
        // A repeated token header is a refusal, not a choice of one of them.
        "duplicate-auth" => {
            spec = spec.with_header("Authorization", &format!("Bearer {TOKEN}"));
        }
        "chunked-oversize" => {
            spec = spec
                .with_header("Content-Type", "application/json")
                .with_body("x".repeat(BODY_LIMIT + 1))
                .chunked();
        }
        "invalid-utf8" => {
            spec = spec
                .with_header("Content-Type", "application/json")
                .with_body(vec![0xffu8]);
        }
        other => panic!("unknown scenario {other}"),
    }
    let response = api.client.send(&spec).await.expect("an answer");
    let expected = match scenario {
        "duplicate-auth" => 401,
        "invalid-utf8" => 400,
        _ => 413,
    };
    assert_eq!(response.status, expected);
    let body = String::from_utf8_lossy(&response.body).into_owned();
    assert!(!body.contains(TOKEN), "the token is not in the answer");
    assert_eq!(
        api.client.request("/sessions", None).await.unwrap(),
        json!([])
    );
    api.close().await;
}

/// The generated cases of the TS loop: one test per scenario.
macro_rules! raw_cases {
    ($($name:ident => $scenario:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                daemon_raw_admission($scenario).await;
            }
        )*
    };
}

raw_cases! {
    api_admission_raw_duplicate_auth => "duplicate-auth",
    api_admission_raw_chunked_oversize => "chunked-oversize",
    api_admission_raw_invalid_utf8 => "invalid-utf8",
}

/// An absolute-form target names its own scheme and authority: it is not the transport of the
/// local API, and the fragment is gone from `http::Uri` before the daemon sees the target.
#[tokio::test(flavor = "current_thread")]
async fn api_admission_refuses_an_absolute_form_target() {
    let api = ApiFixture::start(fake_port() as Arc<dyn HarnessPort>).await;
    for target in [
        format!("http://127.0.0.1:{}/sessions", api.client.port()),
        "http://example.test/sessions".to_owned(),
    ] {
        let spec = api.client.authorized(RequestSpec::get(&target));
        let response = api.client.send(&spec).await.expect("an answer");
        assert_eq!(response.status, 400, "for {target}");
        assert_eq!(
            answer(response).await,
            json!({ "error": { "code": "transport" } })
        );
    }
    assert_eq!(
        api.client.request("/sessions", None).await.unwrap(),
        json!([])
    );
    api.close().await;
}

/// `request.headers.origin` is falsy when the header is empty, so only a non-empty origin is a
/// refusal.
#[tokio::test(flavor = "current_thread")]
async fn api_admission_treats_an_empty_origin_as_absent() {
    let api = ApiFixture::start(fake_port() as Arc<dyn HarnessPort>).await;
    let spec = api
        .client
        .authorized(RequestSpec::get("/sessions"))
        .with_header("Origin", "");
    let response = api.client.send(&spec).await.expect("an answer");
    assert_eq!(response.status, 200);
    assert_eq!(answer(response).await, json!([]));
    let spec = api
        .client
        .authorized(RequestSpec::get("/sessions"))
        .with_header("Origin", "http://example.test");
    let response = api.client.send(&spec).await.expect("an answer");
    assert_eq!(response.status, 400);
    assert_eq!(
        answer(response).await,
        json!({ "error": { "code": "transport" } })
    );
    // Node joins repeated headers into `", "`, which is truthy: two empty values are a refusal.
    let spec = api
        .client
        .authorized(RequestSpec::get("/sessions"))
        .with_header("Origin", "")
        .with_header("Origin", "");
    let response = api.client.send(&spec).await.expect("an answer");
    assert_eq!(response.status, 400);
    assert_eq!(
        answer(response).await,
        json!({ "error": { "code": "transport" } })
    );
    api.close().await;
}

/// Keep-alive is off and hyper does not write the header itself: every answer, a successful one
/// included, closes its connection.
#[tokio::test(flavor = "current_thread")]
async fn api_admission_closes_the_connection_of_a_successful_answer() {
    let api = ApiFixture::start(fake_port() as Arc<dyn HarnessPort>).await;
    let spec = api.client.authorized(RequestSpec::get("/sessions"));
    let response = api.client.send(&spec).await.expect("an answer");
    assert_eq!(response.status, 200);
    assert_eq!(response.header("connection"), Some("close"));
    let spec = api
        .client
        .authorized(RequestSpec::post("/sessions"))
        .with_json(&json!({ "sessionId": "s" }));
    let response = api.client.send(&spec).await.expect("an answer");
    assert_eq!(response.status, 200);
    assert_eq!(response.header("connection"), Some("close"));
    api.close().await;
}
