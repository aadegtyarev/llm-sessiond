//! The Pi observations that become display: `pi-interaction-events.ts`.

use llm_sessiond_core::{
    InteractionEvent, NativeQuestion, NotificationEvent, NotificationLevel, ToolEvent,
};
use serde_json::Value;

use crate::wire::RecordValue;

/// `display(value)`: null, a string, a boolean, a finite number, an array or an object of display
/// values. A missing field (`undefined` in TS) is not one.
fn display(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(_) | Value::String(_) | Value::Number(_) => true,
        Value::Array(items) => items.iter().all(display),
        Value::Object(fields) => fields.values().all(display),
    }
}

fn display_field(record: &RecordValue, name: &str) -> bool {
    record.get(name).is_some_and(display)
}

fn string<'a>(record: &'a RecordValue, name: &str) -> Option<&'a str> {
    record.get(name).and_then(Value::as_str)
}

fn non_empty_string<'a>(record: &'a RecordValue, name: &str) -> Option<&'a str> {
    string(record, name).filter(|value| !value.is_empty())
}

/// A finite number that is not negative; absent when the field is absent.
fn non_negative_number(record: &RecordValue, name: &str) -> Option<Option<f64>> {
    match record.get(name) {
        None => Some(None),
        Some(value) => value
            .as_f64()
            .filter(|number| number.is_finite() && *number >= 0.0)
            .map(Some),
    }
}

/// `question(record)`: the native question with its display fields only, or `None` for any other
/// shape. `timeout` is kept when present.
pub fn question(record: &RecordValue) -> Option<NativeQuestion> {
    let request_id = non_empty_string(record, "id")?.to_owned();
    let title = string(record, "title")?.to_owned();
    let timeout = non_negative_number(record, "timeout")?;
    match string(record, "method") {
        Some("confirm") => {
            let message = string(record, "message")?.to_owned();
            Some(NativeQuestion::Confirm {
                request_id,
                title,
                timeout,
                message,
            })
        }
        Some("select") => {
            let options = record.get("options")?.as_array()?;
            let options = options
                .iter()
                .map(|option| option.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()?;
            Some(NativeQuestion::Select {
                request_id,
                title,
                timeout,
                options,
            })
        }
        Some("input") => {
            let placeholder = match record.get("placeholder") {
                None => None,
                Some(value) => Some(value.as_str()?.to_owned()),
            };
            Some(NativeQuestion::Input {
                request_id,
                title,
                timeout,
                placeholder,
            })
        }
        _ => None,
    }
}

fn notification(record: &RecordValue) -> Option<NotificationEvent> {
    match string(record, "method") {
        Some("setStatus") => {
            let status_key = string(record, "statusKey")?.to_owned();
            let status_text = match record.get("statusText") {
                None => None,
                Some(value) => Some(value.as_str()?.to_owned()),
            };
            Some(NotificationEvent::SetStatus {
                status_key,
                status_text,
            })
        }
        Some("notify") => {
            let message = string(record, "message")?.to_owned();
            let level = match record.get("notifyType") {
                None => NotificationLevel::Info,
                Some(value) => match value.as_str()? {
                    "info" => NotificationLevel::Info,
                    "warning" => NotificationLevel::Warning,
                    "error" => NotificationLevel::Error,
                    _ => return None,
                },
            };
            Some(NotificationEvent::Notify { message, level })
        }
        _ => None,
    }
}

/// Whitelists the display fields of one native record and returns them as a detached snapshot;
/// `None` for malformed or unsupported records. The record itself is never forwarded.
pub fn interaction_event(record: &RecordValue) -> Option<InteractionEvent> {
    if string(record, "type") == Some("extension_ui_request") {
        if let Some(notification) = notification(record) {
            return Some(InteractionEvent::Notification { notification });
        }
        return question(record).map(|question| InteractionEvent::Question { question });
    }
    let tool_call_id = non_empty_string(record, "toolCallId")?.to_owned();
    let tool_name = string(record, "toolName")?.to_owned();
    let tool = match string(record, "type") {
        Some("tool_execution_start") if display_field(record, "args") => ToolEvent::Start {
            tool_call_id,
            tool_name,
            args: record["args"].clone(),
        },
        Some("tool_execution_update")
            if display_field(record, "args") && display_field(record, "partialResult") =>
        {
            ToolEvent::Update {
                tool_call_id,
                tool_name,
                args: record["args"].clone(),
                partial_result: record["partialResult"].clone(),
            }
        }
        Some("tool_execution_end")
            if display_field(record, "result")
                && record.get("isError").is_some_and(Value::is_boolean) =>
        {
            let duration_ms = non_negative_number(record, "durationMs")?;
            ToolEvent::End {
                tool_call_id,
                tool_name,
                result: record["result"].clone(),
                is_error: record["isError"] == Value::Bool(true),
                duration_ms,
            }
        }
        _ => return None,
    };
    Some(InteractionEvent::Tool { tool })
}
