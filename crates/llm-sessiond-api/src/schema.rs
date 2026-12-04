use std::fmt;

use serde::Serialize;
use serde::Serializer;
use serde::ser::SerializeMap;
use serde_json::{Map, Value};

pub const BODY_LIMIT: usize = 65_536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub code: String,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.code)
    }
}

impl std::error::Error for ApiError {}

fn schema_error() -> ApiError {
    ApiError {
        status: 400,
        code: "schema".into(),
    }
}

pub fn record(value: &Value) -> Result<&Map<String, Value>, ApiError> {
    value.as_object().ok_or_else(schema_error)
}

pub fn lexical_id(value: &Value) -> Result<String, ApiError> {
    match value {
        Value::String(id) if is_id(id) => Ok(id.clone()),
        _ => Err(schema_error()),
    }
}

pub fn session_id(value: &Value) -> Result<String, ApiError> {
    let id = lexical_id(value)?;
    // Session IDs must survive standard URL dot-segment normalization unchanged.
    if id == "." || id == ".." {
        return Err(schema_error());
    }
    Ok(id)
}

/// A native command: any JSON object with a non-empty string `type`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct NativeCommand(pub Map<String, Value>);

pub fn command_body(value: &Map<String, Value>) -> Result<NativeCommand, ApiError> {
    match value.get("type") {
        Some(Value::String(kind)) if !kind.is_empty() => Ok(NativeCommand(value.clone())),
        _ => Err(schema_error()),
    }
}

pub fn compact_body(value: &Map<String, Value>) -> Result<&Map<String, Value>, ApiError> {
    if value.keys().any(|key| key != "customInstructions")
        || value
            .get("customInstructions")
            .is_some_and(|value| !value.is_string())
    {
        return Err(schema_error());
    }
    Ok(value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionMethod {
    Confirm,
    Select,
    Input,
}

/// Exactly one of `{requestId, method:"confirm", confirmed}`, `{requestId, method:"select"|"input", value}`
/// or `{requestId, method, cancelled:true}`; [reply_body] rejects every other shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuestionReply {
    Confirm {
        request_id: String,
        confirmed: bool,
    },
    Select {
        request_id: String,
        value: String,
    },
    Input {
        request_id: String,
        value: String,
    },
    Cancelled {
        request_id: String,
        method: QuestionMethod,
    },
}

impl QuestionReply {
    fn request_id(&self) -> &str {
        match self {
            QuestionReply::Confirm { request_id, .. }
            | QuestionReply::Select { request_id, .. }
            | QuestionReply::Input { request_id, .. }
            | QuestionReply::Cancelled { request_id, .. } => request_id,
        }
    }
}

impl Serialize for QuestionReply {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(3))?;
        map.serialize_entry("requestId", self.request_id())?;
        match self {
            QuestionReply::Confirm { confirmed, .. } => {
                map.serialize_entry("method", "confirm")?;
                map.serialize_entry("confirmed", confirmed)?;
            }
            QuestionReply::Select { value, .. } => {
                map.serialize_entry("method", "select")?;
                map.serialize_entry("value", value)?;
            }
            QuestionReply::Input { value, .. } => {
                map.serialize_entry("method", "input")?;
                map.serialize_entry("value", value)?;
            }
            QuestionReply::Cancelled { method, .. } => {
                map.serialize_entry("method", method)?;
                map.serialize_entry("cancelled", &true)?;
            }
        }
        map.end()
    }
}

pub fn reply_body(value: &Map<String, Value>) -> Result<QuestionReply, ApiError> {
    let request_id = match value.get("requestId") {
        Some(Value::String(request_id)) if !request_id.is_empty() => request_id,
        _ => return Err(schema_error()),
    };
    let method = match value.get("method").and_then(Value::as_str) {
        Some("confirm") => QuestionMethod::Confirm,
        Some("select") => QuestionMethod::Select,
        Some("input") => QuestionMethod::Input,
        _ => return Err(schema_error()),
    };
    let request_id = request_id.clone();
    if value.get("cancelled") == Some(&Value::Bool(true)) {
        fields(value, &["requestId", "method", "cancelled"])?;
        return Ok(QuestionReply::Cancelled { request_id, method });
    }
    let string_field = |name: &str| match value.get(name) {
        Some(Value::String(text)) => Ok(text.clone()),
        _ => Err(schema_error()),
    };
    match method {
        QuestionMethod::Confirm => {
            fields(value, &["requestId", "method", "confirmed"])?;
            let confirmed = match value.get("confirmed") {
                Some(Value::Bool(confirmed)) => *confirmed,
                _ => return Err(schema_error()),
            };
            Ok(QuestionReply::Confirm {
                request_id,
                confirmed,
            })
        }
        QuestionMethod::Select => {
            fields(value, &["requestId", "method", "value"])?;
            Ok(QuestionReply::Select {
                request_id,
                value: string_field("value")?,
            })
        }
        QuestionMethod::Input => {
            fields(value, &["requestId", "method", "value"])?;
            Ok(QuestionReply::Input {
                request_id,
                value: string_field("value")?,
            })
        }
    }
}

pub fn fields(value: &Map<String, Value>, names: &[&str]) -> Result<(), ApiError> {
    if value.len() != names.len() || names.iter().any(|name| !value.contains_key(*name)) {
        return Err(schema_error());
    }
    Ok(())
}

fn is_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}
