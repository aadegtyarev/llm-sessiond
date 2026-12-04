//! test/pi-wire.test.ts.

mod common;

use std::time::Duration;

use common::{WireDouble, object};
use serde_json::{Value, json};

fn merged(base: Value, extra: Value) -> Value {
    let mut merged = object(base);
    merged.extend(object(extra));
    Value::Object(merged)
}

#[tokio::test(flavor = "current_thread")]
async fn pi_wire_response_still_waits_for_local_callback_and_backpressure() {
    let f = WireDouble::new();
    let result = f.command("prompt", json!({ "message": "text" }));
    let native = json!({ "data": { "disposition": "started", "optional": { "usage": 7 } },
        "metadata": ["opaque"] });
    f.respond(native.clone()).await;
    f.settle().await;
    assert!(!result.is_finished(), "returned");
    f.release().await;
    assert_eq!(
        result.await.unwrap(),
        Some(merged(
            json!({ "type": "response", "id": f.frame_id(0), "command": "prompt", "success": true }),
            native
        ))
    );
    assert_eq!(f.losses(), 0);
}

async fn pi_wire_uncertainty(kind: &str) {
    let f = WireDouble::new();
    if kind == "write-throw" {
        f.stdin_throws();
    }
    let result = f.command("prompt", json!({}));
    f.settle().await;
    match kind {
        "write-error" => f.release_error().await,
        // TS emits `error` on an idle stdin; a tokio pipe reports it on the write in flight.
        "stdin-error" => f.stdin_error().await,
        // The child's `exit`, `close` and `error` listeners all call this same `fail`.
        "exit" | "close" | "child-error" => f.wire.fail(),
        "wrong-command" => f.respond(json!({ "command": "other" })).await,
        "eof" => f.stdout_end(b"{truncated").await,
        "malformed" => f.stdout_write(b"[]\n").await,
        "stdout-error" => f.stdout_error().await,
        _ => {}
    }
    assert_eq!(result.await.unwrap(), None);
    assert_eq!(f.losses(), 1);
}

macro_rules! uncertainty_cases {
    ($($name:ident => $kind:literal),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                pi_wire_uncertainty($kind).await;
            }
        )*
    };
}

uncertainty_cases! {
    pi_wire_uncertainty_write_error => "write-error",
    pi_wire_uncertainty_write_throw => "write-throw",
    pi_wire_uncertainty_exit => "exit",
    pi_wire_uncertainty_close => "close",
    pi_wire_uncertainty_eof => "eof",
    pi_wire_uncertainty_malformed => "malformed",
    pi_wire_uncertainty_wrong_command => "wrong-command",
    pi_wire_uncertainty_stdin_error => "stdin-error",
    pi_wire_uncertainty_stdout_error => "stdout-error",
    pi_wire_uncertainty_child_error => "child-error",
}

