//! `test/api-cli.test.ts` at process level: the real binary, its stdout, its stderr and its exit
//! code. The cases the client crate already covers in-process are not repeated here; what this
//! file adds is the whole `llm-sessiond client` process around them.

mod common;

use std::future::Future;
use std::pin::Pin;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use llm_sessiond_test_support::{Deferred, deferred};

use common::{
    CHUNK_END, CliProcess, Outcome, Recorded, Stub, TOKEN, TempDir, answer, chunk, chunked_head,
    cli_process,
};

type Answer = Pin<Box<dyn Future<Output = ()> + Send>>;

/// `fixture(t, handler)`: a raw loopback stub and the private config that points at it.
struct Fixture {
    stub: Stub,
    config: String,
    _root: TempDir,
}

impl Fixture {
    async fn start(
        handler: impl Fn(Recorded, TcpStream) -> Answer + Send + Sync + 'static,
    ) -> Fixture {
        let stub = Stub::start(handler).await;
        let root = TempDir::new("cli");
        let config = root
            .write(
                "private config.json",
                json!({ "token": TOKEN, "port": stub.port() })
                    .to_string()
                    .as_bytes(),
            )
            .to_str()
            .expect("a UTF-8 path")
            .to_owned();
        Fixture {
            stub,
            config,
            _root: root,
        }
    }

    /// `f.launch(args, input)`: the whole argv of the client.
    fn launch(&self, args: &[&str], input: &[u8]) -> CliProcess {
        cli_process(args, input)
    }

    /// `f.run(args, input)`: the config flag of the fixture comes first.
    async fn run(&self, args: &[&str], input: &[u8]) -> Outcome {
        let mut all = vec!["--config", self.config.as_str()];
        all.extend_from_slice(args);
        cli_process(&all, input).done().await
    }
}

fn assert_invalid(outcome: &Outcome) {
    assert_eq!(
        (
            outcome.code,
            outcome.stdout.as_str(),
            outcome.stderr.as_str()
        ),
        (Some(2), "", "invalid CLI input\n")
    );
}

