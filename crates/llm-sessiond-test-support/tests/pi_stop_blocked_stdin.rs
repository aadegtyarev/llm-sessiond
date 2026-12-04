//! A stop never waits for a write that is blocked on a full stdin pipe: the signal goes out at
//! once and the deadline keeps its meaning. The fake stops reading stdin after its readiness
//! answer, so the frame of the command below stays in the pipe.
//!
//! This is a behaviour and no-leak check, not a regression guard: Pi fails the wire before it
//! closes stdin, which releases the blocked write by itself. The Claude twin
//! (`claude_stop_blocked_stdin.rs`) does discriminate.

use std::sync::Arc;
use std::time::Duration;

use llm_sessiond_core::{HarnessEmitter, HarnessEvent, PortOutcome};
use llm_sessiond_pi::{PiLaunch, create_pi_harness};
use llm_sessiond_test_support::command;
use serde_json::json;

const FAKE_PI: &str = env!("CARGO_BIN_EXE_fake-pi");

fn noop_emitter() -> HarnessEmitter {
    Arc::new(|_event: HarnessEvent| {})
}

/// One frame far beyond the 64 KiB pipe buffer of the child.
fn huge_command() -> serde_json::Value {
    json!({ "type": "prompt", "text": "x".repeat(1024 * 1024) })
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn pi_stop_signals_the_child_while_a_write_is_blocked_on_a_full_stdin_pipe() {
    let port = create_pi_harness(PiLaunch {
        executable: Some(FAKE_PI.into()),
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
        async move { port.command("local", command(huge_command())).await }
    });
    // The fake reads nothing from here on: the write fills the pipe and stays pending.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!pending.is_finished(), "the write was not blocked");

    let stopped = tokio::time::timeout(Duration::from_millis(3000), port.stop("local"))
        .await
        .expect("stop must not wait for the blocked write")
        .unwrap();
    assert_eq!(stopped, PortOutcome::Confirmed);

    // The blocked write ends with the child: nothing is left holding the pipe.
    let command = tokio::time::timeout(Duration::from_millis(3000), pending)
        .await
        .expect("the blocked write must end with the child")
        .unwrap()
        .unwrap();
    assert_eq!(command, None);
}
