//! Node-only Pi RPC double of test/translator-child.ts: never loads Pi, providers, auth, or saved
//! histories.
//!
//! Fixture flags, passed in the prefix args: `--fixture-readiness-loss` (stdout ends while the
//! child stays alive), `--fixture-readiness-refusal`, `--fixture-readiness-malformed`,
//! `--fixture-readiness-held`, `--fixture-startup-question` (get_state waits for the first
//! `extension_ui_response`), `--fixture-immediate-exit` (the child is gone before any observer
//! subscribed) and `--fixture-ignore-term`. The last one has no TS counterpart: the
//! TS process test used a mock child, here the real fake keeps running through stdin EOF and
//! SIGTERM for two seconds and then exits by itself, so a stop deadline passes without an
//! observed exit and no process is left behind. It announces `{"type":"fixture-term-ignored"}`
//! on stdout once the handler is in place: a SIGTERM that arrives earlier still kills it.
//!
//! `--fixture-deaf-after-ready` has no TS counterpart either: the readiness answer is the last
//! thing read from stdin, so a later write blocks once the pipe is full and the stop signal must
//! not wait for it. The child stays alive until it is signalled.

use std::io::Write;
use std::time::Duration;

use llm_sessiond_test_support::interaction_records::{dialogs, notifications, tools};
use serde_json::{Map, Value, json};

type Record = Map<String, Value>;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(error) = serve().await {
        eprintln!("fake-pi: {error}");
        std::process::exit(1);
    }
}

async fn serve() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().any(|arg| arg == name);
    if flag("--fixture-immediate-exit") {
        // The child is gone before any observer subscribed: the exit must stay observable.
        return Ok(());
    }
    let ignore_term = flag("--fixture-ignore-term");
    #[cfg(unix)]
    let _term = if ignore_term {
        // A registered handler replaces the default action: SIGTERM no longer ends the process.
        let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .map_err(|error| error.to_string())?;
        send(&json!({ "type": "fixture-term-ignored" }));
        Some(term)
    } else {
        None
    };
    let mut state = State {
        startup: None,
        held: Vec::new(),
    };
    if flag("--fixture-deaf-after-ready") {
        return serve_deaf(&args, &mut state).await;
    }
    // The blocking stdin of the TS fake, read on its own thread like any Node stream.
    let (sent, mut lines) = tokio::sync::mpsc::unbounded_channel::<std::io::Result<String>>();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut input = String::new();
        loop {
            input.clear();
            // The fatal TextDecoder of the TS fake: invalid UTF-8 is an error, not a replacement.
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
        // A frame without its newline was cut by EOF (`truncated fake RPC frame`).
        let line = line.map_err(|error| error.to_string())?;
        let Some(line) = line.strip_suffix('\n') else {
            return Err("truncated fake RPC frame".into());
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        state.handle_line(line, &args).await?;
    }
    if ignore_term {
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Ok(())
}

/// `--fixture-deaf-after-ready`: the readiness answer is the last frame read from stdin. The
/// blocking reads stay on this thread, so nothing drains the pipe afterwards and a write blocks
/// once it is full; the child stays alive until it is signalled.
async fn serve_deaf(args: &[String], state: &mut State) -> Result<(), String> {
    let stdin = std::io::stdin();
    let mut input = String::new();
    loop {
        input.clear();
        match stdin.read_line(&mut input) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error) => return Err(error.to_string()),
        }
        // A frame without its newline was cut by EOF (`truncated fake RPC frame`).
        let Some(line) = input.strip_suffix('\n') else {
            return Err("truncated fake RPC frame".into());
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        let command = parse(line)?;
        let readiness = command.get("type").and_then(Value::as_str) == Some("get_state");
        state.handle_command(command, args).await?;
        if readiness {
            // The readiness answer is sent: stdin is never read again.
            std::future::pending::<()>().await;
        }
    }
}

struct State {
    /// The get_state of `--fixture-startup-question`, answered once the UI reply arrived.
    startup: Option<Record>,
    /// Compactions held by `customInstructions: 'hold'`.
    held: Vec<Record>,
}

impl State {
    async fn handle_line(&mut self, line: &str, args: &[String]) -> Result<(), String> {
        self.handle_command(parse(line)?, args).await
    }

    async fn handle_command(&mut self, command: Record, args: &[String]) -> Result<(), String> {
        match command.get("type").and_then(Value::as_str) {
            Some("extension_ui_response") => {
                send(
                    &json!({ "type": "tool_execution_end", "toolCallId": "reply",
                    "toolName": "fixture", "result": command, "isError": false }),
                );
                // Native UI replies have no RPC response.
                if let Some(startup) = self.startup.take() {
                    respond(&startup, json!({}));
                }
            }
            Some("get_state") => self.get_state(&command, args),
            _ => self.dispatch(command).await,
        }
        Ok(())
    }

