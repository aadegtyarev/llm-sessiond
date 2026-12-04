//! `test/api-cli.test.ts`: what the client decides before it opens a connection, and the payload
//! it puts on the wire. The process-level cases belong to the binary of Stage 4b.

mod common;

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use serde_json::{Value, json};

use llm_sessiond_client::run;

use common::{Chunks, Stub, TempDir, TextSink};

const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

struct Outcome {
    code: u8,
    stdout: String,
    stderr: String,
}

fn assert_invalid(outcome: &Outcome) {
    assert_eq!(
        (
            outcome.code,
            outcome.stdout.as_str(),
            outcome.stderr.as_str()
        ),
        (2, "", "invalid CLI input\n")
    );
}

async fn cli_owned(args: &[String], input: &[u8]) -> Outcome {
    let mut stdout = TextSink::new();
    let mut stderr = TextSink::new();
    let code = run(
        args.to_vec(),
        Chunks::new(vec![input.to_vec()], Arc::new(AtomicUsize::new(0))),
        &mut stdout,
        &mut stderr,
    )
    .await;
    Outcome {
        code,
        stdout: stdout.text(),
        stderr: stderr.text(),
    }
}

async fn cli(args: &[&str], input: &[u8]) -> Outcome {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    cli_owned(&args, input).await
}

/// One client run against a stub daemon, with its own private config.
struct Fixture {
    stub: Stub,
    config: String,
    _root: TempDir,
}

impl Fixture {
    async fn start() -> Fixture {
        let root = TempDir::new("cli");
        let stub = Stub::ok().await;
        let config = root
            .write(
                "private config.json",
                json!({ "token": TOKEN, "port": stub.port() })
                    .to_string()
                    .as_bytes(),
            )
            .to_str()
            .unwrap()
            .to_owned();
        Fixture {
            stub,
            config,
            _root: root,
        }
    }

    /// `f.run(args, input)`: the config flag of the fixture comes first.
    async fn with_config(&self, args: &[&str], input: &[u8]) -> Outcome {
        let mut all = vec!["--config", self.config.as_str()];
        all.extend_from_slice(args);
        cli(&all, input).await
    }

    fn write_config(&self, bytes: &[u8]) {
        std::fs::write(&self.config, bytes).unwrap();
    }
}

