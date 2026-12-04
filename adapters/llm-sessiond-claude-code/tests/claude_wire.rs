//! test/claude-wire.test.ts: the wire over the double of the TS tests.
//!
//! The TS double buffers the frames in memory and answers a native reply without waiting for
//! the local write; the Rust wire carries one frame at a time and the test releases every frame
//! before the next one. The order, the correlated answers, the written outcomes and the losses
//! are the same.

mod common;

use common::{Command, WireDouble, control, object};
use llm_sessiond_core::CoreErrorCode;
use serde_json::{Map, Value, json};

/// The `control(request_id)` fixture with another subtype.
fn control_with(request_id: Option<&str>, subtype: &str) -> Value {
    let mut record = object(control(request_id));
    record.insert("request".into(), json!({ "subtype": subtype }));
    Value::Object(record)
}

/// The code of a rejected command.
async fn rejection(command: &mut Command) -> CoreErrorCode {
    command.wait().await.expect_err("expected a rejection").code
}

/// The identical bytes: coalesced, every two-chunk split, and byte-by-byte.
fn chunk_partitions(bytes: &[u8]) -> Vec<Vec<Vec<u8>>> {
    let mut partitions = vec![vec![bytes.to_vec()]];
    for cut in 1..bytes.len() {
        partitions.push(vec![bytes[..cut].to_vec(), bytes[cut..].to_vec()]);
    }
    partitions.push(bytes.iter().map(|byte| vec![*byte]).collect());
    partitions
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_reverse_full_native_replies_need_neither_callback_nor_drain() {
    let f = WireDouble::new();
    let mut a = f.command(control(Some("original-a")));
    let mut b = f.command(control(Some("original-b")));
    a.start();
    b.start();
    // The correlation is by the nested request id, never by the order of the replies.
    let answer_b = f
        .respond_to(
            "original-b",
            json!({ "subtype": "error", "error": "native refusal", "usage": { "all": 8 },
                "future": [1] }),
        )
        .await;
    assert_eq!(b.wait().await.unwrap().unwrap(), answer_b);
    let answer_a = f
        .respond_to(
            "original-a",
            json!({ "response": { "models": ["native"], "unknown": true } }),
        )
        .await;
    assert_eq!(a.wait().await.unwrap().unwrap(), answer_a);
    assert_eq!(f.losses(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_a_pending_control_does_not_queue_the_later_writes() {
    let f = WireDouble::new();
    let mut long = f.command(control(None));
    long.start();
    let mut interrupt = f.command(control_with(Some("interrupt"), "interrupt"));
    interrupt.start();
    // The interrupt is answered while the first control is still pending.
    let interrupt_answer = f.respond_to("interrupt", json!({})).await;
    assert_eq!(interrupt.wait().await.unwrap().unwrap(), interrupt_answer);
    let permission = json!({ "type": "control_response", "response": { "subtype": "success",
        "request_id": "native-permission", "response": { "behavior": "allow",
            "updatedInput": { "x": [1] } } } });
    let records = vec![
        json!({ "type": "user", "message": { "role": "user", "content": "a" } }),
        json!({ "type": "user", "message": { "role": "user", "content": "b" } }),
        permission.clone(),
        json!({ "type": "future_oneway", "v": 3 }),
    ];
    let mut writes: Vec<Command> = records
        .iter()
        .map(|record| f.command(record.clone()))
        .collect();
    for write in &mut writes {
        write.start();
    }
    // The pipe carries one frame at a time: every frame is released before the next one.
    for _ in 0..6 {
        f.release().await;
    }
    for write in &mut writes {
        assert_eq!(
            write.wait().await.unwrap().unwrap(),
            json!({ "kind": "written" })
        );
    }
    assert_eq!(f.frames()[2..], records);
    assert_eq!(f.events(), Vec::<Value>::new());
    assert!(!long.is_finished(), "the pending control was answered");
    let request_id = f.frame(0).await["request_id"]
        .as_str()
        .expect("a request id")
        .to_owned();
    let answer = f.respond_to(&request_id, json!({})).await;
    assert_eq!(long.wait().await.unwrap().unwrap(), answer);
}

macro_rules! written_requires_callback_and_drain {
    ($($name:ident => $order:literal),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_wire_one_way_written_requires_callback_and_drain($order).await;
            }
        )*
    };
}

async fn claude_wire_one_way_written_requires_callback_and_drain(order: &str) {
    let f = WireDouble::new();
    let mut write = f.command(json!({ "type": "user" }));
    write.start();
    f.frame(0).await;
    if order == "callback-first" {
        f.release_callback().await;
    } else {
        f.release_drain();
    }
    assert!(!write.is_finished(), "written before the drain");
    if order == "callback-first" {
        f.release_drain();
    } else {
        f.release_callback().await;
    }
    assert_eq!(
        write.wait().await.unwrap().unwrap(),
        json!({ "kind": "written" })
    );
}

written_requires_callback_and_drain! {
    claude_wire_one_way_written_requires_the_callback_and_the_drain_callback_first =>
        "callback-first",
    claude_wire_one_way_written_requires_the_callback_and_the_drain_drain_first =>
        "drain-first",
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_correlation_admission_is_before_the_write_and_only_inflight_ids_are_reserved()
{
    let f = WireDouble::new();
    let mut first = f.command(control(Some("same")));
    first.start();
    // A duplicate in-flight id is rejected before the write.
    let mut duplicate = f.command(control(Some("same")));
    duplicate.start();
    assert_eq!(
        rejection(&mut duplicate).await,
        CoreErrorCode::HarnessRejected
    );
    // A supplied request id must be a string.
    for invalid in [json!(null), json!(3), json!({}), json!(false)] {
        let mut record = object(control(None));
        record.insert("request_id".into(), invalid);
        let mut command = f.command(Value::Object(record));
        command.start();
        assert_eq!(
            rejection(&mut command).await,
            CoreErrorCode::HarnessRejected
        );
    }
    // The request of a control request must be an object with a string subtype.
    let mut record = object(control(None));
    record.insert("request".into(), json!([]));
    let mut command = f.command(Value::Object(record));
    command.start();
    assert_eq!(
        rejection(&mut command).await,
        CoreErrorCode::HarnessRejected
    );
    // The flat Pi compact shape is rejected before the write, never emulated.
    let mut command = f.command(json!({ "type": "compact" }));
    command.start();
    assert_eq!(
        rejection(&mut command).await,
        CoreErrorCode::HarnessRejected
    );
    // Only the first frame was written: the rejected commands wrote nothing.
    f.frame(0).await;
    f.release().await;
    assert_eq!(f.frames().len(), 1);
    // After the answer the id can be used again.
    let answer = f.respond_to("same", json!({})).await;
    assert_eq!(first.wait().await.unwrap().unwrap(), answer);
    let mut reused = f.command(control(Some("same")));
    reused.start();
    let reused_answer = f.respond_to("same", json!({})).await;
    assert_eq!(reused.wait().await.unwrap().unwrap(), reused_answer);
    // The pipe carries one frame at a time: the reused frame is released before the next one.
    f.release().await;
    // A generated id is a string of its own.
    let mut generated = f.command(control(None));
    generated.start();
    f.frame(2).await;
    let request_id = f.frame(2).await["request_id"]
        .as_str()
        .expect("a request id")
        .to_owned();
    assert_ne!(request_id, "same");
    let generated_answer = f.respond_to(&request_id, json!({})).await;
    assert_eq!(generated.wait().await.unwrap().unwrap(), generated_answer);
}

/// The TS case of a cyclic command object: `JSON.stringify` throws and the wire rejects before
/// the write. A `serde_json::Value` cannot be cyclic and the serializer accepts every value of
/// it, so no command reaches that branch in the Rust port.
#[tokio::test(flavor = "current_thread")]
#[ignore = "a JSON value cannot be cyclic and always serializes"]
async fn claude_wire_a_cyclic_value_is_rejected_before_the_write() {
    let f = WireDouble::new();
    let mut command = f.command(json!({ "type": "user" }));
    command.start();
    assert_eq!(
        rejection(&mut command).await,
        CoreErrorCode::HarnessRejected
    );
}

async fn claude_wire_a_loss_with_the_response_already_received(loss: &str, received: bool) {
    let f = WireDouble::new();
    let mut pending = f.command(control(None));
    pending.start();
    f.frame(0).await;
    let request_id = f.frame(0).await["request_id"]
        .as_str()
        .expect("a request id")
        .to_owned();
    let answer = if received {
        Some(f.respond_to(&request_id, json!({})).await)
    } else {
        None
    };
    let mut one_way = f.command(json!({ "type": "user" }));
    one_way.start();
    match loss {
        "write-error" => f.release_callback_error().await,
        "write-throw" => {
            f.stdin_throws();
            f.release().await;
        }
        "eof" => f.stdout_end(b"{truncated").await,
        "stdout-error" => f.stdout_error().await,
        // The TS double has no child, no stderr and no exit event of its own: the child's exit,
        // close and error and the explicit stop all break the channel the same way.
        _ => f.wire.fail(),
    }
    assert_eq!(pending.wait().await.unwrap(), answer);
    assert_eq!(rejection(&mut one_way).await, CoreErrorCode::HarnessUnknown);
    assert_eq!(f.losses(), 1);
    // A command on a broken channel is the loss of the expected response.
    let mut after = f.command(control(None));
    after.start();
    assert_eq!(after.wait().await.unwrap(), None);
}

macro_rules! loss_cases {
    ($($name:ident => $loss:literal, $received:literal),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_wire_a_loss_with_the_response_already_received($loss, $received).await;
            }
        )*
    };
}

loss_cases! {
    claude_wire_write_error_without_the_response => "write-error", false,
    claude_wire_write_error_with_the_response => "write-error", true,
    claude_wire_write_throw_without_the_response => "write-throw", false,
    claude_wire_write_throw_with_the_response => "write-throw", true,
    claude_wire_exit_without_the_response => "exit", false,
    claude_wire_exit_with_the_response => "exit", true,
    claude_wire_close_without_the_response => "close", false,
    claude_wire_close_with_the_response => "close", true,
    claude_wire_eof_without_the_response => "eof", false,
    claude_wire_eof_with_the_response => "eof", true,
    claude_wire_stdin_error_without_the_response => "stdin-error", false,
    claude_wire_stdin_error_with_the_response => "stdin-error", true,
    claude_wire_stdout_error_without_the_response => "stdout-error", false,
    claude_wire_stdout_error_with_the_response => "stdout-error", true,
    claude_wire_stderr_error_without_the_response => "stderr-error", false,
    claude_wire_stderr_error_with_the_response => "stderr-error", true,
    claude_wire_child_error_without_the_response => "child-error", false,
    claude_wire_child_error_with_the_response => "child-error", true,
    claude_wire_stop_without_the_response => "stop", false,
    claude_wire_stop_with_the_response => "stop", true,
}

async fn claude_wire_a_malformed_frame_loses_the_channel(malformed: &[u8]) {
    let f = WireDouble::new();
    let mut pending = f.command(control(None));
    pending.start();
    f.stdout_end(malformed).await;
    assert_eq!(pending.wait().await.unwrap(), None);
    assert_eq!(f.losses(), 1);
}

macro_rules! malformed_cases {
    ($($name:ident => $bytes:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_wire_a_malformed_frame_loses_the_channel($bytes).await;
            }
        )*
    };
}