    fn get_state(&mut self, command: &Record, args: &[String]) {
        let flag = |name: &str| args.iter().any(|arg| arg == name);
        if flag("--fixture-readiness-loss") {
            end_stdout();
            return;
        }
        if flag("--fixture-readiness-refusal") {
            send(
                &json!({ "type": "response", "id": command["id"], "command": "get_state",
                "success": false, "error": "private readiness failure" }),
            );
            return;
        }
        if flag("--fixture-readiness-malformed") {
            respond(command, Value::Null);
            return;
        }
        if flag("--fixture-readiness-held") {
            send(&json!({ "type": "extension_ui_request", "method": "notify",
                "message": "readiness-held" }));
            return;
        }
        if flag("--fixture-startup-question") {
            self.startup = Some(command.clone());
            send(&dialogs()[0]);
            return;
        }
        respond(
            command,
            json!({
                "isStreaming": true,
                "pendingMessageCount": 7,
                "pid": std::process::id(),
                // process.argv.slice(2): everything after the executable.
                "argv": std::env::args().skip(1).collect::<Vec<_>>(),
                "cwd": std::env::current_dir().map(|path| path.display().to_string()).ok(),
                "packageDir": std::env::var("PI_PACKAGE_DIR").map(Value::String).unwrap_or(Value::Null),
            }),
        );
    }

    async fn dispatch(&mut self, command: Record) {
        eprintln!("private fixture diagnostics");
        let kind = command.get("type").and_then(Value::as_str);
        match kind {
            Some("fixture_release_compact") => {
                for held in self.held.drain(..) {
                    respond(&held, json!({}));
                }
                return;
            }
            Some("fixture_loss") => {
                end_stdout();
                return;
            }
            Some("fixture_exit") => std::process::exit(0),
            _ => {}
        }
        if truthy(command.get("observations")) {
            for record in tools().into_iter().chain(dialogs()).chain(notifications()) {
                send(&record);
            }
            send(
                &json!({ "type": "message_update", "assistantMessageEvent": {
                "type": "text_delta", "delta": "🙂 fixture text" } }),
            );
            send(
                &json!({ "type": "message_update", "assistantMessageEvent": {
                "type": "thinking_delta", "delta": "private thinking" } }),
            );
            for kind in ["agent_start", "agent_end", "agent_settled"] {
                send(&json!({ "type": kind }));
            }
        }
        if kind == Some("compact") {
            send(
                &json!({ "type": "tool_execution_start", "toolCallId": "compact-pending",
                "toolName": "fixture", "args": {} }),
            );
        }
        if kind == Some("compact") && command.get("customInstructions") == Some(&json!("hold")) {
            self.held.push(command);
            return;
        }
        // `Number(command.delayMs ?? 0)`: a positive delay answers from a timer, so later lines
        // are served meanwhile, as on the Node event loop.
        let delay = number(command.get("delayMs"));
        if delay.is_finite() && delay > 0.0 {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(delay / 1_000.0)).await;
                finish(&command);
            });
        } else {
            finish(&command);
        }
    }
}

fn finish(command: &Record) {
    if truthy(command.get("refuse")) {
        send(
            &json!({ "type": "response", "id": command["id"], "command": command["type"],
            "success": false, "error": "native refusal", "optionalMetadata": { "busy": true },
            "details": ["whole"] }),
        );
        return;
    }
    let data = if command.get("type").and_then(Value::as_str) == Some("compact") {
        json!({ "summary": "whole summary", "firstKeptEntryId": "abc", "tokensBefore": 150000,
            "estimatedTokensAfter": 123, "usage": { "input": 2 }, "details": { "opaque": [1] },
            "received": command })
    } else {
        json!({ "disposition": command.get("disposition").cloned().unwrap_or(json!("started")),
            "received": command, "pid": std::process::id() })
    };
    respond(command, data);
}

/// The JSON object of one fake RPC frame.
fn parse(line: &str) -> Result<Record, String> {
    serde_json::from_str::<Value>(line)
        .map_err(|error| error.to_string())?
        .as_object()
        .cloned()
        .ok_or_else(|| "fake RPC frame is not an object".to_string())
}

fn respond(command: &Record, data: Value) {
    send(
        &json!({ "type": "response", "id": command["id"], "command": command["type"],
        "success": true, "data": data, "optionalMetadata": { "fixture": true } }),
    );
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

/// JS truthiness of an optional JSON value (`undefined` is falsy).
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

/// `Number(value)` of the JSON values a frame can carry; anything else is NaN.
fn number(value: Option<&Value>) -> f64 {
    match value {
        None | Some(Value::Null) => 0.0,
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) if text.is_empty() => 0.0,
        Some(Value::String(text)) => text.trim().parse().unwrap_or(f64::NAN),
        Some(Value::Bool(value)) => u8::from(*value) as f64,
        Some(_) => f64::NAN,
    }
}
