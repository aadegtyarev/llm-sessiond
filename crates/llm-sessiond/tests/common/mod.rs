//! The fixtures of the process-level tests: `test/api-support.ts` and `test/api-cli-support.ts`.
//!
//! The server side is in-process — a daemon over a fake port, or a raw loopback stub — while the
//! client side is the real `llm-sessiond` binary, spawned per test and closed at the end.
#![allow(dead_code)]

use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;

use llm_sessiond_core::HarnessPort;
use llm_sessiond_daemon::{Daemon, listen_daemon};
use llm_sessiond_test_support::{ApiClient, ClientError, FixtureHealth, fixture_health};

/// 43 characters of `[A-Za-z0-9_-]`: the shape of `base64url(randomBytes(32))` of the TS fixtures.
pub const TOKEN: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJ_KL-MNO";

/// How long a test waits for the evidence it asked for.
pub const EVIDENCE: Duration = Duration::from_secs(5);
/// How long a spawned client may take to exit.
pub const EXIT: Duration = Duration::from_secs(10);

// ---------------------------------------------------------------------------------------------
// A private directory for the config files of the tests.
// ---------------------------------------------------------------------------------------------

pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "llm-sessiond-binary-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&path).expect("a private directory");
        TempDir { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path.join(name);
        fs::write(&path, bytes).expect("a written config");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// ---------------------------------------------------------------------------------------------
// `apiFixture`: a daemon over a fake port, its client and the private config of the CLI.
// ---------------------------------------------------------------------------------------------

pub struct ApiFixture {
    pub client: ApiClient,
    pub token: String,
    pub daemon: Daemon,
    pub health: Arc<FixtureHealth>,
    pub config: String,
    _root: TempDir,
}

impl ApiFixture {
    /// A daemon over the given port, on an ephemeral port of its own.
    pub async fn start(port: Arc<dyn HarnessPort>) -> ApiFixture {
        let health = fixture_health();
        let daemon = listen_daemon(TOKEN, 0, health.wrap(port))
            .await
            .expect("the daemon listens");
        let client = ApiClient::new(daemon.port(), TOKEN);
        let root = TempDir::new("api");
        let config = root
            .write(
                "private.json",
                json!({ "token": TOKEN, "port": daemon.port() })
                    .to_string()
                    .as_bytes(),
            )
            .to_str()
            .expect("a UTF-8 path")
            .to_owned();
        ApiFixture {
            client,
            token: TOKEN.to_owned(),
            daemon,
            health,
            config,
            _root: root,
        }
    }

    /// `running(id)`: the created and the started session.
    pub async fn running(&self, id: &str) -> Result<Value, ClientError> {
        self.client
            .request("/sessions", Some(&json!({ "sessionId": id })))
            .await?;
        self.client
            .request(&format!("/sessions/{id}/start"), Some(&json!({})))
            .await
    }

    /// The CLI with the config of the fixture first, like `launch` of the TS fixtures.
    pub fn launch(&self, args: &[&str], input: &[u8]) -> CliProcess {
        let mut all = vec!["--config", self.config.as_str()];
        all.extend_from_slice(args);
        cli_process(&all, input)
    }

    pub fn write_config(&self, bytes: &[u8]) {
        fs::write(&self.config, bytes).expect("a written config");
    }

    /// The end of the fixture: the daemon is closed and the fake port is healthy.
    pub async fn close(&self) {
        self.daemon.close().await;
        self.daemon.closed().await;
        self.health.assert_healthy();
    }
}

// ---------------------------------------------------------------------------------------------
// `cliProcess`: the real binary as a child process, its output and its exit code.
// ---------------------------------------------------------------------------------------------

/// What one run of the binary left behind.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

struct Shared {
    child: AsyncMutex<Child>,
    stdout: Mutex<Vec<u8>>,
    stderr: Mutex<Vec<u8>>,
    /// The stdout of the child ended.
    closed: AtomicBool,
    changed: watch::Sender<u64>,
    kill: AtomicBool,
    outcome: AsyncMutex<Option<Outcome>>,
    readers: Mutex<Option<Vec<JoinHandle<()>>>>,
}

impl Shared {
    fn bump(&self) {
        self.changed.send_modify(|version| *version += 1);
    }

    fn text(slot: &Mutex<Vec<u8>>) -> String {
        String::from_utf8_lossy(&slot.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
    }
}

pub struct CliProcess {
    shared: Arc<Shared>,
    version: watch::Receiver<u64>,
}

/// `cliProcess(args, input)`: the binary with `client` and everything after it.
pub fn cli_process(args: &[&str], input: &[u8]) -> CliProcess {
    let mut child = Command::new(env!("CARGO_BIN_EXE_llm-sessiond"))
        .arg("client")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false)
        .spawn()
        .expect("the binary starts");
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.to_vec();
    // The client may refuse its input and exit before the pipe is drained: that EPIPE is not
    // what the tests are about.
    tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
        let _ = stdin.flush().await;
        drop(stdin);
    });
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let (changed, version) = watch::channel(0u64);
    let shared = Arc::new(Shared {
        child: AsyncMutex::new(child),
        stdout: Mutex::new(Vec::new()),
        stderr: Mutex::new(Vec::new()),
        closed: AtomicBool::new(false),
        changed,
        kill: AtomicBool::new(false),
        outcome: AsyncMutex::new(None),
        readers: Mutex::new(None),
    });
    let out_shared = Arc::clone(&shared);
    let out = tokio::spawn(async move { drain(stdout, &out_shared, true).await });
    let err_shared = Arc::clone(&shared);
    let err = tokio::spawn(async move { drain(stderr, &err_shared, false).await });
    *shared
        .readers
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(vec![out, err]);
    CliProcess { shared, version }
}

