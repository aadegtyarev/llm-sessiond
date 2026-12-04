//! test/claude-events.test.ts: the display mapping over the native records of the TS tests.

use std::sync::{Arc, Mutex};

use llm_sessiond_claude_code::create_claude_events;
use llm_sessiond_core::HarnessEvent;
use serde_json::{Value, json};

/// `display()`: the events of one native stream, as the JSON the TS `deepEqual` compares.
fn display() -> (
    llm_sessiond_claude_code::ClaudeEvents,
    Arc<Mutex<Vec<Value>>>,
) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let events = create_claude_events(move |event: HarnessEvent| {
        sink.lock()
            .unwrap()
            .push(serde_json::to_value(&event).expect("serializable"));
    });
    (events, seen)
}

fn recorded(seen: &Arc<Mutex<Vec<Value>>>) -> Vec<Value> {
    seen.lock().unwrap().clone()
}

/// `stream(event)`: a root stream event of the native history, not of the local session.
fn stream(event: Value) -> Value {
    json!({ "type": "stream_event", "event": event,
        "session_id": "native-history-not-local", "parent_tool_use_id": null })
}

/// `scopedStream(parent, event)`: `parent === undefined` omits the attribution field.
fn scoped_stream(parent: Option<Value>, event: Value) -> Value {
    let mut record = json!({ "type": "stream_event", "event": event });
    if let Some(parent) = parent {
        record["parent_tool_use_id"] = parent;
    }
    record
}

fn tool_block_start(id: &str) -> Value {
    json!({ "type": "content_block_start", "index": 0,
        "content_block": { "type": "tool_use", "id": id, "name": "Read", "input": {} } })
}

fn args_delta(partial_json: &str) -> Value {
    json!({ "type": "content_block_delta", "index": 0,
        "delta": { "type": "input_json_delta", "partial_json": partial_json } })
}