malformed_cases! {
    claude_wire_malformed_not_json => b"not json\n",
    claude_wire_malformed_array => b"[]\n",
    claude_wire_malformed_null => b"null\n",
    claude_wire_malformed_empty_object => b"{}\n",
    claude_wire_malformed_non_string_type => b"{\"type\":1}\n",
    claude_wire_malformed_outer_request_id =>
        b"{\"type\":\"control_response\",\"request_id\":\"outer-not-nested\"}\n",
    claude_wire_malformed_non_string_nested_request_id =>
        b"{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":3}}\n",
    claude_wire_malformed_unknown_subtype =>
        b"{\"type\":\"control_response\",\"response\":{\"subtype\":\"unknown\",\"request_id\":\"r\"}}\n",
    claude_wire_malformed_non_string_control_request_id =>
        b"{\"type\":\"control_request\",\"request_id\":2,\"request\":{\"subtype\":\"can_use_tool\"}}\n",
    claude_wire_malformed_null_cancel_request_id =>
        b"{\"type\":\"control_cancel_request\",\"request_id\":null}\n",
    claude_wire_malformed_invalid_utf8 => &[0xff],
    claude_wire_malformed_truncated_utf8 => &[0xe2, 0x82],
    claude_wire_malformed_truncated_frame => b"{\"type\":\"result\"}",
    claude_wire_malformed_byte_order_mark => "\u{feff}{}\n".as_bytes(),
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_the_continuous_decoder_preserves_split_unicode_and_native_records() {
    let f = WireDouble::new();
    let record = json!({ "type": "result", "session_id": "not-local",
        "result": "🙂 Привет\u{2028}\u{2029}", "usage": { "all": 1 } });
    for ending in ["\n", "\r\n"] {
        for byte in format!("{record}{ending}").into_bytes() {
            f.stdout_write(&[byte]).await;
        }
    }
    assert_eq!(f.events(), vec![record.clone(), record]);
    // The private diagnostics of the TS double have no stderr here: nothing is lost.
    assert_eq!(f.losses(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_the_pending_is_registered_before_the_native_answer_even_if_the_write_fails_after()
 {
    let f = WireDouble::new();
    let mut pending = f.command(control(Some("sync")));
    pending.start();
    f.frame(0).await;
    let answer = json!({ "type": "control_response",
        "response": { "request_id": "sync", "subtype": "success", "future": [1] } });
    f.send(answer.clone()).await;
    let received = pending.wait().await.unwrap().unwrap();
    assert_eq!(received, answer);
    // The late private write failure changes nothing.
    f.release_callback_error().await;
    f.settle().await;
    assert_eq!(f.losses(), 1);
    assert_eq!(received, answer);
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_a_one_way_write_without_backpressure_still_waits_the_callback() {
    let f = WireDouble::new();
    f.stdin_without_backpressure();
    let mut result = f.command(json!({ "type": "user" }));
    result.start();
    f.frame(0).await;
    assert!(!result.is_finished(), "written before the callback");
    f.release_callback().await;
    let written = result.wait().await.unwrap().unwrap();
    assert_eq!(written, json!({ "kind": "written" }));
    // A later loss does not change the local outcome.
    f.wire.fail();
    assert_eq!(written, json!({ "kind": "written" }));
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_a_synchronous_callback_cannot_bypass_the_drain() {
    let f = WireDouble::new();
    f.stdin_with_synchronous_callback();
    let mut result = f.command(json!({ "type": "user" }));
    result.start();
    f.frame(0).await;
    assert!(!result.is_finished(), "written before the drain");
    f.release_drain();
    assert_eq!(
        result.wait().await.unwrap().unwrap(),
        json!({ "kind": "written" })
    );
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_an_unrelated_reply_claims_nothing_and_many_pending_share_the_writer() {
    let f = WireDouble::new();
    let mut results: Vec<Command> = (0..24)
        .map(|index| {
            let request_id = format!("native-{index}");
            f.command(control(Some(&request_id)))
        })
        .collect();
    for result in &mut results {
        result.start();
    }
    f.send(json!({ "type": "control_response",
        "response": { "subtype": "success", "request_id": "unrelated", "response": {} } }))
        .await;
    assert!(
        !results[0].is_finished(),
        "an unrelated reply claimed a request"
    );
    // The TS shared one `drain` listener; the Rust wire has one writer for all of them.
    let mut answers = Vec::new();
    for index in (0..24).rev() {
        answers.push(f.respond_to(&format!("native-{index}"), json!({})).await);
    }
    answers.reverse();
    for (result, answer) in results.iter_mut().zip(answers) {
        assert_eq!(result.wait().await.unwrap().unwrap(), answer);
    }
    assert_eq!(f.events(), Vec::<Value>::new());
    assert_eq!(f.losses(), 0);
}

async fn claude_wire_a_full_answer_before_an_invalid_utf8_survives_every_chunk_partition(
    subtype: &str,
    ending: &str,
) {
    let mut response = Map::new();
    response.insert("request_id".into(), json!("controlled-id"));
    response.insert(
        "subtype".into(),
        json!(if subtype == "success" {
            "success"
        } else {
            "error"
        }),
    );
    if subtype == "success" {
        response.insert(
            "response".into(),
            json!({ "complete": true, "text": "🙂 Привет\u{2028}\u{2029}" }),
        );
    } else {
        response.insert("error".into(), json!(format!("{subtype}: native 拒否🙂")));
        response.insert("usage".into(), json!({ "input_tokens": 3 }));
    }
    response.insert("future".into(), json!({ "nested": [1, false] }));
    let native = json!({ "type": "control_response", "response": Value::Object(response),
        "metadata": { "preserve": [1, false] } });
    let mut bytes = format!("{native}{ending}").into_bytes();
    bytes.push(0xff);
    for chunks in chunk_partitions(&bytes) {
        let f = WireDouble::new();
        let mut pending = f.command(control(Some("controlled-id")));
        pending.start();
        for chunk in chunks {
            f.stdout_write(&chunk).await;
        }
        // The invalid suffix needs no LF or EOF to fail.
        assert!(f.wire.broken());
        assert_eq!(f.losses(), 1);
        let answer = pending.wait().await.unwrap().unwrap();
        assert_eq!(answer, native);
        // The later private write failure changes nothing.
        f.release_callback_error().await;
        f.release_drain();
        assert_eq!(answer, native);
    }
}

macro_rules! partition_cases {
    ($($name:ident => $subtype:literal, $ending:literal),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_wire_a_full_answer_before_an_invalid_utf8_survives_every_chunk_partition(
                    $subtype, $ending,
                )
                .await;
            }
        )*
    };
}

partition_cases! {
    claude_wire_a_success_before_an_invalid_utf8_survives_every_partition =>
        "success", "\n",
    claude_wire_a_success_before_an_invalid_utf8_survives_every_partition_crlf =>
        "success", "\r\n",
    claude_wire_an_error_before_an_invalid_utf8_survives_every_partition =>
        "error", "\n",
    claude_wire_an_error_before_an_invalid_utf8_survives_every_partition_crlf =>
        "error", "\r\n",
    claude_wire_an_initialize_error_before_an_invalid_utf8_survives_every_partition =>
        "initialize-error", "\n",
    claude_wire_an_initialize_error_before_an_invalid_utf8_survives_every_partition_crlf =>
        "initialize-error", "\r\n",
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_the_display_prefix_frames_precede_the_fatal_utf8_under_every_partition() {
    let records = vec![
        json!({ "type": "result", "session_id": "native-not-local", "is_error": true,
            "errors": ["native 🙂 error"], "usage": { "all": 3 }, "future": [1] }),
        json!({ "type": "control_request", "request_id": "native-permission", "request": {
            "subtype": "can_use_tool", "tool_use_id": "native-tool",
            "input": { "paths": ["🙂", "two"] },
            "permission_suggestions": [{ "future": true }] } }),
        json!({ "type": "control_cancel_request", "request_id": "native-permission",
            "future": { "all": true } }),
        json!({ "type": "stream_event", "parent_tool_use_id": null, "event": {
            "type": "content_block_delta", "index": 0,
            "delta": { "type": "text_delta", "text": "actual 🙂 Привет" } } }),
        json!({ "type": "assistant", "message": { "content": [{ "type": "tool_use",
            "id": "native-tool", "name": "Read", "input": { "path": "🙂" } }] } }),
        json!({ "type": "user", "message": { "content": [{ "type": "tool_result",
            "tool_use_id": "native-tool", "content": "native output", "is_error": false }] } }),
    ];
    let after = json!({ "type": "result", "result": "MUST NOT be delivered after corruption" });
    let mut bytes = Vec::new();
    for record in &records {
        bytes.extend_from_slice(format!("{record}\r\n").as_bytes());
    }
    bytes.extend_from_slice(b"{\"type\":\"result\",\"result\":\"");
    bytes.push(0xff);
    bytes.extend_from_slice(b"\"}\n");
    bytes.extend_from_slice(format!("{after}\n").as_bytes());
    for chunks in chunk_partitions(&bytes) {
        let f = WireDouble::new();
        for chunk in chunks {
            f.stdout_write(&chunk).await;
        }
        assert_eq!(f.events(), records);
        assert_eq!(f.losses(), 1);
        f.send(after.clone()).await;
        assert_eq!(f.events(), records);
    }
}

async fn claude_wire_multiple_replies_survive_the_first_malformed_frame(malformed: &[u8]) {
    let f = WireDouble::new();
    let mut a = f.command(control(Some("a")));
    let mut b = f.command(control(Some("b")));
    let mut missing = f.command(control(Some("missing")));
    let mut write = f.command(json!({ "type": "user" }));
    a.start();
    b.start();
    missing.start();
    write.start();
    let native_a = json!({ "type": "control_response", "response": { "request_id": "a",
        "subtype": "success", "response": { "complete": true } }, "future": [1] });
    let native_b = json!({ "type": "control_response", "response": { "request_id": "b",
        "subtype": "error", "error": "native refusal 🙂" }, "metadata": { "all": true } });
    let record = json!({ "type": "result", "is_error": false, "usage": { "input_tokens": 3 } });
    let too_late = json!({ "type": "control_response", "response": { "request_id": "missing",
        "subtype": "success", "response": {} } });
    let mut bytes = Vec::new();
    for record in [&native_a, &native_b, &record] {
        bytes.extend_from_slice(format!("{record}\n").as_bytes());
    }
    bytes.extend_from_slice(malformed);
    bytes.extend_from_slice(
        format!("{too_late}\n{{\"type\":\"result\",\"late\":true}}\n").as_bytes(),
    );
    f.stdout_write(&bytes).await;
    assert_eq!(a.wait().await.unwrap().unwrap(), native_a);
    assert_eq!(b.wait().await.unwrap().unwrap(), native_b);
    assert_eq!(missing.wait().await.unwrap(), None);
    assert_eq!(rejection(&mut write).await, CoreErrorCode::HarnessUnknown);
    assert_eq!(f.events(), vec![record]);
    assert_eq!(f.losses(), 1);
}

macro_rules! malformed_reply_cases {
    ($($name:ident => $bytes:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                claude_wire_multiple_replies_survive_the_first_malformed_frame($bytes).await;
            }
        )*
    };
}

malformed_reply_cases! {
    claude_wire_multiple_replies_survive_a_malformed_frame =>
        b"not json\n".as_slice(),
    claude_wire_multiple_replies_survive_a_non_string_type =>
        b"{\"type\":3}\n".as_slice(),
    claude_wire_multiple_replies_survive_an_invalid_utf8_frame =>
        [0xff, 0x0a].as_slice(),
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_a_complete_prefix_is_delivered_and_a_truncated_frame_stays_unknown_at_eof() {
    let f = WireDouble::new();
    let mut pending = f.command(control(None));
    pending.start();
    let record = json!({ "type": "result", "result": "complete 🙂" });
    let mut bytes = format!("{record}\n{{\"type\":\"result\",\"result\":\"").into_bytes();
    bytes.extend_from_slice(&[0xe2, 0x82]);
    f.stdout_write(&bytes).await;
    assert_eq!(f.events(), vec![record.clone()]);
    assert!(!f.wire.broken());
    f.stdout_end(b"").await;
    assert_eq!(pending.wait().await.unwrap(), None);
    assert_eq!(f.losses(), 1);
    assert_eq!(f.events(), vec![record]);
}

#[tokio::test(flavor = "current_thread")]
async fn claude_wire_an_invalid_utf8_in_an_unfinished_frame_fails_promptly() {
    let f = WireDouble::new();
    let mut pending = f.command(control(None));
    pending.start();
    f.stdout_write(b"{\"type\":\"result\",\"result\":\"").await;
    f.stdout_write(&[0xff]).await;
    assert!(f.wire.broken());
    assert_eq!(f.losses(), 1);
    assert_eq!(pending.wait().await.unwrap(), None);
    assert_eq!(f.events(), Vec::<Value>::new());
}
