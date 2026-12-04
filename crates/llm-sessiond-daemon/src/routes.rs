//! The route table of `daemon-routes.ts`: the sessions, their operations and the shutdown.

use hyper::Method;
use llm_sessiond_api::{
    ApiError, NativeCommand, command_body, compact_body, fields, reply_body, session_id,
};
use llm_sessiond_core::{CoreError, ReplyOutcome, SessionCore};
use serde::Serialize;
use serde_json::{Map, Value};

/// `route`: the dispatch of one request to the Core.
///
/// The shape of the request is checked before the Core is asked: an invalid body is a refusal
/// even when the session does not exist.
pub async fn route(
    core: &SessionCore,
    method: &Method,
    path: &str,
    body: &Map<String, Value>,
) -> Result<Value, ApiError> {
    if path == "/sessions" {
        if method == Method::GET {
            return value(core.list());
        }
        if method == Method::POST {
            let selected = body.contains_key("harness");
            fields(
                body,
                if selected {
                    &["sessionId", "harness"]
                } else {
                    &["sessionId"]
                },
            )?;
            let harness = if selected {
                let harness = body
                    .get("harness")
                    .and_then(Value::as_str)
                    .filter(|harness| !harness.is_empty())
                    .ok_or_else(schema_error)?;
                Some(harness.to_owned())
            } else {
                None
            };
            let id = session_id(body.get("sessionId").unwrap_or(&Value::Null))?;
            return value(core.create(&id, harness.as_deref()));
        }
        return Err(method_error());
    }
    let Some((id, operation)) = match_session_path(path) else {
        return Err(route_error());
    };
    let id = session_id(&Value::String(id))?;
    let Some(operation) = operation else {
        if method == Method::GET {
            return value(core.get(&id));
        }
        return Err(method_error());
    };
    if method != Method::POST {
        return Err(method_error());
    }
    match operation.as_str() {
        "command" => {
            let command = command_body(body)?;
            value(core.command(&id, command).await)
        }
        "compact" => {
            let mut command = compact_body(body)?.clone();
            command.insert("type".into(), Value::String("compact".into()));
            value(core.command(&id, NativeCommand(command)).await)
        }
        "reply" => {
            let reply = reply_body(body)?;
            let outcome = core.reply(&id, reply).await.map_err(core_error)?;
            Ok(match outcome {
                ReplyOutcome::Written => serde_json::json!({ "kind": "written" }),
                ReplyOutcome::Rejected => serde_json::json!({ "kind": "rejected" }),
                ReplyOutcome::Unknown => serde_json::json!({ "kind": "unknown" }),
            })
        }
        "start" => {
            fields(body, &[])?;
            value(core.start(&id).await)
        }
        "stop" => {
            fields(body, &[])?;
            value(core.stop(&id).await)
        }
        _ => Err(route_error()),
    }
}

/// `^\/sessions\/([^/]+)(?:\/(start|command|compact|reply|stop))?$`: the id and the operation.
fn match_session_path(path: &str) -> Option<(String, Option<String>)> {
    let rest = path.strip_prefix("/sessions/")?;
    let (id, operation) = match rest.split_once('/') {
        Some((id, operation)) => (id, Some(operation)),
        None => (rest, None),
    };
    if id.is_empty() {
        return None;
    }
    match operation {
        None => Some((id.to_owned(), None)),
        Some(operation)
            if matches!(
                operation,
                "start" | "command" | "compact" | "reply" | "stop"
            ) =>
        {
            Some((id.to_owned(), Some(operation.to_owned())))
        }
        Some(_) => None,
    }
}

/// The answer of a Core call that already ran.
fn value<T: Serialize>(result: Result<T, CoreError>) -> Result<Value, ApiError> {
    let value = result.map_err(core_error)?;
    Ok(serde_json::to_value(value).expect("a Core answer is serializable"))
}

/// `CoreError` is a conflict with its own code; a private reason is never reported.
fn core_error(error: CoreError) -> ApiError {
    ApiError {
        status: 409,
        code: error.code.as_str().to_owned(),
    }
}

fn schema_error() -> ApiError {
    ApiError {
        status: 400,
        code: "schema".into(),
    }
}

fn route_error() -> ApiError {
    ApiError {
        status: 404,
        code: "route".into(),
    }
}

fn method_error() -> ApiError {
    ApiError {
        status: 405,
        code: "method".into(),
    }
}