async fn drain(mut source: impl AsyncRead + Unpin, shared: &Shared, is_stdout: bool) {
    let mut chunk = [0u8; 4096];
    loop {
        match source.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let slot = if is_stdout {
                    &shared.stdout
                } else {
                    &shared.stderr
                };
                slot.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .extend_from_slice(&chunk[..read]);
                shared.bump();
            }
        }
    }
    if is_stdout {
        shared.closed.store(true, Ordering::SeqCst);
        shared.bump();
    }
}

impl CliProcess {
    /// Everything the child wrote to stdout so far.
    pub fn stdout(&self) -> String {
        Shared::text(&self.shared.stdout)
    }

    /// The complete JSON lines of stdout so far.
    fn lines(&self) -> Vec<Value> {
        let bytes = self
            .shared
            .stdout
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let end = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        String::from_utf8_lossy(&bytes[..end])
            .split('\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str::<Value>(line).expect("invalid CLI JSON output"))
            .collect()
    }

    /// `next(predicate)`: the first delivered line that matches; it fails on a closed child and
    /// on the evidence deadline.
    pub async fn next(&self, predicate: impl Fn(&Value) -> bool) -> Value {
        let mut version = self.version.clone();
        let deadline = tokio::time::Instant::now() + EVIDENCE;
        loop {
            if let Some(found) = self.lines().into_iter().find(&predicate) {
                return found;
            }
            assert!(
                !self.shared.closed.load(Ordering::SeqCst),
                "CLI closed before evidence"
            );
            tokio::time::timeout_at(deadline, version.changed())
                .await
                .expect("CLI output evidence deadline")
                .expect("the client keeps its channel");
        }
    }

    /// `done`: the exit code and everything the child wrote.
    pub async fn done(&self) -> Outcome {
        let mut outcome = self.shared.outcome.lock().await;
        if let Some(outcome) = outcome.as_ref() {
            return outcome.clone();
        }
        let status = {
            let mut child = self.shared.child.lock().await;
            if self.shared.kill.load(Ordering::SeqCst) {
                let _ = child.start_kill();
            }
            tokio::time::timeout(EXIT, child.wait())
                .await
                .expect("the client exits in time")
                .expect("the client exits")
        };
        let readers = self
            .shared
            .readers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(readers) = readers {
            for reader in readers {
                let _ = reader.await;
            }
        }
        let finished = Outcome {
            code: status.code(),
            stdout: Shared::text(&self.shared.stdout),
            stderr: Shared::text(&self.shared.stderr),
        };
        *outcome = Some(finished.clone());
        finished
    }

    /// `cleanup`: the child is killed if it is still running, and its outcome is awaited.
    pub async fn cleanup(&self) -> Outcome {
        self.shared.kill.store(true, Ordering::SeqCst);
        self.done().await
    }
}

// ---------------------------------------------------------------------------------------------
// A raw loopback HTTP stub: the wire of `test/api-cli.test.ts` is not the daemon's.
// ---------------------------------------------------------------------------------------------

/// What the stub received.
#[derive(Clone, Debug)]
pub struct Recorded {
    pub request_line: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    pub fn method(&self) -> &str {
        self.request_line
            .split_whitespace()
            .next()
            .unwrap_or_default()
    }