/// `api-cli HTTP{status}`: the whole JSON of the answer, the exit code and the request as sent.
async fn status_case(status: u16, value: Value) {
    let received: Deferred<(String, String, Value, Option<String>)> = deferred();
    let body = value.to_string();
    let (handler_received, handler_body) = (received.clone(), body.clone());
    let f = Fixture::start(move |recorded, mut stream| {
        let received = handler_received.clone();
        let body = handler_body.clone();
        Box::pin(async move {
            received.resolve((
                recorded.path().to_owned(),
                recorded.method().to_owned(),
                recorded.json(),
                recorded.header("authorization").map(str::to_owned),
            ));
            let _ = stream
                .write_all(&chunked_head(
                    status,
                    &[("Content-Type", "application/json")],
                ))
                .await;
            // The TS case writes the body one byte at a time.
            for byte in body.as_bytes() {
                let _ = stream.write_all(&chunk(&[*byte])).await;
            }
            let _ = stream.write_all(CHUNK_END).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        })
    })
    .await;
    let command = json!({
        "type": "future_native",
        "streamingBehavior": "steer",
        "arbitrary": { "nested": ["text"] }
    });
    let outcome = f
        .run(&["command", "s"], command.to_string().as_bytes())
        .await;
    assert_eq!(outcome.code, Some(if status == 200 { 0 } else { 1 }));
    assert_eq!(outcome.stdout, format!("{value}\n"));
    assert_eq!(outcome.stderr, "");
    let (path, method, sent, auth) = received.wait().await;
    assert_eq!(path, "/sessions/s/command");
    assert_eq!(method, "POST");
    assert_eq!(sent, command);
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(auth.as_deref(), Some(bearer.as_str()));
    assert_eq!(f.stub.accepts(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_http_200_whole_json_and_exit_0() {
    status_case(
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
async fn api_cli_http_401_whole_error_and_exit_1() {
    status_case(
        401,
        json!({ "error": { "code": "existing-api-error" }, "optional": [1] }),
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_http_409_whole_error_and_exit_1() {
    status_case(
        409,
        json!({ "error": { "code": "existing-api-error" }, "optional": [1] }),
    )
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_http_500_whole_error_and_exit_1() {
    status_case(
        500,
        json!({ "error": { "code": "existing-api-error" }, "optional": [1] }),
    )
    .await;
}

/// `api-cli transport {failure}`: exit 1, the safe diagnostic, no invented JSON, no redirect and
/// no retry.
async fn transport_case(failure: &'static str) {
    let f = Fixture::start(move |_recorded, mut stream| {
        Box::pin(async move {
            if failure == "loss" {
                // The answer is destroyed before anything is written.
                drop(stream);
                return;
            }
            let json = failure != "bare" && failure != "content-type";
            let mut headers: Vec<(&str, &str)> = vec![(
                "Content-Type",
                if json {
                    "application/json"
                } else {
                    "text/plain"
                },
            )];
            if failure == "redirect" {
                headers.push(("Location", "http://example.test/private"));
            }
            if failure == "truncated" {
                // The declared length is never delivered: the body ends inside its framing.
                let raw = answer(200, &headers, b"private body", 100);
                let _ = stream.write_all(&raw).await;
                let _ = stream.shutdown().await;
                return;
            }
            let status = match failure {
                "redirect" => 307,
                "bare" => 400,
                _ => 200,
            };
            let body: Vec<u8> = match failure {
                "utf8" => vec![0xff],
                "json" => b"{private".to_vec(),
                _ => b"private body".to_vec(),
            };
            let _ = stream.write_all(&chunked_head(status, &headers)).await;
            let _ = stream.write_all(&chunk(&body)).await;
            let _ = stream.write_all(CHUNK_END).await;
            let _ = stream.flush().await;
            let _ = stream.shutdown().await;
        })
    })
    .await;
    let outcome = f.run(&["list"], b"").await;
    assert_eq!(outcome.code, Some(1), "{failure}");
    assert_eq!(outcome.stdout, "", "{failure}");
    assert_eq!(outcome.stderr, "API transport failed\n", "{failure}");
    assert_eq!(f.stub.accepts(), 1, "{failure}");
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_transport_redirect_exits_1_without_forwarding_the_bearer() {
    transport_case("redirect").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_transport_bare_status_exits_1() {
    transport_case("bare").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_transport_invalid_json_exits_1() {
    transport_case("json").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_transport_invalid_utf8_exits_1() {
    transport_case("utf8").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_transport_truncated_body_exits_1() {
    transport_case("truncated").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_transport_wrong_content_type_exits_1() {
    transport_case("content-type").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_transport_lost_connection_exits_1() {
    transport_case("loss").await;
}

/// `api-cli events {ending}`: the delivered NDJSON prefix is kept, nothing is reconnected and no
/// JSON is invented.
async fn events_case(ending: &'static str) {
    let entered: Deferred<()> = deferred();
    let tail: Deferred<(Vec<u8>, bool)> = deferred();
    let (handler_entered, handler_tail) = (entered.clone(), tail.clone());
    let f = Fixture::start(move |_recorded, mut stream| {
        let entered = handler_entered.clone();
        let tail = handler_tail.clone();
        Box::pin(async move {
            let _ = stream
                .write_all(&chunked_head(200, &[("Content-Type", "text/event-stream")]))
                .await;
            let _ = stream
                .write_all(&chunk(b"event: ready\ndata: {}\n\n"))
                .await;
            let _ = stream.flush().await;
            entered.resolve(());
            let (bytes, terminated) = tail.wait().await;
            for byte in &bytes {
                let _ = stream.write_all(&chunk(&[*byte])).await;
            }
            if terminated {
                let _ = stream.write_all(CHUNK_END).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            }
            // An unterminated body is a lost connection.
        })
    })
    .await;
    let actor = f.launch(&["--config", f.config.as_str(), "events"], b"");
    entered.wait().await;
    actor.next(|value| value["event"] == json!("ready")).await;
    let data = json!({ "type": "text", "sessionId": "s", "text": "🙂\nПривет\u{2028}" });
    let frame = format!("event: core\ndata: {data}\n\n");
    match ending {
        "clean" => tail.resolve((frame.into_bytes(), true)),
        "loss" => tail.resolve((Vec::new(), false)),
        "incomplete" => tail.resolve((b"event: core\ndata: {}\n".to_vec(), true)),
        _ => tail.resolve((vec![0xe2, 0x82], true)),
    }
    let outcome = actor.done().await;
    let clean = ending == "clean";
    assert_eq!(outcome.code, Some(if clean { 0 } else { 1 }), "{ending}");
    let core = if clean {
        format!("{{\"event\":\"core\",\"data\":{data}}}\n")
    } else {
        String::new()
    };
    assert_eq!(
        outcome.stdout,
        format!("{{\"event\":\"ready\",\"data\":{{}}}}\n{core}"),
        "{ending}"
    );
    assert_eq!(
        outcome.stderr,
        if clean { "" } else { "API transport failed\n" },
        "{ending}"
    );
    assert_eq!(f.stub.accepts(), 1, "{ending}");
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_events_clean_eof_preserves_every_delivered_frame() {
    events_case("clean").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_events_lost_stream_keeps_the_delivered_prefix() {
    events_case("loss").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_events_unfinished_frame_keeps_the_delivered_prefix() {
    events_case("incomplete").await;
}

#[tokio::test(flavor = "current_thread")]
async fn api_cli_events_invalid_utf8_keeps_the_delivered_prefix() {
    events_case("utf8").await;
}

/// The grammar cases of the TS file at process level: exit 2 before any connection.
#[tokio::test(flavor = "current_thread")]
async fn api_cli_grammar_rejects_before_http_without_private_diagnostics() {
    let f = Fixture::start(|_recorded, mut stream| {
        Box::pin(async move {
            let raw = answer(200, &[("Content-Type", "application/json")], b"{}", 2);
            let _ = stream.write_all(&raw).await;
            let _ = stream.shutdown().await;
        })
    })
    .await;
    let config = f.config.as_str();
    let prefix: [&str; 2] = ["--config", config];
    let forms: Vec<Vec<&str>> = vec![
        vec![],
        vec!["list"],
        vec![prefix[0], prefix[1]],
        vec![prefix[0], prefix[1], "help"],
        vec![prefix[0], prefix[1], "--help"],
        vec![prefix[0], prefix[1], "list", "extra"],
        vec![prefix[0], prefix[1], "get"],
        vec![prefix[0], prefix[1], "get", ".."],
        vec![prefix[0], prefix[1], "get", "a/b"],
        vec![prefix[0], prefix[1], "get", "a?token=x"],
        vec![prefix[0], prefix[1], "--config", config, "list"],
        vec![prefix[0], prefix[1], "--port", "1", "--port", "2", "list"],
        vec![prefix[0], prefix[1], "list", "--port", "3000"],
        vec![prefix[0], prefix[1], "--token", TOKEN, "list"],
        vec![prefix[0], prefix[1], "--host", "example.test", "list"],
        vec![prefix[0], prefix[1], "--harness"],
        vec![prefix[0], prefix[1], "--harness=pi", "create", "s"],
        vec![prefix[0], prefix[1], "create", "s", "--harness", "pi"],
        vec![prefix[0], prefix[1], "--harness", "pi", "list"],
    ];
    for form in &forms {
        assert_invalid(&f.launch(form, b"").done().await);
    }
    for value in ["0", "65536", "-1", "1.5", "NaN", "1e3", ""] {
        let outcome = f.run(&["--port", value, "list"], b"").await;
        assert_eq!(outcome.code, Some(2), "{value}");
    }
    assert_eq!(f.stub.accepts(), 0);
}
