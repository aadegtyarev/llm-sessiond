//! test/claude-process.test.ts, over the real fake child instead of the TS mock: a signal that was
//! sent, a closed stdin or an elapsed deadline are not proof; only the observed exit is.

use std::sync::Arc;
use std::time::Duration;

use llm_sessiond_claude_code::process::{ClaudeLaunch, ClaudeProcess, launch_claude};
use llm_sessiond_core::PortOutcome;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

const FAKE_CLAUDE: &str = env!("CARGO_BIN_EXE_fake-claude-code");

#[derive(Clone, Copy)]
enum Observation {
    /// Node reports `exit` and `close`; tokio has the one observed exit, so both TS cases run
    /// the same steps and are kept for the scenario map.
    Exit,
    Close,
    /// The fake outlives stdin EOF and SIGTERM: nothing observes an exit before the deadline.
    None,
}

async fn owned_cleanup_needs_an_observed_fact(observation: Observation) {
    let prefix_args = match observation {
        Observation::None => vec!["ignore-term".to_owned()],
        Observation::Exit | Observation::Close => Vec::new(),
    };
    let process = launch_claude(&ClaudeLaunch {
        executable: Some(FAKE_CLAUDE.into()),
        prefix_args,
        ..Default::default()
    })
    .unwrap();
    let ClaudeProcess {
        stdin,
        exit,
        stdout,
        stderr,
    } = process;
    // `child.stderr.resume()`: the fake prints private diagnostics, and a closed pipe would make
    // it panic on that write.
    tokio::spawn(async move {
        let mut stderr = stderr;
        let mut sink = [0u8; 1024];
        while matches!(stderr.read(&mut sink).await, Ok(read) if read > 0) {}
    });
    let mut stdin = stdin;
    if let Observation::None = observation {
        // A SIGTERM sent before the fake registered its handler would still kill it: the answer to
        // an initialize request proves the handler is in place.
        let mut reader = tokio::io::BufReader::new(stdout);
        let request = json!({ "type": "control_request", "request_id": "ready",
            "request": { "subtype": "initialize", "hooks": null } });
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        stdin.flush().await.unwrap();
        let mut line = String::new();
        loop {
            line.clear();
            assert!(
                reader.read_line(&mut line).await.unwrap() > 0,
                "the fake exited before its initialize answer"
            );
            if line.contains("\"control_response\"") {
                break;
            }
        }
    } else {
        // The fake writes nothing here.
        drop(stdout);
    }
    // TS emits an unrelated `end` event and checks that the stop is still pending, and counts
    // the mock's `stdin.end()` and `kill()` calls: a real child has neither events nor counters.
    let stopped = tokio::spawn({
        let exit = Arc::clone(&exit);
        async move {
            // stdin ends before the signal, as the TS `child.stdin.end()` does.
            drop(stdin);
            exit.stop(Duration::from_millis(1000)).await
        }
    });
    tokio::task::yield_now().await;
    if let Observation::None = observation {
        assert!(!stopped.is_finished(), "done");
    }
    assert_eq!(
        stopped.await.unwrap(),
        match observation {
            Observation::None => PortOutcome::Unknown,
            Observation::Exit | Observation::Close => PortOutcome::Confirmed,
        }
    );
    // TS emits `exit` by hand; the fake exits by itself within its two seconds.
    exit.observed().await;
    assert_eq!(
        exit.stop(Duration::from_millis(1000)).await,
        PortOutcome::Confirmed
    );
}

/// The generated cases of the TS loop: one test per observation. The TS `throw` and `end-throw`
/// observations are mock-only: neither a real signal nor dropping a real pipe can throw here.
macro_rules! observation_cases {
    ($($name:ident => $observation:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                owned_cleanup_needs_an_observed_fact($observation).await;
            }
        )*
    };
}

observation_cases! {
    claude_process_owned_cleanup_needs_an_observed_exit => Observation::Exit,
    claude_process_owned_cleanup_needs_an_observed_close => Observation::Close,
    claude_process_owned_cleanup_without_an_observation_is_unknown => Observation::None,
}
