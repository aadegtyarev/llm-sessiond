//! test/pi-reply-wire.test.ts.

mod common;

use common::WireDouble;
use llm_sessiond_core::ReplyOutcome;
use serde_json::json;

fn record() -> serde_json::Value {
    json!({ "type": "extension_ui_response", "id": "fixture", "confirmed": true })
}

#[tokio::test(flavor = "current_thread")]
async fn pi_reply_wire_local_callback_and_backpressure_succeed_without_any_ack() {
    let host = WireDouble::new();
    let reply = host.write(record());
    host.settle().await;
    assert!(!reply.is_finished(), "resolved");
    assert_eq!(host.frames(), [common::object(record())]);
    host.release().await;
    assert_eq!(reply.await.unwrap(), ReplyOutcome::Written);
    assert_eq!(host.losses(), 0);
}

async fn pi_reply_wire_fault_yields_unknown_never_consumed(fault: &str) {
    let host = WireDouble::new();
    let reply = host.write(record());
    host.settle().await;
    match fault {
        "callback" => host.release_error().await,
        // TS emits `error` on an idle stdin; a tokio pipe reports it on the write in flight.
        "stdin" => host.stdin_error().await,
        "stdout" => host.stdout_end(b"").await,
        // The child's `exit` and `close` listeners all call this same `fail`.
        "exit" | "close" => host.wire.fail(),
        "stop" => host.wire.fail(),
        _ => {}
    }
    assert_eq!(reply.await.unwrap(), ReplyOutcome::Unknown);
    assert_eq!(host.write(record()).await.unwrap(), ReplyOutcome::Unknown);
    assert_eq!(host.frames().len(), 1);
}

macro_rules! fault_cases {
    ($($name:ident => $fault:literal),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                pi_reply_wire_fault_yields_unknown_never_consumed($fault).await;
            }
        )*
    };
}

fault_cases! {
    pi_reply_wire_callback_fault_yields_unknown => "callback",
    pi_reply_wire_stdin_fault_yields_unknown => "stdin",
    pi_reply_wire_stdout_fault_yields_unknown => "stdout",
    pi_reply_wire_exit_fault_yields_unknown => "exit",
    pi_reply_wire_close_fault_yields_unknown => "close",
    pi_reply_wire_stop_fault_yields_unknown => "stop",
}
