//! test/pi-interaction-records.ts: the whitelisted interaction records and their answers.

use llm_sessiond_api::QuestionReply;
use serde_json::{Value, json};

pub fn dialogs() -> [Value; 3] {
    [
        json!({ "type": "extension_ui_request", "id": "confirm-id", "method": "confirm",
            "title": "fixture confirm", "message": "benign?" }),
        json!({ "type": "extension_ui_request", "id": "select-id", "method": "select",
            "title": "fixture select", "options": ["blue", "green"] }),
        json!({ "type": "extension_ui_request", "id": "input-id", "method": "input",
            "title": "fixture input", "placeholder": "word" }),
    ]
}

pub fn tools() -> [Value; 3] {
    [
        json!({ "type": "tool_execution_start", "toolCallId": "tool-id", "toolName": "fixture",
            "args": { "nested": ["x"] } }),
        json!({ "type": "tool_execution_update", "toolCallId": "tool-id", "toolName": "fixture",
            "args": {}, "partialResult": { "content": ["partial"] } }),
        json!({ "type": "tool_execution_end", "toolCallId": "tool-id", "toolName": "fixture",
            "result": { "content": ["final"] }, "isError": false, "durationMs": 3 }),
    ]
}

pub fn notifications() -> [Value; 3] {
    [
        json!({ "type": "extension_ui_request", "id": "status", "method": "setStatus",
            "statusKey": "fixture", "statusText": "waiting" }),
        json!({ "type": "extension_ui_request", "id": "clear", "method": "setStatus",
            "statusKey": "fixture" }),
        json!({ "type": "extension_ui_request", "id": "notify", "method": "notify",
            "message": "benign" }),
    ]
}

/// The answers to [dialogs], in order.
pub fn answers() -> [QuestionReply; 3] {
    [
        QuestionReply::Confirm {
            request_id: "confirm-id".into(),
            confirmed: true,
        },
        QuestionReply::Select {
            request_id: "select-id".into(),
            value: "blue".into(),
        },
        QuestionReply::Input {
            request_id: "input-id".into(),
            value: "hello".into(),
        },
    ]
}
