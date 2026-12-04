//! `test/api-config.test.ts` at process level: the `daemon` composition root and the dispatch of
//! the binary. These cases were moved out of `crates/llm-sessiond-api/tests/api_config.rs`, which
//! cannot see the binary of another crate.

use std::process::{Output, Stdio};

use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// 43 characters of `[A-Za-z0-9_-]`: the shape of `base64url(randomBytes(32))` of the TS test.
const TOKEN: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJ_KL-MNO";

/// One run of the binary with the given argv and stdin, its output and its exit code.
async fn binary(argv: &[&str], config: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_llm-sessiond"))
        .args(argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary starts");
    // The child may exit before it reads all of its stdin; that EPIPE is not what is under test.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(config).await;
        let _ = stdin.flush().await;
        drop(stdin);
    }
    child.wait_with_output().await.expect("the binary exits")
}

fn assert_startup_failure(output: &Output) {
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"");
    assert_eq!(output.stderr, b"daemon startup failed\n");
}

fn assert_invalid_input(output: &Output) {
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stdout, b"");
    assert_eq!(output.stderr, b"invalid CLI input\n");
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_cli_rejects_argv_without_logging_config_or_credential() {
    assert_startup_failure(&binary(&["daemon", "--unsupported"], TOKEN.as_bytes()).await);
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_cli_rejects_bad_json_without_logging_config_or_credential() {
    // The bare token is the non-JSON stdin of the TS test.
    assert_startup_failure(&binary(&["daemon"], TOKEN.as_bytes()).await);
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_cli_rejects_oversize_without_logging_config_or_credential() {
    let config = format!("{TOKEN}{}", "x".repeat(65_536));
    assert_startup_failure(&binary(&["daemon"], config.as_bytes()).await);
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_cli_rejects_invalid_utf8_without_logging_config_or_credential() {
    assert_startup_failure(&binary(&["daemon"], &[0xff]).await);
}

#[tokio::test(flavor = "current_thread")]
async fn daemon_cli_rejects_an_unknown_harness_id_before_any_effect() {
    let config = json!({
        "token": TOKEN,
        "port": 0,
        "harnesses": { "unknown / id": { "executable": "never-execute" } }
    });
    assert_startup_failure(&binary(&["daemon"], config.to_string().as_bytes()).await);
}

#[tokio::test(flavor = "current_thread")]
async fn dispatch_requires_exactly_daemon_or_client() {
    for argv in [
        vec![],
        vec!["help"],
        vec!["--help"],
        vec!["daemon-x"],
        vec!["Client"],
    ] {
        assert_invalid_input(&binary(&argv, b"").await);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn client_without_arguments_is_invalid_input() {
    assert_invalid_input(&binary(&["client"], b"").await);
}

/// `daemon` on an ephemeral port: the listening line, then the shutdown line on a signal.
#[cfg(unix)]
mod signals {
    use std::process::{ExitStatus, Stdio};

    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::process::{Child, Command};

    use super::TOKEN;

    /// The stderr of a long-lived daemon is drained so that the child never blocks on it.
    fn drain_stderr(child: &mut Child) -> tokio::task::JoinHandle<Vec<u8>> {
        let mut stderr = child.stderr.take().expect("stderr is piped");
        tokio::spawn(async move {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes).await;
            bytes
        })
    }

    /// The daemon of an ephemeral port, signalled once it reported the port it listens on.
    async fn a_started_daemon_prints_listening_then_shutdown_on(signal: libc::c_int) {
        let config = json!({ "token": TOKEN, "port": 0 }).to_string();
        let mut child = Command::new(env!("CARGO_BIN_EXE_llm-sessiond"))
            .arg("daemon")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the binary starts");
        let mut stdin = child.stdin.take().expect("stdin is piped");
        stdin
            .write_all(config.as_bytes())
            .await
            .expect("the config is written");
        drop(stdin);
        let stderr = drain_stderr(&mut child);
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));

        let mut listening = String::new();
        stdout
            .read_line(&mut listening)
            .await
            .expect("the listening line");
        assert!(listening.ends_with('\n'));
        let reported: Value = serde_json::from_str(listening.trim_end()).expect("a JSON line");
        let port = reported["listening"]["port"]
            .as_u64()
            .expect("the actual port");
        assert!(port > 0, "port 0 is reported as the port it got");
        assert_eq!(reported["listening"]["host"], json!("127.0.0.1"));

        let pid = child.id().expect("a pid") as libc::pid_t;
        // SAFETY: the pid is the one of the child this test spawned.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);

        let mut shutdown = String::new();
        stdout
            .read_line(&mut shutdown)
            .await
            .expect("the shutdown line");
        assert_eq!(
            serde_json::from_str::<Value>(shutdown.trim_end()).expect("a JSON line"),
            json!({
                "shutdown": {
                    "stoppedSessionIds": [],
                    "uncertainSessionIds": [],
                    "failedSessionIds": []
                }
            })
        );

        let status: ExitStatus = child.wait().await.expect("the daemon exits");
        assert_eq!(status.code(), Some(0));
        assert!(stderr.await.expect("the stderr drain").is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_started_daemon_prints_listening_then_shutdown_on_sigterm_and_exits_0() {
        a_started_daemon_prints_listening_then_shutdown_on(libc::SIGTERM).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_started_daemon_prints_listening_then_shutdown_on_sigint_and_exits_0() {
        a_started_daemon_prints_listening_then_shutdown_on(libc::SIGINT).await;
    }
}
