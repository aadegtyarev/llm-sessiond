//! `api-cli.ts`: the grammar, the local validation and the exit codes of the client.
//!
//! Every local error — arguments, config, JSON, shape, stdin — is decided before a connection is
//! opened. Nothing but the answer of the API is ever written to stdout, and no diagnostic carries
//! a token, a config or a private reason.

use std::collections::BTreeMap;

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use llm_sessiond_api::{
    BODY_LIMIT, command_body, compact_body, daemon_config, record, reply_body, session_id,
};

use crate::transport::call_api;

const OPERATIONS: [&str; 10] = [
    "create", "list", "get", "start", "stop", "shutdown", "command", "compact", "reply", "events",
];
/// The operations that take the session ID as their one positional argument.
const NEEDS_ID: [&str; 7] = [
    "create", "get", "start", "stop", "command", "compact", "reply",
];
const INVALID_INPUT: &str = "invalid CLI input\n";
const TRANSPORT_FAILED: &str = "API transport failed\n";

/// The local input is invalid; nothing was sent.
struct InvalidInput;

/// One call, as the transport sends it.
struct Target {
    token: String,
    port: u16,
    method: &'static str,
    path: String,
    body: Option<String>,
    events: bool,
}

/// `main`: the exit code of `--config FILE [--port PORT] [--harness ID] OPERATION [SESSION_ID]`.
///
/// 2 is a local error before any HTTP, 1 an API failure with a whole JSON body or a transport,
/// stream or output failure, 0 an HTTP 200 including a native error or a written result.
pub async fn run<R, W, E>(args: Vec<String>, mut stdin: R, mut stdout: W, mut stderr: E) -> u8
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    let target = match target(args, &mut stdin).await {
        Ok(target) => target,
        Err(InvalidInput) => {
            let _ = stderr.write_all(INVALID_INPUT.as_bytes()).await;
            let _ = stderr.flush().await;
            return 2;
        }
    };
    match call_api(
        target.port,
        &target.token,
        target.method,
        &target.path,
        target.body.as_deref(),
        target.events,
        &mut stdout,
    )
    .await
    {
        Ok(code) => code,
        Err(_) => {
            let _ = stderr.write_all(TRANSPORT_FAILED.as_bytes()).await;
            let _ = stderr.flush().await;
            1
        }
    }
}

async fn target<R: AsyncRead + Unpin>(
    args: Vec<String>,
    stdin: &mut R,
) -> Result<Target, InvalidInput> {
    // Prefix flags only; `--harness ID` is specific to create.
    let mut flags: BTreeMap<String, String> = BTreeMap::new();
    let mut index = 0;
    while args.get(index).is_some_and(|arg| arg.starts_with("--")) {
        let name = &args[index];
        if !matches!(name.as_str(), "--config" | "--port" | "--harness") || flags.contains_key(name)
        {
            return Err(InvalidInput);
        }
        let value = args
            .get(index + 1)
            .filter(|value| !value.is_empty() && !value.starts_with("--"))
            .ok_or(InvalidInput)?;
        flags.insert(name.clone(), value.clone());
        index += 2;
    }
    let operation = args.get(index).ok_or(InvalidInput)?.clone();
    index += 1;
    if !flags.contains_key("--config") || !OPERATIONS.contains(&operation.as_str()) {
        return Err(InvalidInput);
    }
    let needs_id = NEEDS_ID.contains(&operation.as_str());
    if args.len() - index != usize::from(needs_id) {
        return Err(InvalidInput);
    }
    if flags.contains_key("--harness") && operation != "create" {
        return Err(InvalidInput);
    }
    let id = if needs_id {
        Some(session_id(&Value::String(args[index].clone())).map_err(|_| InvalidInput)?)
    } else {
        None
    };
    let id = id.as_deref().unwrap_or_default();

    let bytes =
        std::fs::read(flags.get("--config").ok_or(InvalidInput)?).map_err(|_| InvalidInput)?;
    if bytes.len() > BODY_LIMIT {
        return Err(InvalidInput);
    }
    let text = String::from_utf8(bytes).map_err(|_| InvalidInput)?;
    let config = daemon_config(&serde_json::from_str::<Value>(&text).map_err(|_| InvalidInput)?)
        .map_err(|_| InvalidInput)?;

    let mut port = config.port;
    if let Some(value) = flags.get("--port") {
        // ASCII digits only: a sign, a fraction and an exponent are not a port.
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(InvalidInput);
        }
        port = value.parse::<u16>().map_err(|_| InvalidInput)?;
    }
    // A config port of zero needs the actual port of the daemon; there is no discovery.
    if port == 0 {
        return Err(InvalidInput);
    }

    let read = matches!(operation.as_str(), "list" | "get" | "events");
    let mut body = if read { None } else { Some("{}".to_owned()) };
    if operation == "create" {
        body = Some(create_body(id, flags.get("--harness")));
    }
    if matches!(operation.as_str(), "command" | "reply" | "compact") {
        body = Some(input(&operation, stdin).await?);
    }

    let path = match operation.as_str() {
        "shutdown" => "/shutdown".to_owned(),
        "events" => "/events".to_owned(),
        "create" | "list" => "/sessions".to_owned(),
        "get" => format!("/sessions/{id}"),
        other => format!("/sessions/{id}/{other}"),
    };
    Ok(Target {
        token: config.token,
        port,
        method: if read { "GET" } else { "POST" },
        path,
        body,
        events: operation == "events",
    })
}

/// `{sessionId, harness?}` in the order the TS client writes it.
fn create_body(id: &str, harness: Option<&String>) -> String {
    let mut body = format!("{{\"sessionId\":{}", Value::String(id.to_owned()));
    if let Some(harness) = harness {
        body.push_str(&format!(",\"harness\":{}", Value::String(harness.clone())));
    }
    body.push('}');
    body
}

/// The stdin of command, reply and compact: one JSON object, forwarded exactly as it was read.
async fn input<R: AsyncRead + Unpin>(
    operation: &str,
    stdin: &mut R,
) -> Result<String, InvalidInput> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = stdin.read(&mut chunk).await.map_err(|_| InvalidInput)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > BODY_LIMIT {
            return Err(InvalidInput);
        }
    }
    if operation == "compact" && bytes.is_empty() {
        return Ok("{}".to_owned());
    }
    let text = String::from_utf8(bytes).map_err(|_| InvalidInput)?;
    let value: Value = serde_json::from_str(&text).map_err(|_| InvalidInput)?;
    let object = record(&value).map_err(|_| InvalidInput)?;
    match operation {
        "command" => {
            command_body(object).map_err(|_| InvalidInput)?;
        }
        "reply" => {
            reply_body(object).map_err(|_| InvalidInput)?;
        }
        _ => {
            compact_body(object).map_err(|_| InvalidInput)?;
        }
    }
    Ok(text)
}
