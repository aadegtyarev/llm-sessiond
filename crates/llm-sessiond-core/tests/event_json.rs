use llm_sessiond_core::{
    CoreEvent, HarnessEvent, InteractionEvent, NativeQuestion, NotificationEvent,
    NotificationLevel, SessionStatus, SessionView, ToolEvent,
};
use serde_json::{Value, json};

fn shape(event: impl Into<CoreEvent>) -> Value {
    serde_json::to_value(event.into()).unwrap()
}

#[test]
fn core_events_serialize_to_the_documented_shapes() {
    let session = |status, harness: Option<&str>| CoreEvent::Session {
        session: SessionView {
            session_id: "s".into(),
            status,
            harness: harness.map(str::to_owned),
        },
    };
    let tool = |tool| CoreEvent::Tool {
        tool,
        session_id: "s".into(),
    };
    let question = |question| CoreEvent::Question {
        question,
        session_id: "s".into(),
    };
    let notification = |notification| CoreEvent::Notification {
        notification,
        session_id: "s".into(),
    };
    let cases = [
        (
            session(SessionStatus::Created, None),
            json!({ "type": "session", "session": { "sessionId": "s", "status": "created" } }),
        ),
        (
            session(SessionStatus::Running, Some("pi")),
            json!({ "type": "session", "session": { "sessionId": "s", "status": "running", "harness": "pi" } }),
        ),
        (
            tool(ToolEvent::Start {
                tool_call_id: "t".into(),
                tool_name: "fixture".into(),
                args: json!({ "nested": ["x"] }),
            }),
            json!({ "type": "tool", "phase": "start", "sessionId": "s", "toolCallId": "t", "toolName": "fixture", "args": { "nested": ["x"] } }),
        ),
        (
            tool(ToolEvent::Update {
                tool_call_id: "t".into(),
                tool_name: "fixture".into(),
                args: json!({}),
                partial_result: json!({ "content": ["partial"] }),
            }),
            json!({ "type": "tool", "phase": "update", "sessionId": "s", "toolCallId": "t", "toolName": "fixture", "args": {}, "partialResult": { "content": ["partial"] } }),
        ),
        (
            tool(ToolEvent::End {
                tool_call_id: "t".into(),
                tool_name: "fixture".into(),
                result: json!({ "content": ["final"] }),
                is_error: false,
                duration_ms: Some(3.0),
            }),
            json!({ "type": "tool", "phase": "end", "sessionId": "s", "toolCallId": "t", "toolName": "fixture", "result": { "content": ["final"] }, "isError": false, "durationMs": 3.0 }),
        ),
        (
            tool(ToolEvent::End {
                tool_call_id: "t".into(),
                tool_name: "fixture".into(),
                result: Value::Null,
                is_error: true,
                duration_ms: None,
            }),
            json!({ "type": "tool", "phase": "end", "sessionId": "s", "toolCallId": "t", "toolName": "fixture", "result": null, "isError": true }),
        ),
        (
            question(NativeQuestion::Confirm {
                request_id: "q".into(),
                title: "fixture confirm".into(),
                timeout: Some(1500.0),
                message: "benign?".into(),
            }),
            json!({ "type": "question", "sessionId": "s", "question": { "method": "confirm", "requestId": "q", "title": "fixture confirm", "timeout": 1500.0, "message": "benign?" } }),
        ),
        (
            question(NativeQuestion::Select {
                request_id: "q".into(),
                title: "fixture select".into(),
                timeout: None,
                options: vec!["blue".into(), "green".into()],
            }),
            json!({ "type": "question", "sessionId": "s", "question": { "method": "select", "requestId": "q", "title": "fixture select", "options": ["blue", "green"] } }),
        ),
        (
            question(NativeQuestion::Input {
                request_id: "q".into(),
                title: "fixture input".into(),
                timeout: None,
                placeholder: Some("word".into()),
            }),
            json!({ "type": "question", "sessionId": "s", "question": { "method": "input", "requestId": "q", "title": "fixture input", "placeholder": "word" } }),
        ),
        (
            question(NativeQuestion::Input {
                request_id: "q".into(),
                title: "fixture input".into(),
                timeout: None,
                placeholder: None,
            }),
            json!({ "type": "question", "sessionId": "s", "question": { "method": "input", "requestId": "q", "title": "fixture input" } }),
        ),
        (
            notification(NotificationEvent::SetStatus {
                status_key: "fixture".into(),
                status_text: Some("waiting".into()),
            }),
            json!({ "type": "notification", "sessionId": "s", "method": "setStatus", "statusKey": "fixture", "statusText": "waiting" }),
        ),
        (
            notification(NotificationEvent::SetStatus {
                status_key: "fixture".into(),
                status_text: None,
            }),
            json!({ "type": "notification", "sessionId": "s", "method": "setStatus", "statusKey": "fixture" }),
        ),
        (
            notification(NotificationEvent::Notify {
                message: "benign".into(),
                level: NotificationLevel::Warning,
            }),
            json!({ "type": "notification", "sessionId": "s", "method": "notify", "message": "benign", "level": "warning" }),
        ),
        (
            CoreEvent::NativeRecord {
                record: json!({ "jsonrpc": "2.0", "result": { "values": [1] } }),
                session_id: "s".into(),
            },
            json!({ "type": "native-record", "sessionId": "s", "record": { "jsonrpc": "2.0", "result": { "values": [1] } } }),
        ),
        (
            CoreEvent::Text {
                text: "hello".into(),
                session_id: "s".into(),
            },
            json!({ "type": "text", "sessionId": "s", "text": "hello" }),
        ),
    ];
    for (event, expected) in cases {
        assert_eq!(shape(event), expected);
    }
}

#[test]
fn harness_events_gain_the_core_session_id_without_other_changes() {
    let (request_id, title) = ("q".to_owned(), "fixture select".to_owned());
    let cases = [
        (
            HarnessEvent::Text {
                text: "hello".into(),
            },
            json!({ "type": "text", "sessionId": "s", "text": "hello" }),
        ),
        (
            HarnessEvent::NativeRecord {
                record: json!({ "extra": { "id": "native-id" } }),
            },
            json!({ "type": "native-record", "sessionId": "s", "record": { "extra": { "id": "native-id" } } }),
        ),
        (
            HarnessEvent::Tool {
                tool: ToolEvent::Start {
                    tool_call_id: "t".into(),
                    tool_name: "fixture".into(),
                    args: json!({}),
                },
            },
            json!({ "type": "tool", "phase": "start", "sessionId": "s", "toolCallId": "t", "toolName": "fixture", "args": {} }),
        ),
        (
            InteractionEvent::Question {
                question: NativeQuestion::Select {
                    request_id,
                    title,
                    timeout: None,
                    options: vec!["blue".into()],
                },
            }
            .into(),
            json!({ "type": "question", "sessionId": "s", "question": { "method": "select", "requestId": "q", "title": "fixture select", "options": ["blue"] } }),
        ),
        (
            InteractionEvent::Notification {
                notification: NotificationEvent::Notify {
                    message: "benign".into(),
                    level: NotificationLevel::Info,
                },
            }
            .into(),
            json!({ "type": "notification", "sessionId": "s", "method": "notify", "message": "benign", "level": "info" }),
        ),
    ];
    for (event, expected) in cases {
        assert_eq!(shape(event.with_session_id("s".into())), expected);
    }
}
