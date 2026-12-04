//! Node-only stream-json double of test/claude-fixture.mjs: never imports or launches a native
//! harness.
//!
//! The mode is the first prefix argument: `marker` (write the marker file of the second
//! argument), `ignore-term` (keep running through stdin EOF and SIGTERM), `ready-loss` (stdout
//! ends before the initialize answer), `ready-pending` (no initialize answer at all),
//! `ready-error` (a native initialize error), `hold`/`release` of control requests, `inspect`,
//! `fixture_emit`, `fixture_exit`, `fixture_malformed` and `fixture_eof`. Every other control
//! request is answered with its own record.
//!
//! `--fixture-deaf-after-ready` has no TS counterpart: the initialize answer is the last frame
//! read from stdin, so a later write blocks once the pipe is full and the stop signal must not
//! wait for it. The child stays alive until it is signalled.

use std::io::Write;
use std::time::Duration;

use serde_json::{Map, Value, json};

type Record = Map<String, Value>;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().cloned().unwrap_or_default();
    if mode == "marker"
        && let Some(marker) = args.get(1)
    {
        let _ = std::fs::write(marker, "spawned");
    }
    // A registered handler replaces the default action: SIGTERM no longer ends the process.
    #[cfg(unix)]
    let _term = if mode == "ignore-term" {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(term) => Some(term),
            Err(error) => {
                eprintln!("fake-claude-code: {error}");
                std::process::exit(1);
            }
        }
    } else {
        None
    };
    let mut state = State {
        held: Vec::new(),
        initialized: None,
    };
    if args.iter().any(|arg| arg == "--fixture-deaf-after-ready") {
        return serve_deaf(&mode, &mut state).await;
    }
    // The blocking stdin of the TS fake, read on its own thread like any Node stream.
    let (sent, mut lines) = tokio::sync::mpsc::unbounded_channel::<std::io::Result<String>>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut input = String::new();
        loop {
            input.clear();
            match stdin.read_line(&mut input) {
                Ok(0) => break,
                Ok(_) => {
                    if sent.send(Ok(input.clone())).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = sent.send(Err(error));
                    break;
                }
            }
        }
    });
    while let Some(line) = lines.recv().await {
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                eprintln!("fake-claude-code: {error}");
                break;
            }
        };
        let Some(line) = line.strip_suffix('\n') else {
            eprintln!("fake-claude-code: truncated fake stream-json frame");
            break;
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            eprintln!("fake-claude-code: fake stream-json frame is not JSON");
            break;
        };
        let Some(record) = record.as_object().cloned() else {
            eprintln!("fake-claude-code: fake stream-json frame is not an object");
            break;
        };
        state.handle(&mode, record);
    }
    // The TS fixture keeps the event loop alive for the modes that must outlive stdin EOF.
    match mode.as_str() {
        // The fake keeps running through stdin EOF and SIGTERM, then exits by itself: a stop
        // deadline passes without an observed exit and no process is left behind.
        "ignore-term" => tokio::time::sleep(Duration::from_secs(2)).await,
        "ready-loss" | "ready-pending" | "ready-error" => std::future::pending::<()>().await,
        _ => {}
    }
}

/// `--fixture-deaf-after-ready`: the initialize answer is the last frame read from stdin. The
/// blocking reads stay on this thread, so nothing drains the pipe afterwards and a write blocks
/// once it is full; the child stays alive until it is signalled.
async fn serve_deaf(mode: &str, state: &mut State) {
    let stdin = std::io::stdin();
    let mut input = String::new();
    loop {
        input.clear();
        match stdin.read_line(&mut input) {
            Ok(0) => return,
            Ok(_) => {}
            Err(error) => {
                eprintln!("fake-claude-code: {error}");
                return;
            }
        }
        let Some(line) = input.strip_suffix('\n') else {
            eprintln!("fake-claude-code: truncated fake stream-json frame");
            return;
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            eprintln!("fake-claude-code: fake stream-json frame is not JSON");
            return;
        };
        let Some(record) = record.as_object().cloned() else {
            eprintln!("fake-claude-code: fake stream-json frame is not an object");
            return;
        };
        let readiness = record.get("type").and_then(Value::as_str) == Some("control_request")
            && record
                .get("request")
                .and_then(Value::as_object)
                .and_then(|request| request.get("subtype"))
                .and_then(Value::as_str)
                == Some("initialize");
        state.handle(mode, record);
        if readiness {
            // The initialize answer is sent: stdin is never read again.
            std::future::pending::<()>().await;
        }
    }
}