#[tokio::test(flavor = "current_thread")]
async fn grammar_rejects_missing_unknown_duplicate_and_extra_args_before_http() {
    let f = Fixture::start().await;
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
    ];
    for form in &forms {
        assert_invalid(&cli(form, b"").await);
    }
    for value in ["0", "65536", "-1", "1.5", "NaN", "1e3", ""] {
        let outcome = cli(&[prefix[0], prefix[1], "--port", value, "list"], b"").await;
        assert_eq!(outcome.code, 2);
    }
    assert_eq!(f.stub.accepts(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn grammar_prefix_flag_order_and_leading_dash_positional_ids_are_unambiguous() {
    let f = Fixture::start().await;
    let port = format!("0{}", f.stub.port());
    let outcome = cli(
        &[
            "--port",
            &port,
            "--config",
            f.config.as_str(),
            "get",
            "--port",
        ],
        b"",
    )
    .await;
    assert_eq!(outcome.code, 0);
    assert_eq!(outcome.stdout, "{}\n");
    assert_eq!(outcome.stderr, "");
    assert_eq!(f.stub.last().path(), "/sessions/--port");
    assert_eq!(f.stub.accepts(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn config_is_strict_json_utf8_and_limited_before_http() {
    let f = Fixture::start().await;
    let port = f.stub.port();
    let bad: Vec<Vec<u8>> = vec![
        b"{".to_vec(),
        b"null".to_vec(),
        b"[]".to_vec(),
        json!({ "token": "private-short", "port": port })
            .to_string()
            .into_bytes(),
        json!({ "token": TOKEN, "port": -1 })
            .to_string()
            .into_bytes(),
        json!({ "token": TOKEN, "extra": true })
            .to_string()
            .into_bytes(),
        vec![0xff],
        "\u{feff}{}".as_bytes().to_vec(),
        "x".repeat(65_537).into_bytes(),
    ];
    for bytes in &bad {
        f.write_config(bytes);
        assert_invalid(&f.with_config(&["list"], b"").await);
    }
    assert_eq!(f.stub.accepts(), 0);

    // A launch map is validated, never executed; a port of zero needs the actual port.
    f.write_config(
        json!({
            "token": TOKEN,
            "port": 0,
            "launch": {
                "executable": "/private/must-not-execute",
                "prefixArgs": ["--private"],
                "cwd": "/private/missing"
            }
        })
        .to_string()
        .as_bytes(),
    );
    assert_invalid(&f.with_config(&["list"], b"").await);

    let overridden = f
        .with_config(
            &["--port", &port.to_string(), "list"],
            b"stdin is ignored for list",
        )
        .await;
    assert_eq!(overridden.code, 0);
    assert_eq!(overridden.stdout, "{}\n");
    assert_eq!(overridden.stderr, "");
    assert_eq!(f.stub.accepts(), 1);

    let missing = cli(
        &["--config", &format!("{}/not-a-file", f.config), "list"],
        b"",
    )
    .await;
    assert_invalid(&missing);
}

#[tokio::test(flavor = "current_thread")]
async fn stdin_of_command_reply_and_compact_must_be_one_json_object() {
    let f = Fixture::start().await;
    let inputs: Vec<Vec<u8>> = vec![
        b" ".to_vec(),
        b"\n".to_vec(),
        b"{".to_vec(),
        b"[]".to_vec(),
        b"null".to_vec(),
        vec![0xff],
        "\u{feff}{}".as_bytes().to_vec(),
        "x".repeat(65_537).into_bytes(),
    ];
    for operation in ["command", "reply", "compact"] {
        for input in &inputs {
            assert_invalid(&f.with_config(&[operation, "s"], input).await);
        }
    }
    let shapes: Vec<(&str, &str)> = vec![
        ("command", ""),
        ("reply", ""),
        ("command", "{}"),
        ("command", "{\"type\":1}"),
        ("compact", "{\"customInstructions\":null}"),
        ("compact", "{\"customInstructions\":4}"),
        ("compact", "{\"type\":\"compact\"}"),
        ("compact", "{\"customInstructions\":\"x\",\"extra\":true}"),
        (
            "reply",
            "{\"requestId\":\"q\",\"method\":\"confirm\",\"value\":true}",
        ),
    ];
    for (operation, body) in &shapes {
        assert_invalid(&f.with_config(&[operation, "s"], body.as_bytes()).await);
    }
    assert_eq!(f.stub.accepts(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn command_shape_parity_rejects_invalid_input_without_http() {
    let f = Fixture::start().await;
    let invalid = vec![
        json!({}),
        json!({ "type": "" }),
        json!({ "type": null }),
        json!({ "type": 0 }),
        json!({ "type": false }),
        json!({ "type": [] }),
        json!({ "type": {} }),
    ];
    for body in &invalid {
        assert_invalid(
            &f.with_config(&["command", "s"], body.to_string().as_bytes())
                .await,
        );
    }
    assert_eq!(f.stub.accepts(), 0);
    let valid = vec![
        json!({ "type": " \t\n" }),
        json!({ "type": "future_native", "arbitrary": { "nested": [1, null, "🙂"] } }),
        json!({
            "type": "control_response",
            "response": { "request_id": "q", "response": { "behavior": "deny" } },
            "extra": true
        }),
    ];
    for body in &valid {
        let outcome = f
            .with_config(&["command", "s"], body.to_string().as_bytes())
            .await;
        assert_eq!((outcome.code, outcome.stderr.as_str()), (0, ""));
        assert_eq!(
            serde_json::from_str::<Value>(&f.stub.last().text()).unwrap(),
            *body
        );
    }
    assert_eq!(f.stub.accepts(), valid.len());
}

#[tokio::test(flavor = "current_thread")]
async fn compact_shape_parity_rejects_invalid_input_without_http() {
    let f = Fixture::start().await;
    let invalid = vec![
        json!({ "customInstructions": null }),
        json!({ "customInstructions": 0 }),
        json!({ "customInstructions": false }),
        json!({ "customInstructions": [] }),
        json!({ "customInstructions": {} }),
        json!({ "type": "compact" }),
        json!({ "extra": true }),
        json!({ "customInstructions": "", "extra": true }),
    ];
    for body in &invalid {
        assert_invalid(
            &f.with_config(&["compact", "s"], body.to_string().as_bytes())
                .await,
        );
    }
    assert_eq!(f.stub.accepts(), 0);
    let valid = vec![
        json!({}),
        json!({ "customInstructions": "" }),
        json!({ "customInstructions": "preserve 🙂" }),
    ];
    for body in &valid {
        let outcome = f
            .with_config(&["compact", "s"], body.to_string().as_bytes())
            .await;
        assert_eq!((outcome.code, outcome.stderr.as_str()), (0, ""));
        assert_eq!(
            serde_json::from_str::<Value>(&f.stub.last().text()).unwrap(),
            *body
        );
    }
    assert_eq!(f.stub.accepts(), valid.len());
}

#[tokio::test(flavor = "current_thread")]
async fn validated_original_json_is_the_exact_http_payload() {
    let f = Fixture::start().await;
    let pairs: Vec<(&str, String)> = vec![
        (
            "command",
            format!(
                "{{\"type\":\"future_native\",\"values\":[{}]}}",
                vec!["1e20"; 4000].join(",")
            ),
        ),
        (
            "command",
            " {\"type\":\"future_native\",\"values\":[1e20,-0],\"escaped\":\"\\u0061\"}\n"
                .to_owned(),
        ),
        (
            "reply",
            " {\"requestId\":\"q\",\"method\":\"input\",\"value\":\"\\u0061🙂\"}\n".to_owned(),
        ),
        (
            "compact",
            " {\"customInstructions\":\"\\u0061🙂\"}\n".to_owned(),
        ),
        ("compact", String::new()),
    ];
    for (operation, input) in &pairs {
        let outcome = f.with_config(&[operation, "s"], input.as_bytes()).await;
        assert_eq!(outcome.code, 0);
        assert_eq!(outcome.stdout, "{}\n");
        assert_eq!(outcome.stderr, "");
        let body = if input.is_empty() {
            "{}"
        } else {
            input.as_str()
        };
        let request = f.stub.last();
        assert_eq!(request.path(), format!("/sessions/s/{operation}"));
        assert_eq!(request.text(), body);
        assert_eq!(
            request.header("content-length").unwrap(),
            body.len().to_string()
        );
    }
    assert_eq!(f.stub.accepts(), pairs.len());
}

/// The TS client parses `1e400` as a number and forwards the payload; `serde_json` refuses a
/// number out of range, so this input is a local error here. Deviation of the port, see the
/// report of Stage 4a.
#[tokio::test(flavor = "current_thread")]
async fn a_stdin_number_out_of_range_is_rejected_before_http() {
    let f = Fixture::start().await;
    let input = b"{\"type\":\"future_native\",\"values\":[1e20,-0,1e400]}";
    assert_invalid(&f.with_config(&["command", "s"], input).await);
    assert_eq!(f.stub.accepts(), 0);
}

/// `serde_json` refuses JSON nested deeper than its 128-level limit where `JSON.parse` accepts
/// it. Deviation of the port, recorded in the feature contract.
#[tokio::test(flavor = "current_thread")]
async fn a_stdin_json_deeper_than_the_parser_limit_is_rejected_before_http() {
    let f = Fixture::start().await;
    let input = format!(
        "{{\"type\":\"future_native\",\"v\":{}{}}}",
        "[".repeat(200),
        "]".repeat(200)
    );
    assert_invalid(&f.with_config(&["command", "s"], input.as_bytes()).await);
    assert_eq!(f.stub.accepts(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn command_payload_at_the_byte_limit_is_forwarded_and_one_more_byte_is_not() {
    let f = Fixture::start().await;
    let json = " {\"type\":\"future_native\",\"value\":1e20,\"text\":\"🙂\"}\n";
    let input = format!("{json}{}", " ".repeat(65_536 - json.len()));
    assert_eq!(input.len(), 65_536);
    assert!(input.chars().count() < input.len());
    let accepted = f.with_config(&["command", "s"], input.as_bytes()).await;
    assert_eq!(accepted.code, 0);
    assert_eq!(accepted.stderr, "");
    let request = f.stub.last();
    assert_eq!(request.header("content-length"), Some("65536"));
    assert_eq!(request.text(), input);
    let rejected = f
        .with_config(&["command", "s"], format!("{input} ").as_bytes())
        .await;
    assert_invalid(&rejected);
    assert_eq!(f.stub.accepts(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn compact_payload_at_the_byte_limit_is_forwarded_and_one_more_byte_is_not() {
    let f = Fixture::start().await;
    let json = " {\"customInstructions\":\"🙂\"}\n";
    let input = format!("{json}{}", " ".repeat(65_536 - json.len()));
    assert_eq!(input.len(), 65_536);
    assert!(input.chars().count() < input.len());
    let accepted = f.with_config(&["compact", "s"], input.as_bytes()).await;
    assert_eq!(accepted.code, 0);
    assert_eq!(accepted.stderr, "");
    let request = f.stub.last();
    assert_eq!(request.header("content-length"), Some("65536"));
    assert_eq!(request.text(), input);
    let rejected = f
        .with_config(&["compact", "s"], format!("{input} ").as_bytes())
        .await;
    assert_invalid(&rejected);
    assert_eq!(f.stub.accepts(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn harness_rejects_invalid_prefix_forms_and_non_create_usage_before_http() {
    let f = Fixture::start().await;
    let forms: Vec<Vec<&str>> = vec![
        vec!["--harness"],
        vec!["--harness", "", "create", "s"],
        vec!["--harness", "--port", "1", "create", "s"],
        vec!["--harness", "pi", "--harness", "claude-code", "create", "s"],
        vec!["--harness=pi", "create", "s"],
        vec!["create", "s", "--harness", "pi"],
        vec!["create", "--harness", "pi"],
        vec!["--unknown", "pi", "create", "s"],
    ];
    for form in &forms {
        assert_invalid(&f.with_config(form, b"").await);
    }
    for operation in [
        "list", "get", "start", "stop", "shutdown", "command", "compact", "reply", "events",
    ] {
        let mut args = vec!["--harness", "pi", operation];
        if !matches!(operation, "list" | "shutdown" | "events") {
            args.push("s");
        }
        assert_invalid(&f.with_config(&args, b"").await);
    }
    assert_eq!(f.stub.accepts(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn harness_any_prefix_order_and_opaque_selector_preserve_the_create_json() {
    let f = Fixture::start().await;
    // The pure client config accepts future IDs without loading or validating a backend.
    f.write_config(
        json!({
            "token": TOKEN,
            "port": f.stub.port(),
            "harnesses": { "unknown / id": { "executable": "never-execute" } }
        })
        .to_string()
        .as_bytes(),
    );
    let pairs: Vec<[String; 2]> = vec![
        ["--config".to_owned(), f.config.clone()],
        ["--port".to_owned(), f.stub.port().to_string()],
        ["--harness".to_owned(), " opaque / id 🙂 ".to_owned()],
    ];
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let mut args: Vec<String> = Vec::new();
        for index in order {
            args.extend_from_slice(&pairs[index]);
        }
        args.push("create".to_owned());
        args.push("--harness".to_owned());
        let outcome = cli_owned(&args, b"").await;
        assert_eq!(outcome.code, 0);
        assert_eq!(outcome.stderr, "");
        let request = f.stub.last();
        assert_eq!(request.path(), "/sessions");
        assert_eq!(
            serde_json::from_str::<Value>(&request.text()).unwrap(),
            json!({ "sessionId": "--harness", "harness": " opaque / id 🙂 " })
        );
    }
    let legacy = f.with_config(&["create", "legacy"], b"").await;
    assert_eq!(legacy.code, 0);
    let request = f.stub.last();
    assert_eq!(request.path(), "/sessions");
    assert_eq!(
        serde_json::from_str::<Value>(&request.text()).unwrap(),
        json!({ "sessionId": "legacy" })
    );
    assert_eq!(f.stub.accepts(), 7);
}

#[tokio::test(flavor = "current_thread")]
async fn compact_with_zero_stdin_bytes_sends_an_empty_object() {
    let f = Fixture::start().await;
    let outcome = f.with_config(&["compact", "s"], b"").await;
    assert_eq!(outcome.code, 0);
    assert_eq!(outcome.stdout, "{}\n");
    assert_eq!(outcome.stderr, "");
    let request = f.stub.last();
    assert_eq!(request.path(), "/sessions/s/compact");
    assert_eq!(request.text(), "{}");
    assert_eq!(request.header("content-length"), Some("2"));
}

#[tokio::test(flavor = "current_thread")]
async fn command_sends_the_original_stdin_string_unchanged() {
    let f = Fixture::start().await;
    let input = " {\"type\":\"future_native\",\"values\":[1e20,-0],\"escaped\":\"\\u0061\"}\n";
    let outcome = f.with_config(&["command", "s"], input.as_bytes()).await;
    assert_eq!(outcome.code, 0);
    assert_eq!(outcome.stdout, "{}\n");
    assert_eq!(outcome.stderr, "");
    let request = f.stub.last();
    assert_eq!(request.path(), "/sessions/s/command");
    assert_eq!(request.text(), input);
    assert_eq!(
        request.header("content-length").unwrap(),
        input.len().to_string()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn invalid_input_opens_no_connection() {
    let f = Fixture::start().await;
    let forms: Vec<Vec<&str>> = vec![
        vec!["list", "extra"],
        vec!["get", ".."],
        vec!["--harness", "pi", "list"],
        vec!["--port", "0", "list"],
    ];
    for form in &forms {
        assert_invalid(&f.with_config(form, b"").await);
    }
    f.write_config(b"not a config");
    assert_invalid(&f.with_config(&["list"], b"").await);
    assert_invalid(&f.with_config(&["command", "s"], b"not json").await);
    assert_eq!(f.stub.accepts(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn a_refused_connection_is_exit_1_with_a_safe_diagnostic() {
    let root = TempDir::new("refused");
    // A port nothing listens on: no retry, no process, no output.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let config = root.write(
        "config.json",
        json!({ "token": TOKEN, "port": port })
            .to_string()
            .as_bytes(),
    );
    let outcome = cli(&["--config", config.to_str().unwrap(), "list"], b"").await;
    assert_eq!(
        (
            outcome.code,
            outcome.stdout.as_str(),
            outcome.stderr.as_str()
        ),
        (1, "", "API transport failed\n")
    );
}
