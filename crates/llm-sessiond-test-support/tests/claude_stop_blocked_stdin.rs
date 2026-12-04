//! A stop never waits for a write that is blocked on a full stdin pipe: the signal goes out at
//! once and the deadline keeps its meaning. The fake stops reading stdin after its initialize
//! answer, so the frame of the record below stays in the pipe.

use std::sync::Arc;
use std::time::Duration;

use llm_sessiond_claude_code::{ClaudeLaunch, create_claude_harness};
use llm_sessiond_core::{CoreErrorCode, HarnessEmitter, HarnessEvent, PortOutcome};
use llm_sessiond_test_support::command;
use serde_json::json;

const FAKE_CLAUDE: &str = env!("CARGO_BIN_EXE_fake-claude-code");

fn noop_emitter() -> HarnessEmitter {
    Arc::new(|_event: HarnessEvent| {})
}

/// One one-way user record far beyond the 64 KiB pipe buffer of the child.
fn huge_record() -> serde_json::Value {
    json!({ "type": "user", "message": { "role": "user", "content": "x".repeat(1024 * 1024) } })
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn claude_stop_signals_the_child_while_a_write_is_blocked_on_a_full_stdin_pipe() {
    let port = create_claude_harness(ClaudeLaunch {
        executable: Some(FAKE_CLAUDE.into()),
        prefix_args: vec!["--fixture-deaf-after-ready".into()],
        stop_deadline_ms: Some(1000.0),
        ..Default::default()
    })
    .expect("a valid launch");
    assert_eq!(
        port.start("local".to_owned(), noop_emitter())
            .await
            .unwrap(),
        PortOutcome::Confirmed
    );
    let pending = tokio::spawn({
        let port = Arc::clone(&port);
        async move { port.command("local", command(huge_record())).await }
    });
    // The fake reads nothing from here on: the write fills the pipe and stays pending.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!pending.is_finished(), "the write was not blocked");

    let stopped = tokio::time::timeout(Duration::from_millis(3000), port.stop("local"))
        .await
        .expect("stop must not wait for the blocked write")
        .unwrap();
    // The observed exit of the fake: no child is left behind.
    assert_eq!(stopped, PortOutcome::Confirmed);

    // The blocked write ends with the channel of the child that is gone.
    let record = tokio::time::timeout(Duration::from_millis(3000), pending)
        .await
        .expect("the blocked write must end with the channel")
        .unwrap();
    assert_eq!(
        record.unwrap_err().code,
        CoreErrorCode::HarnessUnknown,
        "the one-way record of a lost channel"
    );
}
