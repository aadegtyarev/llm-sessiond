//! `test/api-client.test.ts`: the event stream, the output and the transport of the client.
//!
//! The first group ports the scenarios of the TS file with in-process doubles; the second covers
//! the transport itself over a stub loopback server.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

use llm_sessiond_client::transport::{TransportError, call_api, forward_events, write_output};

use common::{Chunks, FailingSink, Gate, GatedSink, Stub, TextSink, answer, chunked};

const READY: &str = "event: ready\ndata: {}\n\n";
const READY_LINE: &str = "{\"event\":\"ready\",\"data\":{}}\n";
const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn pulls() -> Arc<AtomicUsize> {
    Arc::new(AtomicUsize::new(0))
}

/// `oneChunk(wire)`: the whole wire as one chunk.
fn one_chunk(wire: &str) -> Chunks {
    Chunks::new(vec![wire.as_bytes().to_vec()], pulls())
}

/// The wire of the TS cases that must be refused.
async fn rejects(wire: &str) {
    let mut sink = TextSink::new();
    assert!(forward_events(one_chunk(wire), &mut sink).await.is_err());
}

/// One call against a stub: the exit code or the failure, and everything written to stdout.
async fn call(
    stub: &Stub,
    method: &str,
    path: &str,
    payload: Option<&str>,
    events: bool,
) -> (Result<u8, TransportError>, String) {
    let mut out = TextSink::new();
    let code = call_api(stub.port(), TOKEN, method, path, payload, events, &mut out).await;
    (code, out.text())
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !condition() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the forwarding made progress");
}

