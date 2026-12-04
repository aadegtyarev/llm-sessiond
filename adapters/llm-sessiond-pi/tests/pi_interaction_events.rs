//! test/pi-interaction-events.test.ts.

use llm_sessiond_core::{InteractionEvent, NotificationEvent, NotificationLevel, ToolEvent};
use llm_sessiond_pi::interaction_events::interaction_event;
use llm_sessiond_test_support::interaction_records::{dialogs, notifications, tools};
use serde_json::{Value, json};

fn object(value: Value) -> serde_json::Map<String, Value> {
    value
        .as_object()
        .expect("a fixture record is an object")
        .clone()
}

/// `[...tools, ...dialogs, ...notifications]`.
fn records() -> Vec<Value> {
    let mut records = tools().to_vec();
    records.extend(dialogs());
    records.extend(notifications());
    records
}

/// `changed(record, field, value)`: `{ ...record, field: value }`.
fn changed(source: &Value, field: &str, value: Value) -> Value {
    let mut record = object(source.clone());
    record.insert(field.into(), value);
    Value::Object(record)
}

/// `field: undefined` in TS: a JSON record on the wire simply has no such field.
fn without(source: &Value, field: &str) -> Value {
    let mut record = object(source.clone());
    record.remove(field);
    Value::Object(record)
}

fn whitelist_and_snapshot(index: usize) {
    let mut source = records()[index].clone();
    let record = changed(&source, "privateDiagnostic", json!("do not expose"));
    let event = interaction_event(&object(record)).expect("a whitelisted record");
    let serialized = serde_json::to_string(&event).expect("serializable");
    assert!(!serialized.contains("privateDiagnostic"));
    // TS proves the event frozen (`Object.isFrozen`); a Rust event is an owned value.
    if let InteractionEvent::Tool { tool } = &event {
        assert!(
            matches!(tool,
                ToolEvent::Start { tool_call_id, .. }
                | ToolEvent::Update { tool_call_id, .. }
                | ToolEvent::End { tool_call_id, .. }
                if tool_call_id == "tool-id"),
            "{tool:?}"
        );
    }
    if source.get("args").is_some() {
        source["args"] = json!({ "changed": [] });
    }
    if let Some(options) = source.get_mut("options").and_then(Value::as_array_mut) {
        options.push(json!("mutated"));
    }
    assert!(!serialized.contains("mutated") && !serialized.contains("changed"));
}

macro_rules! whitelist_cases {
    ($($name:ident => $index:literal),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                whitelist_and_snapshot($index);
            }
        )*
    };
}

whitelist_cases! {
    pi_interaction_events_whitelist_tool_start => 0,
    pi_interaction_events_whitelist_tool_update => 1,
    pi_interaction_events_whitelist_tool_end => 2,
    pi_interaction_events_whitelist_confirm_question => 3,
    pi_interaction_events_whitelist_select_question => 4,
    pi_interaction_events_whitelist_input_question => 5,
    pi_interaction_events_whitelist_status_with_text => 6,
    pi_interaction_events_whitelist_status_without_text => 7,
    pi_interaction_events_whitelist_notify => 8,
}

fn notify_severity(level: Option<&str>) {
    let mut record = json!({ "type": "extension_ui_request", "method": "notify",
        "message": "benign shape probe", "opaqueUnused": { "notifyType": ["warning"] } });
    if let Some(level) = level {
        record["notifyType"] = json!(level);
    }
    let level = match level {
        None | Some("info") => NotificationLevel::Info,
        Some("warning") => NotificationLevel::Warning,
        Some("error") => NotificationLevel::Error,
        _ => unreachable!(),
    };
    assert_eq!(
        interaction_event(&object(record)),
        Some(InteractionEvent::Notification {
            notification: NotificationEvent::Notify {
                message: "benign shape probe".into(),
                level,
            },
        })
    );
}

macro_rules! severity_cases {
    ($($name:ident => $level:expr),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                notify_severity($level);
            }
        )*
    };
}

severity_cases! {
    pi_interaction_events_notify_severity_default_is_info => None,
    pi_interaction_events_notify_severity_info => Some("info"),
    pi_interaction_events_notify_severity_warning => Some("warning"),
    pi_interaction_events_notify_severity_error => Some("error"),
}

fn rejects_notify_severity(notify_type: Value) {
    let record = changed(
        &json!({ "type": "extension_ui_request", "method": "notify", "message": "benign shape probe" }),
        "notifyType",
        notify_type,
    );
    assert_eq!(interaction_event(&object(record)), None);
}

macro_rules! malformed_severity_cases {
    ($($name:ident => $notify_type:expr),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                rejects_notify_severity($notify_type);
            }
        )*
    };
}

