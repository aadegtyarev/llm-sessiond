//! The Claude Code child process: `claude-process.ts`.

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use llm_sessiond_core::PortOutcome;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;

/// The trusted launch options of [`create_claude_harness`](crate::create_claude_harness); an unset
/// field takes the TS default: `claude`, no prefix args, the current directory, a 5000 ms stop
/// deadline.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeLaunch {
    pub executable: Option<String>,
    pub prefix_args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Validated by the harness: finite and greater than zero.
    pub stop_deadline_ms: Option<f64>,
}

/// A launched Claude Code child: its three pipes, split out for the wire, and the fact of its exit.
pub struct ClaudeProcess {
    /// Dropping the last handle of it closes the pipe, the TS `child.stdin.end()`.
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
    pub exit: Arc<ClaudeExit>,
}

/// `launchClaude`: the executable, the prefix args, then the headless stream-json flags; the
/// parent environment as it is; never a shell. The child is not killed when a handle is dropped:
/// only [`ClaudeExit::stop`] signals it.
pub fn launch_claude(config: &ClaudeLaunch) -> io::Result<ClaudeProcess> {
    let mut command = Command::new(config.executable.as_deref().unwrap_or("claude"));
    command
        .args(&config.prefix_args)
        .args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--permission-prompts",
            "host",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false);
    if let Some(cwd) = &config.cwd {
        command.current_dir(cwd);
    }
    let mut child = command.spawn()?;
    let stdin = child.stdin.take().expect("stdin is piped");
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    Ok(ClaudeProcess {
        stdin,
        stdout,
        stderr,
        exit: ClaudeExit::track(child),
    })
}

/// `trackClaudeExit(child)`: the exit of one child, observed by a watcher task that reaps it, and
/// the stop sequence. EOF, a delivered signal or an elapsed deadline never prove an exit; only the
/// watcher does.
pub struct ClaudeExit {
    /// The id tokio reported for the child; the target of the signal on unix.
    #[cfg(unix)]
    pid: Option<u32>,
    /// Set to `true` by the watcher, once.
    exited: watch::Sender<bool>,
    /// Windows has no pid-only terminate: the watcher, which owns the child, is asked to kill it.
    terminate: watch::Sender<bool>,
}

impl ClaudeExit {
    fn track(mut child: Child) -> Arc<Self> {
        let exit = Arc::new(ClaudeExit {
            #[cfg(unix)]
            pid: Some(child.id().expect("a spawned child has an id")),
            exited: watch::channel(false).0,
            terminate: watch::channel(false).0,
        });
        let watched = Arc::clone(&exit);
        // The receiver exists before the task runs, so a signal sent in between is not lost.
        let mut terminate = watched.terminate.subscribe();
        tokio::spawn(async move {
            // `wait_for` resolves immediately once the value is set, so the branch is taken once
            // and then disabled; without the guard it would fire again on every iteration of the
            // loop until the child is reaped. Not validated on Windows.
            let mut killed = false;
            loop {
                tokio::select! {
                    result = child.wait() => {
                        // Any wait failure leaves the child gone as far as this process can tell.
                        let _ = result;
                        // `send_replace` updates the value even without a receiver: an exit that
                        // happens before the first `observed()` subscriber is never lost.
                        watched.exited.send_replace(true);
                        break;
                    }
                    // The value, not the change: a flag sent before this branch was first polled
                    // is already stored and must still kill the child. Only polled where
                    // `terminate` is sent; on unix the signal goes straight to the pid.
                    _ = async {
                        // The borrow of the value ends with this statement.
                        let _ = terminate.wait_for(|&terminate| terminate).await;
                    }, if cfg!(windows) && !killed => {
                        let _ = child.start_kill();
                        killed = true;
                    }
                }
            }
        });
        exit
    }

    /// A child that never started: the spawn failure is observed at once, like the `close` event
    /// node emits after a failed spawn. It proves the cleanup, not a readiness.
    pub fn spawn_failed() -> Arc<Self> {
        Arc::new(ClaudeExit {
            #[cfg(unix)]
            pid: None,
            exited: watch::channel(true).0,
            terminate: watch::channel(false).0,
        })
    }

    /// Whether the watcher observed the exit so far.
    pub fn exited(&self) -> bool {
        *self.exited.borrow()
    }

    /// Resolves once the watcher observed the exit; the harness fails its wire then.
    pub fn observed(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut exited = self.exited.subscribe();
        async move {
            let _ = exited.wait_for(|&exited| exited).await;
        }
    }

    fn outcome(&self) -> PortOutcome {
        if self.exited() {
            PortOutcome::Confirmed
        } else {
            PortOutcome::Unknown
        }
    }

    /// `stop(deadlineMs)`: confirmed only through an observed exit. An already observed exit is
    /// confirmed at once; otherwise `close_stdin` runs, SIGTERM goes to our own child, and the
    /// watcher's observation is awaited until the deadline. A signal that could not be sent ends
    /// the wait immediately, like the TS `catch`: without an observed exit the outcome is unknown.
    pub async fn stop(
        &self,
        deadline: Duration,
        close_stdin: impl Future<Output = ()>,
    ) -> PortOutcome {
        if self.exited() {
            return PortOutcome::Confirmed;
        }
        // The TS timer starts before the stream is ended and the signal sent. The harness clamps
        // an unrepresentable deadline to about a millisecond, so it never reaches here; a direct
        // caller of this method waits for the observed exit instead.
        let deadline = tokio::time::Instant::now().checked_add(deadline);
        // A failed stdin close must not skip the termination of our own child.
        close_stdin.await;
        let observed = self.observed();
        if !self.signal() {
            return self.outcome();
        }
        if self.exited() {
            return PortOutcome::Confirmed;
        }
        let Some(deadline) = deadline else {
            // Unreachable through the harness, which clamps an unrepresentable deadline to about
            // a millisecond: only a direct caller waits for the observed exit forever.
            observed.await;
            return PortOutcome::Confirmed;
        };
        match tokio::time::timeout_at(deadline, observed).await {
            Ok(()) => PortOutcome::Confirmed,
            Err(_) => self.outcome(),
        }
    }

    /// `child.kill('SIGTERM')`, for this child only.
    #[cfg(unix)]
    fn signal(&self) -> bool {
        use libc::{SIGTERM, kill, pid_t};

        let Some(pid) = self.pid else {
            return false;
        };
        // SAFETY: `kill` only reads its two integer arguments and queues SIGTERM for the given
        // process id; that id is the one tokio reported for the child this tracker owns, so no
        // other process is signalled. A failed send is reported as `false`, never as a success.
        unsafe { kill(pid as pid_t, SIGTERM) == 0 }
    }

    /// `Child::kill()`: the watcher owns the child and calls `start_kill` on it.
    #[cfg(windows)]
    fn signal(&self) -> bool {
        self.terminate.send_replace(true);
        true
    }
}