#[tokio::test(flavor = "current_thread")]
async fn claude_events_only_stream_text_delta_no_final_assistant_duplicate_or_private_frames() {
    let (f, seen) = display();
    for record in [
        json!({ "type": "system", "subtype": "init", "private": "configuration" }),
        json!({ "type": "private_unknown", "text": "private" }),
        stream(json!({ "type": "content_block_delta",
            "delta": { "type": "thinking_delta", "thinking": "private" } })),
        stream(json!({ "type": "content_block_delta",
            "delta": { "type": "signature_delta", "signature": "private" } })),
        json!({ "type": "assistant", "message": { "content": [
            { "type": "text", "text": "final duplicate" }] } }),
        stream(json!({ "type": "content_block_delta",
            "delta": { "type": "text_delta", "text": "🙂 actual text" } })),
    ] {
        f.event(&record);
    }
    assert_eq!(
        recorded(&seen),
        vec![json!({ "type": "text", "text": "🙂 actual text" })]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn claude_events_full_permission_cancellation_results_are_native_records_without_narrowing() {
    let (f, seen) = display();
    let records = vec![
        json!({ "type": "control_request", "request_id": "native-permission", "request": {
            "subtype": "can_use_tool", "tool_name": "Read", "tool_use_id": "tool-native",
            "input": { "paths": ["one", "two"], "nested": { "x": false } },
            "permission_suggestions": [{ "type": "addRules",
                "rules": [{ "toolName": "Read", "ruleContent": "**" }] }],
            "blocked_path": "/operator/path", "future": { "rich": true } } }),
        json!({ "type": "control_cancel_request", "request_id": "native-permission", "future": [1] }),
        json!({ "type": "result", "session_id": "history-a", "subtype": "success",
            "is_error": false, "usage": { "input_tokens": 1 },
            "modelUsage": { "native": { "costUSD": 0.01 } }, "result": "whole", "future": [1] }),
        json!({ "type": "result", "session_id": "history-b", "subtype": "error_during_execution",
            "is_error": true, "errors": ["actual native error"], "usage": { "output_tokens": 2 },
            "future": { "preserved": true } }),
    ];
    for record in &records {
        f.event(record);
    }
    assert_eq!(
        recorded(&seen),
        records
            .iter()
            .map(|record| json!({ "type": "native-record", "record": record }))
            .collect::<Vec<Value>>()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn claude_events_genuine_tool_ids_partial_args_and_execution_result() {
    let (f, seen) = display();
    f.event(&stream(json!({ "type": "content_block_start", "index": 4,
        "content_block": { "type": "tool_use", "id": "native-tool", "name": "Read",
            "input": {} } })));
    f.event(&stream(json!({ "type": "content_block_delta", "index": 4,
        "delta": { "type": "input_json_delta", "partial_json": "{\"paths\":" } })));
    f.event(&stream(json!({ "type": "content_block_delta", "index": 4,
        "delta": { "type": "input_json_delta", "partial_json": "[\"one\",\"two\"]}" } })));
    f.event(&stream(json!({ "type": "content_block_stop", "index": 4 })));
    f.event(&json!({ "type": "assistant", "message": { "content": [
        { "type": "tool_use", "id": "native-tool", "name": "Read",
            "input": { "paths": ["one", "two"] }, "private": "not display" }] } }));
    f.event(&json!({ "type": "result", "subtype": "success", "is_error": false }));
    assert!(
        !recorded(&seen)
            .iter()
            .any(|event| event["type"] == json!("tool") && event["phase"] == json!("end"))
    );
    f.event(&json!({ "type": "user", "message": { "content": [
        { "type": "tool_result", "tool_use_id": "native-tool",
            "content": [{ "type": "text", "text": "native tool error" }],
            "is_error": true, "private": "not display" }] } }));
    let tools: Vec<Value> = recorded(&seen)
        .into_iter()
        .filter(|event| event["type"] == json!("tool"))
        .collect();
    assert_eq!(
        tools,
        vec![
            json!({ "type": "tool", "phase": "start", "toolCallId": "native-tool",
                "toolName": "Read", "args": {} }),
            json!({ "type": "tool", "phase": "update", "toolCallId": "native-tool",
                "toolName": "Read", "args": {}, "partialResult": "{\"paths\":" }),
            json!({ "type": "tool", "phase": "update", "toolCallId": "native-tool",
                "toolName": "Read", "args": { "paths": ["one", "two"] },
                "partialResult": "{\"paths\":[\"one\",\"two\"]}" }),
            json!({ "type": "tool", "phase": "update", "toolCallId": "native-tool",
                "toolName": "Read", "args": { "paths": ["one", "two"] },
                "partialResult": { "paths": ["one", "two"] } }),
            json!({ "type": "tool", "phase": "end", "toolCallId": "native-tool",
                "toolName": "Read",
                "result": [{ "type": "text", "text": "native tool error" }], "isError": true }),
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn claude_events_final_tool_use_works_without_partials_and_loss_is_isolated() {
    let (f, seen) = display();
    for id in ["one", "two"] {
        f.event(&json!({ "type": "assistant", "message": { "content": [
            { "type": "tool_use", "id": id, "name": "Read", "input": { "id": id } }] } }));
    }
    f.event(&stream(json!({ "type": "message_start",
        "message": { "id": "new-native-message" } })));
    f.event(&stream(json!({ "type": "content_block_delta", "index": 0,
        "delta": { "type": "input_json_delta", "partial_json": "{}" } })));
    f.event(&json!({ "type": "user", "message": { "content": [
        { "type": "tool_result", "tool_use_id": "two", "content": "ok" }] } }));
    assert_eq!(
        recorded(&seen).last().cloned(),
        Some(json!({ "type": "tool", "phase": "end", "toolCallId": "two",
            "toolName": "Read", "result": "ok", "isError": false }))
    );
    f.clear();
    f.event(&json!({ "type": "user", "message": { "content": [
        { "type": "tool_result", "tool_use_id": "one", "content": "late" }] } }));
    assert_eq!(
        recorded(&seen)
            .iter()
            .filter(|event| event["type"] == json!("tool") && event["phase"] == json!("end"))
            .count(),
        1
    );
}

async fn claude_events_interleaved_native_parent_streams_assemble_index0(parent_a: Option<Value>) {
    let (f, seen) = display();
    let parent_b = Some(json!("parent-B"));
    f.event(&scoped_stream(
        parent_a.clone(),
        json!({ "type": "message_start", "message": { "id": "message-A" } }),
    ));
    f.event(&scoped_stream(parent_a.clone(), tool_block_start("tool-A")));
    f.event(&scoped_stream(parent_a.clone(), args_delta("{\"source\":")));
    f.event(&scoped_stream(
        parent_b.clone(),
        json!({ "type": "message_start", "message": { "id": "message-B" } }),
    ));
    f.event(&scoped_stream(parent_b.clone(), tool_block_start("tool-B")));
    f.event(&scoped_stream(parent_b.clone(), args_delta("{\"source\":")));
    f.event(&scoped_stream(parent_a.clone(), args_delta("\"A\"}")));
    f.event(&scoped_stream(parent_b, args_delta("\"B\"}")));
    let updates: Vec<Value> = recorded(&seen)
        .into_iter()
        .filter(|event| event["type"] == json!("tool") && event["phase"] == json!("update"))
        .collect();
    assert_eq!(
        updates,
        vec![
            json!({ "type": "tool", "phase": "update", "toolCallId": "tool-A",
                "toolName": "Read", "args": {}, "partialResult": "{\"source\":" }),
            json!({ "type": "tool", "phase": "update", "toolCallId": "tool-B",
                "toolName": "Read", "args": {}, "partialResult": "{\"source\":" }),
            json!({ "type": "tool", "phase": "update", "toolCallId": "tool-A",
                "toolName": "Read", "args": { "source": "A" },
                "partialResult": "{\"source\":\"A\"}" }),
            json!({ "type": "tool", "phase": "update", "toolCallId": "tool-B",
                "toolName": "Read", "args": { "source": "B" },
                "partialResult": "{\"source\":\"B\"}" }),
        ]
    );
}

macro_rules! parent_stream_cases {
    ($($name:ident => $parent:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_events_interleaved_native_parent_streams_assemble_index0($parent).await;
            }
        )*
    };
}

parent_stream_cases! {
    claude_events_interleaved_native_parent_streams_assemble_index0_for_parent_a =>
        Some(json!("parent-A")),
    claude_events_interleaved_native_parent_streams_assemble_index0_for_null =>
        Some(Value::Null),
    claude_events_interleaved_native_parent_streams_assemble_index0_for_omitted => None,
}

async fn claude_events_an_ending_cleans_only_its_native_assembly(ending: &str) {
    let (f, seen) = display();
    let parent_a = Some(json!("parent-A"));
    let parent_b = Some(json!("parent-B"));
    f.event(&scoped_stream(parent_a.clone(), tool_block_start("tool-A")));
    f.event(&scoped_stream(parent_a.clone(), args_delta("{\"source\":")));
    f.event(&scoped_stream(parent_b.clone(), tool_block_start("tool-B")));
    f.event(&scoped_stream(parent_b.clone(), args_delta("{\"source\":")));
    f.event(&scoped_stream(
        parent_a.clone(),
        json!({ "type": ending, "index": 0, "message": { "id": "new-message-A" } }),
    ));
    let before_late_delta = recorded(&seen).len();
    f.event(&scoped_stream(parent_a, args_delta("\"stale-A\"}")));
    assert_eq!(recorded(&seen).len(), before_late_delta);
    f.event(&scoped_stream(parent_b, args_delta("\"B\"}")));
    assert_eq!(
        recorded(&seen).last().cloned(),
        Some(
            json!({ "type": "tool", "phase": "update", "toolCallId": "tool-B",
            "toolName": "Read", "args": { "source": "B" },
            "partialResult": "{\"source\":\"B\"}" })
        )
    );
    f.event(&json!({ "type": "result", "subtype": "success", "is_error": false }));
    assert!(
        !recorded(&seen)
            .iter()
            .any(|event| event["type"] == json!("tool") && event["phase"] == json!("end"))
    );
    for tool_use_id in ["tool-A", "tool-B"] {
        f.event(&json!({ "type": "user", "message": { "content": [
            { "type": "tool_result", "tool_use_id": tool_use_id, "content": "actual result" }] } }));
    }
    let ends: Vec<Value> = recorded(&seen)
        .into_iter()
        .filter(|event| event["type"] == json!("tool") && event["phase"] == json!("end"))
        .collect();
    assert_eq!(
        ends,
        ["tool-A", "tool-B"].map(|tool_call_id| json!({ "type": "tool", "phase": "end",
                "toolCallId": tool_call_id, "toolName": "Read", "result": "actual result",
                "isError": false }))
    );
}

macro_rules! ending_cases {
    ($($name:ident => $ending:literal),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_events_an_ending_cleans_only_its_native_assembly($ending).await;
            }
        )*
    };
}

ending_cases! {
    claude_events_a_content_block_stop_cleans_only_its_native_assembly => "content_block_stop",
    claude_events_a_message_stop_cleans_only_its_native_assembly => "message_stop",
    claude_events_a_message_start_cleans_only_its_native_assembly => "message_start",
}

#[tokio::test(flavor = "current_thread")]
async fn claude_events_null_and_omitted_parent_denote_root_and_clear_removes_every_assembly() {
    let (f, seen) = display();
    f.event(&scoped_stream(
        Some(Value::Null),
        tool_block_start("root-tool"),
    ));
    f.event(&scoped_stream(None, args_delta("{\"root\":true}")));
    assert_eq!(
        recorded(&seen).last().cloned(),
        Some(
            json!({ "type": "tool", "phase": "update", "toolCallId": "root-tool",
            "toolName": "Read", "args": { "root": true },
            "partialResult": "{\"root\":true}" })
        )
    );
    f.event(&scoped_stream(
        Some(json!("parent-A")),
        tool_block_start("tool-A"),
    ));
    f.clear();
    let before = recorded(&seen).len();
    for parent in [Some(Value::Null), None, Some(json!("parent-A"))] {
        f.event(&scoped_stream(parent, args_delta("{}")));
    }
    assert_eq!(recorded(&seen).len(), before);
}

async fn claude_events_an_invalid_parent_cannot_consume_root_arguments(parent: Value) {
    let (f, seen) = display();
    f.event(&scoped_stream(
        Some(Value::Null),
        tool_block_start("root-tool"),
    ));
    let before = recorded(&seen).len();
    f.event(&scoped_stream(
        Some(parent.clone()),
        args_delta("{\"wrong\":true}"),
    ));
    assert_eq!(recorded(&seen).len(), before);
    f.event(&scoped_stream(
        Some(parent),
        json!({ "type": "message_start" }),
    ));
    f.event(&scoped_stream(
        Some(Value::Null),
        args_delta("{\"root\":true}"),
    ));
    assert_eq!(
        recorded(&seen).last().cloned(),
        Some(
            json!({ "type": "tool", "phase": "update", "toolCallId": "root-tool",
            "toolName": "Read", "args": { "root": true },
            "partialResult": "{\"root\":true}" })
        )
    );
}

macro_rules! invalid_parent_cases {
    ($($name:ident => $parent:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_events_an_invalid_parent_cannot_consume_root_arguments($parent).await;
            }
        )*
    };
}

invalid_parent_cases! {
    claude_events_a_numeric_parent_cannot_consume_root_arguments => json!(3),
    claude_events_an_object_parent_cannot_consume_root_arguments => json!({}),
    claude_events_a_false_parent_cannot_consume_root_arguments => json!(false),
}

async fn claude_events_no_fabricated_tool_phase(block: Value) {
    let (f, seen) = display();
    f.event(&json!({ "type": "assistant", "message": { "content": [block.clone()] } }));
    f.event(&json!({ "type": "user", "message": { "content": [block] } }));
    assert_eq!(recorded(&seen), Vec::<Value>::new());
}

macro_rules! fabricated_cases {
    ($($name:ident => $block:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_events_no_fabricated_tool_phase($block).await;
            }
        )*
    };
}

fabricated_cases! {
    claude_events_no_fabricated_tool_phase_for_a_numeric_tool_id =>
        json!({ "type": "tool_use", "id": 3, "name": "Read", "input": {} }),
    claude_events_no_fabricated_tool_phase_for_a_numeric_tool_name =>
        json!({ "type": "tool_use", "id": "id", "name": 3, "input": {} }),
    claude_events_no_fabricated_tool_phase_for_an_array_input =>
        json!({ "type": "tool_use", "id": "id", "name": "Read", "input": [] }),
    claude_events_no_fabricated_tool_phase_for_an_unseen_tool_result =>
        json!({ "type": "tool_result", "tool_use_id": "unseen",
            "content": "no invented name" }),
    claude_events_no_fabricated_tool_phase_for_a_thinking_block =>
        json!({ "type": "thinking", "thinking": "not display" }),
}

/// `Map<number, …>`: the block index is the number, so `4` and `4.0` are one assembly.
#[tokio::test(flavor = "current_thread")]
async fn claude_events_a_numeric_block_index_assembles_4_and_4_0_as_one_block() {
    let (f, seen) = display();
    f.event(&stream(json!({ "type": "content_block_start", "index": 4,
        "content_block": { "type": "tool_use", "id": "native-tool", "name": "Read",
            "input": {} } })));
    f.event(&stream(
        json!({ "type": "content_block_delta", "index": 4.0,
        "delta": { "type": "input_json_delta", "partial_json": "{\"paths\":[\"one\"]}" } }),
    ));
    assert_eq!(
        recorded(&seen).last().cloned(),
        Some(
            json!({ "type": "tool", "phase": "update", "toolCallId": "native-tool",
            "toolName": "Read", "args": { "paths": ["one"] },
            "partialResult": "{\"paths\":[\"one\"]}" })
        )
    );
    f.event(&stream(json!({ "type": "content_block_stop", "index": 4 })));
    let before = recorded(&seen).len();
    f.event(&stream(
        json!({ "type": "content_block_delta", "index": 4.0,
        "delta": { "type": "input_json_delta", "partial_json": "{}" } }),
    ));
    assert_eq!(recorded(&seen).len(), before);
    // SameValueZero: `-0` and `0` are one key as well.
    f.event(&stream(json!({ "type": "content_block_start", "index": 0,
        "content_block": { "type": "tool_use", "id": "zero-tool", "name": "Read",
            "input": {} } })));
    f.event(&stream(
        json!({ "type": "content_block_delta", "index": -0.0,
        "delta": { "type": "input_json_delta", "partial_json": "{\"zero\":true}" } }),
    ));
    assert_eq!(
        recorded(&seen).last().cloned(),
        Some(
            json!({ "type": "tool", "phase": "update", "toolCallId": "zero-tool",
            "toolName": "Read", "args": { "zero": true },
            "partialResult": "{\"zero\":true}" })
        )
    );
    f.event(&stream(
        json!({ "type": "content_block_stop", "index": -0.0 }),
    ));
    let before = recorded(&seen).len();
    f.event(&stream(json!({ "type": "content_block_delta", "index": 0,
        "delta": { "type": "input_json_delta", "partial_json": "{}" } })));
    assert_eq!(recorded(&seen).len(), before);
}
