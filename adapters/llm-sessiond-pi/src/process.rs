//! The Pi child process: `pi-process.ts`.

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use llm_sessiond_core::PortOutcome;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;

/// The trusted launch options of [`create_pi_harness`](crate::create_pi_harness); an unset field
/// takes the TS default: `pi`, no prefix args, the current directory, a 5000 ms stop deadline.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PiLaunch {
    pub executable: Option<String>,
    pub prefix_args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Validated by the harness: finite and greater than zero.
    pub stop_deadline_ms: Option<f64>,
}

/// A launched Pi child: its three pipes, split out for the wire, and the fact of its exit.
pub struct PiProcess {
    /// Dropping the last handle of it closes the pipe, the TS `child.stdin.end()`.
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
    pub exit: Arc<PiExit>,
}

/// `launchPi`: the executable, the prefix args, then `--mode rpc`; the parent environment without
/// `PI_PACKAGE_DIR`; never a shell, never `--session`/`--no-session`. The child is not killed when
/// a handle is dropped: only [`PiExit::stop`] signals it.
pub fn launch_pi(config: &PiLaunch) -> io::Result<PiProcess> {
    let mut command = Command::new(config.executable.as_deref().unwrap_or("pi"));
    command
        .args(&config.prefix_args)
        .args(["--mode", "rpc"])
        .env_remove("PI_PACKAGE_DIR")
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
    Ok(PiProcess {
        stdin,
        stdout,
        stderr,
        exit: PiExit::track(child),
    })
}

/// `trackPiExit(child)`: the exit of one child, observed by a watcher task that reaps it, and the
/// stop sequence. EOF, a delivered signal or an elapsed deadline never prove an exit; only the
/// watcher does.
pub struct PiExit {
    /// The id tokio reported for the child; the target of the signal on unix.
    #[cfg(unix)]
    pid: u32,
    /// Set to `true` by the watcher, once.
    exited: watch::Sender<bool>,
    /// Windows has no pid-only terminate: the watcher, which owns the child, is asked to kill it.
    terminate: watch::Sender<bool>,
}

impl PiExit {
    fn track(mut child: Child) -> Arc<Self> {
        let exit = Arc::new(PiExit {
            #[cfg(unix)]
            pid: child.id().expect("a spawned child has an id"),
            exited: watch::channel(false).0,
            terminate: watch::channel(false).0,
        });
        let watched = Arc::clone(&exit);
        tokio::spawn(async move {
            let mut terminate = watched.terminate.subscribe();
            // `wait_for` resolves immediately once the value is set, so the branch is taken once
            // and then disabled; without the guard it would fire again on every iteration of the
            // loop until the child is reaped. Not validated on Windows.
            let mut killed = false;
            loop {
                tokio::select! {
                    result = child.wait() => {
                        // Any wait failure leaves the child gone as far as this process can tell.
                        let _ = result;
                        // `send` fails without a receiver and would not update the value, so an
                        // exit observed before anyone subscribed would stay invisible.
                        watched.exited.send_replace(true);
                        break;
                    }
                    // Only polled where `terminate` is sent; on unix the signal goes straight to the pid.
                    // The value is what counts: a request that landed before this watcher
                    // subscribed must still kill the child.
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
        // The TS timer starts before the stream is ended and the signal sent. An unrepresentable
        // deadline never fires, as in `tokio::time::timeout`.
        let deadline = tokio::time::Instant::now().checked_add(deadline);
        close_stdin.await;
        let observed = self.observed();
        if !self.signal() {
            return self.outcome();
        }
        if self.exited() {
            return PortOutcome::Confirmed;
        }
        let Some(deadline) = deadline else {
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
        // SAFETY: `kill` only reads its two integer arguments and queues SIGTERM for the given
        // process id; that id is the one tokio reported for the child this tracker owns, so no
        // other process is signalled. A failed send is reported as `false`, never as a success.
        unsafe { libc::kill(self.pid as libc::pid_t, libc::SIGTERM) == 0 }
    }

    /// `Child::kill()`: the watcher owns the child and calls `start_kill` on it.
    #[cfg(windows)]
    fn signal(&self) -> bool {
        // `send` fails without a receiver; the value must be set either way.
        self.terminate.send_replace(true);
        true
    }
}