struct State {
    /// The control requests held by the `hold` subtype.
    held: Vec<Record>,
    /// The initialize request of this child, as it was received.
    initialized: Option<Record>,
}

impl State {
    fn handle(&mut self, mode: &str, record: Record) {
        match record.get("type").and_then(Value::as_str) {
            Some("control_request") => self.control_request(mode, &record),
            Some("fixture_emit") => {
                if let Some(records) = record.get("records").and_then(Value::as_array) {
                    for value in records {
                        send(value);
                    }
                }
            }
            Some("control_response") => send(&json!({
                "type": "result", "subtype": "success", "is_error": false,
                "result": "explicit permission received", "echoedAnswer": record,
                "session_id": "native-history",
            })),
            Some("fixture_exit") => std::process::exit(0),
            Some("fixture_malformed") => {
                let _ = writeln!(std::io::stdout(), "malformed");
            }
            Some("fixture_eof") => end_stdout(),
            _ => {}
        }
    }

    fn control_request(&mut self, mode: &str, record: &Record) {
        let subtype = record
            .get("request")
            .and_then(Value::as_object)
            .and_then(|request| request.get("subtype"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        match subtype {
            "initialize" => {
                self.initialized = Some(record.clone());
                if mode == "ready-loss" {
                    end_stdout();
                    return;
                }
                if mode == "ready-pending" {
                    return;
                }
                send(
                    &json!({ "type": "system", "subtype": "init", "private": "must-not-display" }),
                );
                eprintln!("private stderr must-not-display");
                answer(
                    record,
                    json!({ "observedInitialize": record }),
                    if mode == "ready-error" {
                        "error"
                    } else {
                        "success"
                    },
                );
            }
            "hold" => self.held.push(record.clone()),
            "release" => {
                for held in self.held.drain(..).rev() {
                    answer(&held, json!({ "original": held }), "success");
                }
                answer(record, json!({ "original": record }), "success");
            }
            "inspect" => answer(
                record,
                json!({
                    "pid": std::process::id(),
                    // process.argv.slice(2): everything after the executable.
                    "argv": std::env::args().skip(1).collect::<Vec<_>>(),
                    "cwd": std::env::current_dir().map(|path| path.display().to_string()).ok(),
                    "original": record,
                    "initialized": self.initialized.clone(),
                }),
                "success",
            ),
            "native_error" => answer(record, json!({}), "error"),
            _ => answer(record, json!({ "original": record }), "success"),
        }
    }
}

/// The `answer(record, response, subtype)` of the TS fixture.
fn answer(record: &Record, response: Value, subtype: &str) {
    let mut inner = Map::new();
    inner.insert("subtype".into(), Value::String(subtype.to_owned()));
    inner.insert("request_id".into(), record["request_id"].clone());
    if subtype == "error" {
        inner.insert(
            "error".into(),
            Value::String("native initialization refused".into()),
        );
    } else {
        inner.insert("response".into(), response);
    }
    inner.insert("future".into(), json!({ "untouched": [1, false] }));
    send(&json!({
        "type": "control_response",
        "response": Value::Object(inner),
        "metadata": { "native": true },
    }));
}

/// `process.stdout.write(JSON.stringify(record) + '\n')`: a write to a closed stdout is dropped.
fn send(record: &Value) {
    let _ = writeln!(std::io::stdout(), "{record}");
}

/// `process.stdout.end()`: EOF for the daemon while this fake stays alive and keeps reading stdin.
#[cfg(unix)]
fn end_stdout() {
    let _ = std::io::stdout().flush();
    // SAFETY: closes descriptor 1, the stdout of this very process. The fake opens no file
    // afterwards, so no other handle comes to own that number; later writes go through
    // `writeln!`, which drops the EBADF result.
    unsafe {
        libc::close(libc::STDOUT_FILENO);
    }
}

#[cfg(not(unix))]
fn end_stdout() {
    // Closing a descriptor needs the libc call above; Windows runs no tests, so the fake exits.
    std::process::exit(0);
}