    pub fn path(&self) -> &str {
        self.request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text()).expect("a JSON request body")
    }
}

pub type Handler =
    Arc<dyn Fn(Recorded, TcpStream) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

pub struct Stub {
    port: u16,
    accepts: Arc<AtomicUsize>,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    task: JoinHandle<()>,
}

impl Stub {
    /// A stub whose handler owns the connection and writes whatever the case needs.
    pub async fn start(
        handler: impl Fn(Recorded, TcpStream) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync
        + 'static,
    ) -> Stub {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("the stub listens");
        let port = listener.local_addr().expect("the stub address").port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let recorded: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
        let (accepted, requests) = (Arc::clone(&accepts), Arc::clone(&recorded));
        let handler: Handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepted.fetch_add(1, Ordering::SeqCst);
                let (handler, requests) = (Arc::clone(&handler), Arc::clone(&requests));
                tokio::spawn(async move { serve(stream, handler, requests).await });
            }
        });
        Stub {
            port,
            accepts,
            recorded,
            task,
        }
    }

    /// A stub that answers every request with one canned raw answer and closes the connection.
    pub async fn canned(responder: impl Fn(&Recorded) -> Vec<u8> + Send + Sync + 'static) -> Stub {
        Stub::start(move |recorded, mut stream| {
            let answer = responder(&recorded);
            Box::pin(async move {
                let _ = stream.write_all(&answer).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            })
        })
        .await
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// How many connections the stub accepted.
    pub fn accepts(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }

    /// The requests the stub answered so far.
    pub fn recorded(&self) -> Vec<Recorded> {
        self.recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn last(&self) -> Recorded {
        self.recorded().pop().expect("the stub answered a request")
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(stream: TcpStream, handler: Handler, recorded: Arc<Mutex<Vec<Recorded>>>) {
    let mut stream = stream;
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    recorded
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(request.clone());
    handler(request, stream).await;
}

async fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut buffer = Vec::new();
    let end = loop {
        if let Some(position) = find(&buffer, b"\r\n\r\n") {
            break position + 4;
        }
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let length: usize = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[end..].to_vec();
    while body.len() < length {
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(length);
    Some(Recorded {
        request_line,
        headers,
        body,
    })
}

/// The status line and the headers of a raw answer, without the empty line that ends them.
pub fn head(status: u16, headers: &[(&str, &str)]) -> Vec<u8> {
    let mut raw = format!("HTTP/1.1 {status} whatever\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    raw.into_bytes()
}

/// The head of a chunked answer: the framing Node uses when no length is set.
pub fn chunked_head(status: u16, headers: &[(&str, &str)]) -> Vec<u8> {
    let mut raw = head(status, headers);
    raw.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
    raw
}

/// One chunk of a chunked body.
pub fn chunk(bytes: &[u8]) -> Vec<u8> {
    let mut raw = format!("{:x}\r\n", bytes.len()).into_bytes();
    raw.extend_from_slice(bytes);
    raw.extend_from_slice(b"\r\n");
    raw
}

/// The end of a chunked body.
pub const CHUNK_END: &[u8] = b"0\r\n\r\n";

/// A raw answer whose body is framed by the given `Content-Length`.
pub fn answer(status: u16, headers: &[(&str, &str)], body: &[u8], length: usize) -> Vec<u8> {
    let mut raw = head(status, headers);
    raw.extend_from_slice(format!("Content-Length: {length}\r\n\r\n").as_bytes());
    raw.extend_from_slice(body);
    raw
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
