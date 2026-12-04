//! The single binary of `llm-sessiond`: the composition root of the daemon and the CLI client.
//!
//! `daemon` is `src/daemon-cli.ts` with the trusted composition of `src/daemon-harnesses.ts`;
//! `client` hands everything after the subcommand to [`llm_sessiond_client::run`]. No diagnostic
//! ever carries a config, a token or a private reason.
//! File comments name the TypeScript v0.3.1 sources this crate was ported from; they are in
//! the `v0.3.1` git tag.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use llm_sessiond_api::{BODY_LIMIT, DaemonConfig, LaunchOptions, daemon_config};
use llm_sessiond_claude_code::{ClaudeLaunch, create_claude_harness};
use llm_sessiond_client::run;
use llm_sessiond_core::{HarnessPort, HarnessRegistry, create_harness_registry};
use llm_sessiond_daemon::listen_daemon;
use llm_sessiond_pi::{PiLaunch, create_pi_harness};

const INVALID_INPUT: &[u8] = b"invalid CLI input\n";
const STARTUP_FAILED: &[u8] = b"daemon startup failed\n";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        // The daemon takes no arguments; one more of them is a startup failure, not a usage error.
        Some("daemon") => match daemon(args.len() != 1).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(Startup) => {
                let mut stderr = tokio::io::stderr();
                let _ = stderr.write_all(STARTUP_FAILED).await;
                let _ = stderr.flush().await;
                ExitCode::from(1)
            }
        },
        Some("client") => ExitCode::from(
            run(
                args[1..].to_vec(),
                tokio::io::stdin(),
                tokio::io::stdout(),
                tokio::io::stderr(),
            )
            .await,
        ),
        _ => {
            let mut stderr = tokio::io::stderr();
            let _ = stderr.write_all(INVALID_INPUT).await;
            let _ = stderr.flush().await;
            ExitCode::from(2)
        }
    }
}

/// The daemon did not start; the reason stays private.
struct Startup;

/// `main` of `daemon-cli.ts`: the config from stdin, the trusted composition and the listener.
async fn daemon(extra_argument: bool) -> Result<(), Startup> {
    if extra_argument {
        return Err(Startup);
    }
    let bytes = read_config().await?;
    // `new TextDecoder('utf-8', { fatal: true })` drops one leading byte order mark.
    let text = String::from_utf8(bytes).map_err(|_| Startup)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let value: Value = serde_json::from_str(text).map_err(|_| Startup)?;
    let config = daemon_config(&value).map_err(|_| Startup)?;
    // Credentials stay at the server boundary: the modules receive only trusted launch data.
    let registry = harness_registry(&config)?;
    let daemon = listen_daemon(&config.token, config.port, registry)
        .await
        .map_err(|_| Startup)?;
    let mut signals = StopSignals::register().map_err(|_| Startup)?;
    let mut stdout = tokio::io::stdout();
    let listening = format!(
        "{{\"listening\":{{\"host\":\"127.0.0.1\",\"port\":{}}}}}\n",
        daemon.port()
    );
    stdout
        .write_all(listening.as_bytes())
        .await
        .map_err(|_| Startup)?;
    stdout.flush().await.map_err(|_| Startup)?;

    tokio::select! {
        _ = signals.recv() => {
            let result = daemon.close().await;
            let shutdown = format!(
                "{{\"shutdown\":{}}}\n",
                serde_json::to_string(&result).expect("a serializable shutdown result")
            );
            // A failed close would set the exit code to 1; this port's `close` cannot fail.
            let _ = stdout.write_all(shutdown.as_bytes()).await;
            let _ = stdout.flush().await;
        }
        // The shutdown route closed the listener on its own.
        _ = daemon.closed() => {}
    }
    daemon.closed().await;
    // The handlers are removed once the listener closed.
    drop(signals);
    Ok(())
}

/// The config of stdin, up to EOF and at most [`BODY_LIMIT`] bytes.
async fn read_config() -> Result<Vec<u8>, Startup> {
    let mut stdin = tokio::io::stdin();
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = stdin.read(&mut chunk).await.map_err(|_| Startup)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > BODY_LIMIT {
            return Err(Startup);
        }
    }
    Ok(bytes)
}

/// `daemonHarnesses`: exactly `pi` and `claude-code`, `pi` by default. An unknown configured ID
/// is refused before a factory runs, the listener binds or a child is spawned.
fn harness_registry(config: &DaemonConfig) -> Result<Arc<dyn HarnessRegistry>, Startup> {
    let configured = config.harnesses.clone().unwrap_or_default();
    if configured
        .keys()
        .any(|id| id != "pi" && id != "claude-code")
    {
        return Err(Startup);
    }
    let mut ports: BTreeMap<String, Arc<dyn HarnessPort>> = BTreeMap::new();
    // `harnesses.pi` replaces the root `launch` entirely and Claude never inherits Pi's cwd/args.
    ports.insert(
        "pi".to_owned(),
        create_pi_harness(pi_launch(configured.get("pi").unwrap_or(&config.launch)))
            .map_err(|_| Startup)?,
    );
    ports.insert(
        "claude-code".to_owned(),
        create_claude_harness(
            configured
                .get("claude-code")
                .map(claude_launch)
                .unwrap_or_default(),
        )
        .map_err(|_| Startup)?,
    );
    Ok(create_harness_registry(Arc::new(Mutex::new(ports)), "pi"))
}

fn pi_launch(launch: &LaunchOptions) -> PiLaunch {
    PiLaunch {
        executable: launch.executable.clone(),
        prefix_args: launch.prefix_args.clone().unwrap_or_default(),
        cwd: launch.cwd.clone().map(PathBuf::from),
        stop_deadline_ms: launch.stop_deadline_ms,
    }
}

fn claude_launch(launch: &LaunchOptions) -> ClaudeLaunch {
    ClaudeLaunch {
        executable: launch.executable.clone(),
        prefix_args: launch.prefix_args.clone().unwrap_or_default(),
        cwd: launch.cwd.clone().map(PathBuf::from),
        stop_deadline_ms: launch.stop_deadline_ms,
    }
}

/// The two `process.once` handlers of the TS daemon: registered once, dropped when the listener
/// closed.
#[cfg(unix)]
struct StopSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl StopSignals {
    fn register() -> io::Result<StopSignals> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(StopSignals {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

/// Windows has no SIGINT/SIGTERM: only Ctrl-C stops the daemon there.
#[cfg(not(unix))]
struct StopSignals;

#[cfg(not(unix))]
impl StopSignals {
    fn register() -> io::Result<StopSignals> {
        Ok(StopSignals)
    }

    async fn recv(&mut self) {
        let _ = tokio::signal::ctrl_c().await;
    }
}
