//! test/pi-process.test.ts, over the real fake child instead of the TS mock: a signal that was
//! sent, a closed stdin or an elapsed deadline are not proof; only the observed exit is.

use std::sync::Arc;
use std::time::Duration;

use llm_sessiond_core::PortOutcome;
use llm_sessiond_pi::process::{PiLaunch, PiProcess, launch_pi};
use tokio::io::AsyncBufReadExt;

const FAKE_PI: &str = env!("CARGO_BIN_EXE_fake-pi");

#[derive(Clone, Copy)]
enum Observation {
    /// Node reports `exit` and `close`; tokio has the one observed exit, so both TS cases run
    /// the same steps and are kept for the scenario map.
    Exit,
    Close,
    /// The fake outlives stdin EOF and SIGTERM: nothing observes an exit before the deadline.
    None,
}

async fn kill_return_and_eof_are_not_proof_an_observed_exit_is(observation: Observation) {
    let prefix_args = match observation {
        Observation::None => vec!["--fixture-ignore-term".to_owned()],
        Observation::Exit | Observation::Close => Vec::new(),
    };
    let process = launch_pi(&PiLaunch {
        executable: Some(FAKE_PI.into()),
        prefix_args,
        ..Default::default()
    })
    .unwrap();
    let PiProcess {
        stdin,
        exit,
        stdout,
        stderr,
    } = process;
    drop(stderr);
    if let Observation::None = observation {
        // A SIGTERM sent before the fake registered its handler would still kill it.
        let mut line = String::new();
        tokio::io::BufReader::new(stdout)
            .read_line(&mut line)
            .await
            .unwrap();
        assert!(line.contains("fixture-term-ignored"), "{line}");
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

/// The generated cases of the TS loop: one test per observation.
macro_rules! observation_cases {
    ($($name:ident => $observation:expr),* $(,)?) => {
        $(
            #[tokio::test(flavor = "current_thread")]
            async fn $name() {
                kill_return_and_eof_are_not_proof_an_observed_exit_is($observation).await;
            }
        )*
    };
}

observation_cases! {
    pi_process_kill_return_and_eof_are_not_proof_observed_exit_is => Observation::Exit,
    pi_process_kill_return_and_eof_are_not_proof_observed_close_is => Observation::Close,
    pi_process_kill_return_and_eof_are_not_proof_no_observation_is_unknown => Observation::None,
}

/// A child that is gone before anyone subscribed stays observable: the exit is a fact of the
/// process, not a message that needs a listener.
#[tokio::test(flavor = "current_thread")]
async fn pi_process_early_child_exit_is_observable_without_a_prior_subscriber() {
    let process = launch_pi(&PiLaunch {
        executable: Some(FAKE_PI.into()),
        prefix_args: vec!["--fixture-immediate-exit".to_owned()],
        ..Default::default()
    })
    .unwrap();
    let PiProcess {
        stdin,
        exit,
        stdout,
        stderr,
    } = process;
    drop((stdin, stdout, stderr));
    // No subscriber: `exited` reads the stored value, it never becomes a receiver.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !exit.exited() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the early exit was never observed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        exit.stop(Duration::from_millis(1000)).await,
        PortOutcome::Confirmed
    );
    // A later observer sees the same fact without waiting for a new event.
    exit.observed().await;
}
