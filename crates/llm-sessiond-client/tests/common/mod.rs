//! In-process doubles of the client tests: a stub HTTP server, readers, sinks and a private
//! directory for config files.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// What the stub server received.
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
}

/// The answer of the stub: the raw bytes of the head and the body. The connection is closed
/// after it; an empty answer is a connection that is lost before anything was sent.
pub type Responder = Arc<dyn Fn(&Recorded) -> Vec<u8> + Send + Sync>;

/// A loopback HTTP stub that answers every connection with a canned answer.
pub struct Stub {
    port: u16,
    accepts: Arc<AtomicUsize>,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    task: JoinHandle<()>,
}

impl Stub {
    pub async fn start(responder: impl Fn(&Recorded) -> Vec<u8> + Send + Sync + 'static) -> Stub {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let (accepted, requests) = (Arc::clone(&accepts), Arc::clone(&recorded));
        let responder: Responder = Arc::new(responder);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepted.fetch_add(1, Ordering::SeqCst);
                let (responder, requests) = (Arc::clone(&responder), Arc::clone(&requests));
                tokio::spawn(async move { serve(stream, responder, requests).await });
            }
        });
        Stub {
            port,
            accepts,
            recorded,
            task,
        }
    }

    /// A stub that answers every request with `200 {}`.
    pub async fn ok() -> Stub {
        Stub::start(|_| answer(200, &[("Content-Type", "application/json")], b"{}")).await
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

async fn serve(stream: TcpStream, responder: Responder, recorded: Arc<Mutex<Vec<Recorded>>>) {
    let mut stream = stream;
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    let answer = responder(&request);
    recorded
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(request);
    let _ = stream.write_all(&answer).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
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

/// A raw answer with the given head and body; the body is framed by `Content-Length`.
pub fn answer(status: u16, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut raw = format!("HTTP/1.1 {status} whatever\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    raw.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut raw = raw.into_bytes();
    raw.extend_from_slice(body);
    raw
}

/// A raw answer whose body is sent in `chunks`; `terminated` ends the chunked framing.
pub fn chunked(
    status: u16,
    headers: &[(&str, &str)],
    chunks: &[&[u8]],
    terminated: bool,
) -> Vec<u8> {
    let mut raw = format!("HTTP/1.1 {status} whatever\r\n");
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    raw.push_str("Transfer-Encoding: chunked\r\n\r\n");
    let mut raw = raw.into_bytes();
    for chunk in chunks {
        raw.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        raw.extend_from_slice(chunk);
        raw.extend_from_slice(b"\r\n");
    }
    if terminated {
        raw.extend_from_slice(b"0\r\n\r\n");
    }
    raw
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Hands out canned chunks, one per read, and counts how many were pulled.
pub struct Chunks {
    queue: VecDeque<Vec<u8>>,
    pulls: Arc<AtomicUsize>,
}

impl Chunks {
    pub fn new(chunks: impl IntoIterator<Item = Vec<u8>>, pulls: Arc<AtomicUsize>) -> Chunks {
        Chunks {
            queue: chunks.into_iter().collect(),
            pulls,
        }
    }

    /// One chunk per byte, like the fragmented sources of the TS tests.
    pub fn bytewise(bytes: &[u8], pulls: Arc<AtomicUsize>) -> Chunks {
        Chunks::new(
            bytes.iter().map(|byte| vec![*byte]).collect::<Vec<_>>(),
            pulls,
        )
    }
}

impl AsyncRead for Chunks {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let Some(chunk) = this.queue.pop_front() else {
            return Poll::Ready(Ok(()));
        };
        this.pulls.fetch_add(1, Ordering::SeqCst);
        let take = chunk.len().min(out.remaining());
        out.put_slice(&chunk[..take]);
        if take < chunk.len() {
            this.queue.push_front(chunk[take..].to_vec());
        }
        Poll::Ready(Ok(()))
    }
}

/// Collects everything that is written to it.
#[derive(Clone, Default)]
pub struct TextSink {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl TextSink {
    pub fn new() -> TextSink {
        TextSink::default()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes.lock().unwrap_or_else(PoisonError::into_inner))
            .into_owned()
    }
}

impl AsyncWrite for TextSink {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Fails every write, like a closed stdout pipe.
pub struct FailingSink;

impl AsyncWrite for FailingSink {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::Error::other("private")))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// How many writes a [`GatedSink`] lets through.
pub struct Gate {
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    /// A write that started and is waiting for a release.
    waiting: bool,
    released: bool,
    waker: Option<Waker>,
}

impl Gate {
    pub fn new() -> Arc<Gate> {
        Arc::new(Gate {
            state: Mutex::new(GateState::default()),
        })
    }

    /// Lets the write that waits complete.
    pub fn release(&self) {
        let waker = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.released = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Whether a write waits for a release.
    pub fn is_waiting(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .waiting
    }
}

/// A sink whose write only completes when the test releases it: the backpressure of a slow
/// stdout. `writes` counts the writes that started.
pub struct GatedSink {
    gate: Arc<Gate>,
    writes: Arc<AtomicUsize>,
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl GatedSink {
    pub fn new(gate: Arc<Gate>, writes: Arc<AtomicUsize>, bytes: Arc<Mutex<Vec<u8>>>) -> GatedSink {
        GatedSink {
            gate,
            writes,
            bytes,
        }
    }
}

impl AsyncWrite for GatedSink {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let mut state = this
            .gate
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.waiting {
            if !state.released {
                state.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            state.waiting = false;
            state.released = false;
        } else {
            this.writes.fetch_add(1, Ordering::SeqCst);
            if !state.released {
                state.waiting = true;
                state.waker = Some(cx.waker().clone());
                return Poll::Pending;
            }
            state.released = false;
        }
        drop(state);
        this.bytes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// A private directory for the config files of the tests.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "llm-sessiond-client-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path.join(name);
        fs::write(&path, bytes).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