malformed_severity_cases! {
    pi_interaction_events_rejects_notify_severity_array_info => json!(["info"]),
    pi_interaction_events_rejects_notify_severity_array_warning => json!(["warning"]),
    pi_interaction_events_rejects_notify_severity_array_error => json!(["error"]),
    pi_interaction_events_rejects_notify_severity_empty_array => json!([]),
    pi_interaction_events_rejects_notify_severity_two_levels => json!(["info", "warning"]),
    pi_interaction_events_rejects_notify_severity_nested_array => json!([["error"]]),
    pi_interaction_events_rejects_notify_severity_object => json!({ "level": "info" }),
    pi_interaction_events_rejects_notify_severity_numeric_key => json!({ "0": "warning" }),
    pi_interaction_events_rejects_notify_severity_null => json!(null),
    pi_interaction_events_rejects_notify_severity_false => json!(false),
    pi_interaction_events_rejects_notify_severity_true => json!(true),
    pi_interaction_events_rejects_notify_severity_zero => json!(0),
    pi_interaction_events_rejects_notify_severity_one => json!(1),
    pi_interaction_events_rejects_notify_severity_empty_string => json!(""),
    pi_interaction_events_rejects_notify_severity_uppercase => json!("INFO"),
    pi_interaction_events_rejects_notify_severity_other => json!("other"),
}

fn ignores_malformed(record: Value) {
    assert_eq!(interaction_event(&object(record)), None);
}

macro_rules! malformed_cases {
    ($($name:ident => $record:expr),* $(,)?) => {
        $(
            #[test]
            fn $name() {
                ignores_malformed($record);
            }
        )*
    };
}

malformed_cases! {
    pi_interaction_events_ignores_tool_start_without_tool_call_id =>
        changed(&tools()[0], "toolCallId", json!("")),
    pi_interaction_events_ignores_tool_update_without_tool_call_id =>
        changed(&tools()[1], "toolCallId", json!("")),
    pi_interaction_events_ignores_tool_end_without_tool_call_id =>
        changed(&tools()[2], "toolCallId", json!("")),
    pi_interaction_events_ignores_tool_start_with_numeric_tool_name =>
        changed(&tools()[0], "toolName", json!(42)),
    pi_interaction_events_ignores_tool_update_with_numeric_tool_name =>
        changed(&tools()[1], "toolName", json!(42)),
    pi_interaction_events_ignores_tool_end_with_numeric_tool_name =>
        changed(&tools()[2], "toolName", json!(42)),
    pi_interaction_events_ignores_tool_start_without_args => without(&tools()[0], "args"),
    pi_interaction_events_ignores_tool_update_without_partial_result =>
        without(&tools()[1], "partialResult"),
    pi_interaction_events_ignores_tool_end_without_result => without(&tools()[2], "result"),
    pi_interaction_events_ignores_tool_end_with_string_is_error =>
        changed(&tools()[2], "isError", json!("false")),
    pi_interaction_events_ignores_tool_end_with_negative_duration =>
        changed(&tools()[2], "durationMs", json!(-1)),
    pi_interaction_events_ignores_confirm_without_id => changed(&dialogs()[0], "id", json!("")),
    pi_interaction_events_ignores_select_without_id => changed(&dialogs()[1], "id", json!("")),
    pi_interaction_events_ignores_input_without_id => changed(&dialogs()[2], "id", json!("")),
    pi_interaction_events_ignores_confirm_with_null_title =>
        changed(&dialogs()[0], "title", json!(null)),
    pi_interaction_events_ignores_select_with_null_title =>
        changed(&dialogs()[1], "title", json!(null)),
    pi_interaction_events_ignores_input_with_null_title =>
        changed(&dialogs()[2], "title", json!(null)),
    pi_interaction_events_ignores_confirm_with_negative_timeout =>
        changed(&dialogs()[0], "timeout", json!(-1)),
    pi_interaction_events_ignores_select_with_negative_timeout =>
        changed(&dialogs()[1], "timeout", json!(-1)),
    pi_interaction_events_ignores_input_with_negative_timeout =>
        changed(&dialogs()[2], "timeout", json!(-1)),
    pi_interaction_events_ignores_confirm_with_numeric_message =>
        changed(&dialogs()[0], "message", json!(42)),
    pi_interaction_events_ignores_select_with_non_string_option =>
        changed(&dialogs()[1], "options", json!(["blue", null])),
    pi_interaction_events_ignores_input_with_non_string_placeholder =>
        changed(&dialogs()[2], "placeholder", json!(false)),
    pi_interaction_events_ignores_status_with_numeric_key =>
        changed(&notifications()[0], "statusKey", json!(1)),
    pi_interaction_events_ignores_status_with_null_text =>
        changed(&notifications()[0], "statusText", json!(null)),
    pi_interaction_events_ignores_notify_with_null_message =>
        changed(&notifications()[2], "message", json!(null)),
    pi_interaction_events_ignores_notify_with_unknown_severity =>
        changed(&notifications()[2], "notifyType", json!("other")),
    pi_interaction_events_ignores_widget_request =>
        json!({ "type": "extension_ui_request", "id": "widget", "method": "setWidget" }),
    pi_interaction_events_ignores_editor_request =>
        json!({ "type": "extension_ui_request", "id": "editor", "method": "editor",
            "title": "outside scope" }),
    pi_interaction_events_ignores_stderr => json!({ "type": "stderr", "text": "private" }),
    pi_interaction_events_ignores_response => json!({ "type": "response", "command": "private" }),
}