#[tokio::test(flavor = "current_thread")]
async fn pi_wire_an_already_received_whole_native_response_survives_loss_before_local_drain() {
    let f = WireDouble::new();
    let command = f.command("compact", json!({}));
    let native = json!({ "success": false, "error": "native refusal",
        "optionalMetadata": { "all": [1] } });
    f.respond(native.clone()).await;
    f.wire.fail(); // child.emit('exit', 0)
    assert_eq!(
        command.await.unwrap(),
        Some(merged(
            json!({ "type": "response", "id": f.frame_id(0), "command": "compact" }),
            native
        ))
    );
    assert_eq!(f.losses(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn pi_wire_late_duplicate_response_a_never_resolves_command_b() {
    let f = WireDouble::new();
    let a = f.command("prompt", json!({}));
    f.respond(json!({})).await;
    f.release().await;
    a.await.unwrap();
    let b = f.command("get_state", json!({}));
    f.frame(1).await; // B's write arrived; its callback is still held
    assert_ne!(f.frame_id(0), f.frame_id(1));
    f.respond_at(json!({}), 0).await;
    f.settle().await;
    assert!(!b.is_finished(), "bReturned");
    f.respond(json!({})).await;
    f.release().await;
    assert_eq!(b.await.unwrap().unwrap()["command"], "get_state");
}

#[tokio::test(flavor = "current_thread")]
async fn pi_wire_preserves_utf8_and_unicode_separators_across_byte_fragmentation() {
    let f = WireDouble::new();
    let event = json!({ "type": "message_update", "assistantMessageEvent": {
        "type": "text_delta", "delta": "🙂 Привет\u{2028}\u{2029}",
    } });
    for ending in ["\n", "\r\n"] {
        let bytes = format!("{event}{ending}").into_bytes();
        for byte in bytes {
            f.stdout_write(&[byte]).await;
        }
    }
    assert_eq!(f.events(), [event.clone(), event]);
}

#[tokio::test(flavor = "current_thread")]
async fn pi_wire_correlates_reverse_responses_and_events_do_not_complete_rpcs() {
    let f = WireDouble::new();
    let first = f.command("compact", json!({ "customInstructions": "all fields" }));
    f.release().await;
    let second = f.command("abort", json!({}));
    f.release().await;
    assert_ne!(f.frame_id(0), f.frame_id(1));
    for kind in [
        "agent_start",
        "tool_execution_end",
        "agent_end",
        "agent_settled",
    ] {
        f.stdout_write(format!("{{\"type\":\"{kind}\"}}\n").as_bytes())
            .await;
    }
    f.respond_at(
        json!({ "success": false, "error": "native refusal", "optional": { "busy": true } }),
        1,
    )
    .await;
    assert_eq!(
        second.await.unwrap(),
        Some(
            json!({ "type": "response", "id": f.frame_id(1), "command": "abort",
            "success": false, "error": "native refusal", "optional": { "busy": true } })
        )
    );
    assert!(!first.is_finished(), "firstDone");
    f.respond_at(
        json!({ "data": { "summary": "whole", "tokensBefore": 150000, "estimatedTokensAfter": 42,
            "details": [1] } }),
        0,
    )
    .await;
    assert_eq!(
        first.await.unwrap().unwrap()["data"],
        json!({ "summary": "whole", "tokensBefore": 150000, "estimatedTokensAfter": 42,
            "details": [1] })
    );
    assert_eq!(f.losses(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn pi_wire_many_pending_writes_share_the_stream_and_correlate_all_responses_in_reverse() {
    let f = WireDouble::new();
    let pending: Vec<_> = (0..24)
        .map(|index| f.command("prompt", json!({ "index": index })))
        .collect();
    for _ in 0..pending.len() {
        f.release().await;
    }
    assert_eq!(f.frames().len(), 24);
    // TS: one shared `drain` listener. A tokio writer has no listeners: the frames above all went
    // through the wire's one stdin writer.
    for index in (0..24).rev() {
        f.respond_at(json!({ "data": { "index": index } }), index)
            .await;
    }
    let mut data = Vec::new();
    for command in pending {
        data.push(command.await.unwrap().unwrap()["data"].clone());
    }
    let expected: Vec<Value> = (0..24).map(|index| json!({ "index": index })).collect();
    assert_eq!(data, expected);
    assert_eq!(f.losses(), 0);
}

async fn pi_wire_malformed_response_envelope_fails_pending_channel(invalid: Value) {
    let f = WireDouble::new();
    let request = f.command("prompt", json!({}));
    f.stdout_write(format!("{invalid}\n").as_bytes()).await;
    assert_eq!(request.await.unwrap(), None);
    assert_eq!(f.losses(), 1);
}

macro_rules! malformed_envelope_cases {
    ($($name:ident => $invalid:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                pi_wire_malformed_response_envelope_fails_pending_channel($invalid).await;
            }
        )*
    };
}

malformed_envelope_cases! {
    pi_wire_malformed_envelope_non_string_id =>
        json!({ "type": "response", "id": 2, "command": "prompt", "success": true }),
    pi_wire_malformed_envelope_non_string_command =>
        json!({ "type": "response", "id": "r", "command": 2, "success": true }),
    pi_wire_malformed_envelope_non_boolean_success =>
        json!({ "type": "response", "id": "r", "command": "prompt", "success": "true" }),
    pi_wire_malformed_envelope_non_string_type => json!({ "type": 2 }),
    pi_wire_malformed_envelope_array => json!([]),
    pi_wire_malformed_envelope_null => json!(null),
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn pi_wire_waiting_beyond_former_deadline_neither_breaks_nor_blocks_abort_or_ui_writes() {
    let f = WireDouble::new();
    let compact = f.command("compact", json!({}));
    f.release().await;
    tokio::time::advance(Duration::from_secs(60)).await;
    f.settle().await;
    assert!(!compact.is_finished(), "done");
    assert!(!f.wire.broken());
    let abort = f.command("abort", json!({}));
    f.release().await;
    f.respond(json!({})).await;
    abort.await.unwrap();
    let reply = f.write(json!({ "type": "extension_ui_response", "id": "q", "value": "answer" }));
    f.release().await;
    assert_eq!(
        reply.await.unwrap(),
        llm_sessiond_core::ReplyOutcome::Written
    );
    assert!(!compact.is_finished(), "done");
    assert_eq!(f.frames().len(), 3);
    f.respond_at(json!({ "data": { "summary": "delayed" } }), 0)
        .await;
    assert_eq!(
        compact.await.unwrap().unwrap()["data"],
        json!({ "summary": "delayed" })
    );
}

async fn pi_wire_invalid_or_truncated_utf8_stream_cannot_establish_readiness(bytes: &[u8]) {
    let f = WireDouble::new();
    let command = f.command("get_state", json!({}));
    f.stdout_end(bytes).await;
    assert_eq!(command.await.unwrap(), None);
}

macro_rules! invalid_utf8_cases {
    ($($name:ident => $bytes:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                pi_wire_invalid_or_truncated_utf8_stream_cannot_establish_readiness($bytes).await;
            }
        )*
    };
}

invalid_utf8_cases! {
    pi_wire_invalid_utf8_cut_sequence => &[0xe2, 0x82],
    pi_wire_invalid_utf8_invalid_byte => &[0xff],
    pi_wire_invalid_utf8_byte_order_mark_is_kept => "\u{feff}{}\n".as_bytes(),
}