#[tokio::test(flavor = "current_thread")]
async fn sse_fragmented_utf8_crlf_and_unicode_separators_become_exact_ndjson() {
    let data = json!({
        "type": "text",
        "sessionId": "s",
        "text": "🙂 Привет\u{2028}\u{2029}\nnext"
    });
    let wire = format!("{READY}event: core\ndata: {data}\n\n").replace('\n', "\r\n");
    let mut sink = TextSink::new();
    forward_events(Chunks::bytewise(wire.as_bytes(), pulls()), &mut sink)
        .await
        .unwrap();
    assert_eq!(
        sink.text(),
        format!("{READY_LINE}{{\"event\":\"core\",\"data\":{data}}}\n")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_an_empty_stream() {
    rejects("").await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_a_frame_before_ready() {
    rejects("event: core\ndata: {}\n\n").await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_a_repeated_ready() {
    rejects(&format!("{READY}{READY}")).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_a_ready_frame_with_data() {
    rejects("event: ready\ndata: {\"extra\":1}\n\n").await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_an_unknown_event() {
    rejects(&format!("{READY}event: other\ndata: {{}}\n\n")).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_null_data() {
    rejects(&format!("{READY}event: core\ndata: null\n\n")).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_array_data() {
    rejects(&format!("{READY}event: core\ndata: []\n\n")).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_malformed_json_data() {
    rejects(&format!("{READY}event: core\ndata: {{\n\n")).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_an_unfinished_frame() {
    rejects(&format!("{READY}event: core\ndata: {{}}\n")).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_a_byte_order_mark() {
    rejects(&format!("\u{feff}{READY}")).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_a_frame_over_the_byte_limit() {
    rejects(&format!("{READY}{}", "x".repeat(1_048_577))).await;
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_invalid_utf8_and_keeps_the_delivered_prefix() {
    let source = Chunks::new(
        vec![READY.as_bytes().to_vec(), vec![0xff]],
        Arc::new(AtomicUsize::new(0)),
    );
    let mut sink = TextSink::new();
    assert!(forward_events(source, &mut sink).await.is_err());
    assert_eq!(sink.text(), READY_LINE);
}

#[tokio::test(flavor = "current_thread")]
async fn sse_rejects_truncated_utf8_and_keeps_the_delivered_prefix() {
    let source = Chunks::new(
        vec![READY.as_bytes().to_vec(), vec![0xe2, 0x82]],
        Arc::new(AtomicUsize::new(0)),
    );
    let mut sink = TextSink::new();
    assert!(forward_events(source, &mut sink).await.is_err());
    assert_eq!(sink.text(), READY_LINE);
}

#[tokio::test(flavor = "current_thread")]
async fn sse_bounded_forward_only_processing_waits_for_the_write_before_pulling_more_input() {
    let pulled = pulls();
    let writes = Arc::new(AtomicUsize::new(0));
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let gate = Gate::new();
    let core = json!({ "type": "text", "text": "future" });
    let mut sink = GatedSink::new(Arc::clone(&gate), Arc::clone(&writes), Arc::clone(&bytes));
    let source = Chunks::new(
        vec![
            READY.as_bytes().to_vec(),
            format!("event: core\ndata: {core}\n\n").into_bytes(),
        ],
        Arc::clone(&pulled),
    );
    let forwarding = tokio::spawn(async move { forward_events(source, &mut sink).await });

    wait_for(|| writes.load(Ordering::SeqCst) == 1).await;
    assert_eq!(pulled.load(Ordering::SeqCst), 1);
    assert_eq!(writes.load(Ordering::SeqCst), 1);

    gate.release();
    wait_for(|| writes.load(Ordering::SeqCst) == 2).await;
    assert_eq!(pulled.load(Ordering::SeqCst), 2);
    assert_eq!(writes.load(Ordering::SeqCst), 2);

    gate.release();
    forwarding.await.unwrap().unwrap();
    // Nothing waits for a drain once the last frame is written.
    assert!(!gate.is_waiting());
    let text =
        String::from_utf8_lossy(&bytes.lock().unwrap_or_else(PoisonError::into_inner)).into_owned();
    assert_eq!(
        text,
        format!("{READY_LINE}{{\"event\":\"core\",\"data\":{core}}}\n")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn output_errors_reject_safely_instead_of_hanging() {
    assert!(write_output(&mut FailingSink, "product\n").await.is_err());
}

/// `api-cli HTTP{status}`: the whole JSON of the answer, the exit code and the request as sent.
async fn status_answer(status: u16, value: Value) {
    let body = value.to_string();
    let stub = Stub::start(move |_| {
        answer(
            status,
            &[("Content-Type", "application/json")],
            body.as_bytes(),
        )
    })
    .await;
    let command = json!({
        "type": "future_native",
        "streamingBehavior": "steer",
        "arbitrary": { "nested": ["text"] }
    });
    let (code, text) = call(
        &stub,
        "POST",
        "/sessions/s/command",
        Some(&command.to_string()),
        false,
    )
    .await;
    assert_eq!(code.ok(), Some(if status == 200 { 0 } else { 1 }));
    assert_eq!(text, format!("{value}\n"));
    let request = stub.last();
    assert_eq!(request.method(), "POST");
    assert_eq!(request.path(), "/sessions/s/command");
    assert_eq!(
        serde_json::from_str::<Value>(&request.text()).unwrap(),
        command
    );
    assert_eq!(
        request.header("authorization").unwrap(),
        format!("Bearer {TOKEN}")
    );
    assert_eq!(stub.accepts(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn http_200_writes_the_whole_json_and_exits_0() {
    status_answer(
        200,
        json!({
            "type": "response",
            "id": "native-r",
            "command": "future_native",
            "success": false,
            "error": "native refusal",
            "data": { "opaque": ["🙂"] },
            "metadata": { "usage": [1] }
        }),
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn http_401_writes_the_whole_error_and_exits_1() {
    status_answer(
        401,
        json!({ "error": { "code": "existing-api-error" }, "optional": [1] }),
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn http_409_writes_the_whole_error_and_exits_1() {
    status_answer(
        409,
        json!({ "error": { "code": "existing-api-error" }, "optional": [1] }),
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn http_500_writes_the_whole_error_and_exits_1() {
    status_answer(
        500,
        json!({ "error": { "code": "existing-api-error" }, "optional": [1] }),
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_post_sends_the_bearer_the_length_and_closes_the_connection() {
    let stub = Stub::ok().await;
    let (code, text) = call(&stub, "POST", "/shutdown", Some("{}"), false).await;
    assert_eq!(code.ok(), Some(0));
    assert_eq!(text, "{}\n");
    let request = stub.last();
    assert_eq!(request.request_line, "POST /shutdown HTTP/1.1");
    assert_eq!(
        request.header("host").unwrap(),
        format!("127.0.0.1:{}", stub.port())
    );
    assert_eq!(request.header("connection"), Some("close"));
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.header("content-length"), Some("2"));
    assert_eq!(
        request.header("authorization").unwrap(),
        format!("Bearer {TOKEN}")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_get_sends_no_body() {
    let stub = Stub::ok().await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert_eq!(code.ok(), Some(0));
    assert_eq!(text, "{}\n");
    let request = stub.last();
    assert_eq!(request.request_line, "GET /sessions HTTP/1.1");
    assert_eq!(request.header("content-length"), None);
    assert_eq!(request.header("content-type"), None);
    assert_eq!(request.text(), "");
}

#[tokio::test(flavor = "current_thread")]
async fn a_chunked_json_body_is_read_whole() {
    let stub = Stub::start(|_| {
        chunked(
            200,
            &[("Content-Type", "application/json")],
            &[b"{\"a\"", b":1}"],
            true,
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert_eq!(code.ok(), Some(0));
    assert_eq!(text, "{\"a\":1}\n");
}

#[tokio::test(flavor = "current_thread")]
async fn a_body_without_framing_is_read_to_the_end_of_the_connection() {
    let raw = b"HTTP/1.1 200 whatever\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"a\":1}"
        .to_vec();
    let stub = Stub::start(move |_| raw.clone()).await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert_eq!(code.ok(), Some(0));
    assert_eq!(text, "{\"a\":1}\n");
}

#[tokio::test(flavor = "current_thread")]
async fn a_redirect_is_refused_without_forwarding_the_bearer() {
    let stub = Stub::start(|_| {
        answer(
            307,
            &[
                ("Content-Type", "application/json"),
                ("Location", "http://example.test/private"),
            ],
            b"{}",
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert!(code.is_err());
    assert_eq!(text, "");
    // One connection only: no redirect is followed and nothing is retried.
    assert_eq!(stub.accepts(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn a_status_without_a_json_content_type_is_a_transport_failure() {
    let stub =
        Stub::start(|_| answer(400, &[("Content-Type", "text/plain")], b"private body")).await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert!(code.is_err());
    assert_eq!(text, "");
}

#[tokio::test(flavor = "current_thread")]
async fn an_empty_json_body_is_a_transport_failure() {
    let stub = Stub::start(|_| answer(200, &[("Content-Type", "application/json")], b"")).await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert!(code.is_err());
    assert_eq!(text, "");
}

#[tokio::test(flavor = "current_thread")]
async fn a_head_over_the_node_header_limit_is_a_transport_failure() {
    let big = "a".repeat(20_000);
    let stub = Stub::start(move |_| {
        answer(
            200,
            &[("Content-Type", "application/json"), ("X-Big", &big)],
            b"{}",
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert!(matches!(code, Err(TransportError::Head)));
    assert_eq!(text, "");
}

#[tokio::test(flavor = "current_thread")]
async fn a_head_under_the_node_header_limit_is_read_whole() {
    let big = "a".repeat(16_000);
    let stub = Stub::start(move |_| {
        answer(
            200,
            &[("Content-Type", "application/json"), ("X-Big", &big)],
            b"{}",
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert_eq!(code.ok(), Some(0));
    assert_eq!(text, "{}\n");
}

/// `JSON.parse` reads `1e400` as `Infinity`; `serde_json` refuses a number out of range, so the
/// answer is a transport failure here. Deviation of the port, recorded in the feature contract.
#[tokio::test(flavor = "current_thread")]
async fn a_response_number_out_of_range_is_a_transport_failure() {
    let stub = Stub::start(|_| {
        answer(
            200,
            &[("Content-Type", "application/json")],
            b"{\"n\":1e400}",
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert!(code.is_err());
    assert_eq!(text, "");
}

/// The same deviation inside an event frame: the stream stops and the delivered prefix stays.
#[tokio::test(flavor = "current_thread")]
async fn an_event_data_number_out_of_range_stops_the_stream_with_the_delivered_prefix() {
    let stub = Stub::start(|_| {
        answer(
            200,
            &[("Content-Type", "text/event-stream")],
            b"event: ready\ndata: {}\n\nevent: core\ndata: {\"n\":1e400}\n\n",
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/events", None, true).await;
    assert!(code.is_err());
    assert_eq!(text, READY_LINE);
}

#[tokio::test(flavor = "current_thread")]
async fn an_invalid_json_body_is_a_transport_failure() {
    let stub =
        Stub::start(|_| answer(200, &[("Content-Type", "application/json")], b"{private")).await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert!(code.is_err());
    assert_eq!(text, "");
}

#[tokio::test(flavor = "current_thread")]
async fn an_invalid_utf8_body_is_a_transport_failure() {
    let stub = Stub::start(|_| answer(200, &[("Content-Type", "application/json")], &[0xff])).await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert!(code.is_err());
    assert_eq!(text, "");
}

#[tokio::test(flavor = "current_thread")]
async fn a_truncated_body_is_a_transport_failure() {
    let raw = b"HTTP/1.1 200 whatever\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\nprivate body"
        .to_vec();
    let stub = Stub::start(move |_| raw.clone()).await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert!(code.is_err());
    assert_eq!(text, "");
}

#[tokio::test(flavor = "current_thread")]
async fn a_wrong_content_type_is_a_transport_failure() {
    let stub =
        Stub::start(|_| answer(200, &[("Content-Type", "text/plain")], b"private body")).await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert!(code.is_err());
    assert_eq!(text, "");
}

#[tokio::test(flavor = "current_thread")]
async fn a_lost_connection_is_a_transport_failure() {
    let stub = Stub::start(|_| Vec::new()).await;
    let (code, text) = call(&stub, "GET", "/sessions", None, false).await;
    assert!(code.is_err());
    assert_eq!(text, "");
    assert_eq!(stub.accepts(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn a_refused_connection_is_a_transport_failure() {
    // A port nothing listens on: no retry, no process, no output.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut out = TextSink::new();
    assert!(
        call_api(port, TOKEN, "GET", "/sessions", None, false, &mut out)
            .await
            .is_err()
    );
    assert_eq!(out.text(), "");
}

#[tokio::test(flavor = "current_thread")]
async fn events_are_forwarded_as_ndjson_until_a_clean_end() {
    let data = json!({ "type": "text", "sessionId": "s", "text": "🙂\nПривет\u{2028}" });
    let frame = format!("event: core\ndata: {data}\n\n");
    let stub = Stub::start(move |_| {
        chunked(
            200,
            &[("Content-Type", "text/event-stream")],
            &[READY.as_bytes(), frame.as_bytes()],
            true,
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/events", None, true).await;
    assert_eq!(code.ok(), Some(0));
    assert_eq!(
        text,
        format!("{READY_LINE}{{\"event\":\"core\",\"data\":{data}}}\n")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn events_stop_with_the_delivered_prefix_when_the_stream_is_lost() {
    let stub = Stub::start(|_| {
        chunked(
            200,
            &[("Content-Type", "text/event-stream")],
            &[READY.as_bytes()],
            false,
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/events", None, true).await;
    assert!(code.is_err());
    assert_eq!(text, READY_LINE);
    assert_eq!(stub.accepts(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn events_stop_with_the_delivered_prefix_on_an_unfinished_frame() {
    let stub = Stub::start(|_| {
        chunked(
            200,
            &[("Content-Type", "text/event-stream")],
            &[READY.as_bytes(), b"event: core\ndata: {}\n"],
            true,
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/events", None, true).await;
    assert!(code.is_err());
    assert_eq!(text, READY_LINE);
}

#[tokio::test(flavor = "current_thread")]
async fn events_stop_with_the_delivered_prefix_on_invalid_utf8() {
    let stub = Stub::start(|_| {
        chunked(
            200,
            &[("Content-Type", "text/event-stream")],
            &[READY.as_bytes(), &[0xe2, 0x82]],
            true,
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/events", None, true).await;
    assert!(code.is_err());
    assert_eq!(text, READY_LINE);
}

#[tokio::test(flavor = "current_thread")]
async fn events_need_the_event_stream_content_type() {
    let stub = Stub::start(|_| answer(200, &[("Content-Type", "application/json")], b"{}")).await;
    let (code, text) = call(&stub, "GET", "/events", None, true).await;
    assert!(code.is_err());
    assert_eq!(text, "");
}

#[tokio::test(flavor = "current_thread")]
async fn events_with_a_json_error_status_are_written_as_json() {
    let stub = Stub::start(|_| {
        answer(
            503,
            &[("Content-Type", "application/json")],
            b"{\"error\":{\"code\":\"stream-limit\"}}",
        )
    })
    .await;
    let (code, text) = call(&stub, "GET", "/events", None, true).await;
    assert_eq!(code.ok(), Some(1));
    assert_eq!(text, "{\"error\":{\"code\":\"stream-limit\"}}\n");
}
