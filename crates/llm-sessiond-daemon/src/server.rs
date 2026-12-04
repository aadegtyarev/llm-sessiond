//! The daemon server of `daemon.ts`: the listener, the request pipeline and the lifecycle.
//!
//! The pipeline is the one of the TS daemon, in the same order: the token, the closed gate, the
//! transport rules, the method, the body, the closed gate again and only then the route.

use std::fmt;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::http::request::Parts;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_stream::Stream;

use llm_sessiond_api::{ApiError, fields};
use llm_sessiond_core::{
    CoreEvent, HarnessPort, HarnessRegistry, SessionCore, ShutdownResult, Subscription,
};

use crate::request::{authenticate, request_body};
use crate::routes::route;
use crate::stream::{STREAM_CLIENTS, STREAM_FRAMES, StreamEnd, StreamQueue};

/// The body of an answer: a JSON document or the frames of an event stream.
type ResponseBody = BoxBody<Bytes, std::io::Error>;

/// The deadline of the body of a request. The head is read by hyper within
/// [`HEADER_READ_TIMEOUT`]; the route itself is not a deadline, like the TS `requestTimeout`.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// The size of the header block hyper reads.
const MAX_HEADER_SIZE: usize = 8192;
/// The deadline of the header block alone.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a refused request may spend draining its body.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// The harness a daemon serves: one port or a registry of modules.
pub enum HarnessSource {
    Port(Arc<dyn HarnessPort>),
    Registry(Arc<dyn HarnessRegistry>),
}

impl From<Arc<dyn HarnessPort>> for HarnessSource {
    fn from(port: Arc<dyn HarnessPort>) -> Self {
        HarnessSource::Port(port)
    }
}

impl From<Arc<dyn HarnessRegistry>> for HarnessSource {
    fn from(registry: Arc<dyn HarnessRegistry>) -> Self {
        HarnessSource::Registry(registry)
    }
}

/// The daemon did not start; nothing is left behind.
#[derive(Debug)]
pub enum DaemonError {
    /// The token or the port is not usable; nothing was started.
    InvalidSettings,
    /// The listener could not be bound; the Core was shut down again.
    Bind(std::io::Error),
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DaemonError::InvalidSettings => f.write_str("invalid daemon settings"),
            DaemonError::Bind(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DaemonError {}

/// One running daemon: the listener, the Core behind it and the streams it serves.
pub struct Daemon {
    port: u16,
    context: Arc<ServerContext>,
}

impl Daemon {
    /// The port the listener is bound to; a port of zero is reported as the port it got.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Resolves when the listener stopped and every connection it served is gone.
    pub async fn closed(&self) {
        let mut receiver = self.context.closed.subscribe();
        let _ = receiver.wait_for(|closed| *closed).await;
    }

    /// The public close of the daemon: the same cleanup as the shutdown route.
    pub async fn close(&self) -> ShutdownResult {
        let result = self.context.shutdown().await;
        self.context.finish();
        result
    }
}

/// `listenDaemon`: binds the loopback listener and serves the Core behind it.
pub async fn listen_daemon(
    token: &str,
    port: u16,
    harness: impl Into<HarnessSource>,
) -> Result<Daemon, DaemonError> {
    if !is_token(token) {
        return Err(DaemonError::InvalidSettings);
    }
    let core = match harness.into() {
        HarnessSource::Port(port) => Arc::new(SessionCore::with_port(port)),
        HarnessSource::Registry(registry) => Arc::new(SessionCore::with_registry(registry)),
    };
    let listener = match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(listener) => listener,
        Err(error) => {
            // Close the local lifecycle and the listener if binding fails.
            let _ = core.shutdown().await;
            return Err(DaemonError::Bind(error));
        }
    };
    // A bound listener always reports its address, so this failure cannot happen; the TS
    // `invalid address` path after the bind, which shuts the Core down, has no counterpart here.
    let address = listener.local_addr().map_err(DaemonError::Bind)?;
    let (stop, stop_receiver) = watch::channel(false);
    let (closed, _) = watch::channel(false);
    let context = Arc::new(ServerContext {
        token: token.to_owned(),
        core,
        streams: Mutex::new(Vec::new()),
        shutdown_started: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
        live: AtomicUsize::new(0),
        closed,
        stop,
    });
    let accepting = Arc::clone(&context);
    tokio::spawn(async move {
        let mut stop_receiver = stop_receiver;
        loop {
            tokio::select! {
                changed = stop_receiver.changed() => {
                    // The sender is gone or the daemon was closed: the listener stops here.
                    let _ = changed;
                    break;
                }
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        // A transient accept error must not spin the loop.
                        tokio::time::sleep(Duration::from_millis(1)).await;
                        continue;
                    };
                    let context = Arc::clone(&accepting);
                    // The guard is counted from here and released even when the connection
                    // unwinds, so a panic can never leave the daemon waiting for it.
                    let live = LiveGuard::new(Arc::clone(&accepting));
                    tokio::spawn(async move {
                        serve_connection(stream, context).await;
                        drop(live);
                    });
                }
            }
        }
        // The listener is dropped here: the port is closed.
        drop(listener);
        accepting.stopped.store(true, Ordering::SeqCst);
        accepting.maybe_closed();
    });
    Ok(Daemon {
        port: address.port(),
        context,
    })
}

/// One connection that is still running.
///
/// The count is released by `Drop`, not by the end of the connection: a connection that unwinds
/// still counts down, so a panic can never wedge the `closed` of the daemon.
struct LiveGuard {
    context: Arc<ServerContext>,
}

impl LiveGuard {
    fn new(context: Arc<ServerContext>) -> Self {
        context.live.fetch_add(1, Ordering::SeqCst);
        LiveGuard { context }
    }
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.context.live.fetch_sub(1, Ordering::SeqCst);
        self.context.maybe_closed();
    }
}

/// What the connections of one daemon share.
struct ServerContext {
    token: String,
    core: Arc<SessionCore>,
    streams: Mutex<Vec<Arc<StreamEntry>>>,
    /// The TS `shutdownTask`: the admission is closed from here on.
    shutdown_started: AtomicBool,
    /// The listener stopped.
    stopped: AtomicBool,
    /// The connections that are still running.
    live: AtomicUsize,
    closed: watch::Sender<bool>,
    stop: watch::Sender<bool>,
}

/// One event stream of the daemon.
struct StreamEntry {
    subscription: Subscription,
    queue: Arc<StreamQueue>,
    active: Arc<AtomicBool>,
}

impl ServerContext {
    /// The one cleanup pass of the Core; every call returns the same result.
    fn shutdown(&self) -> llm_sessiond_core::Pending<ShutdownResult> {
        self.shutdown_started.store(true, Ordering::SeqCst);
        self.core.shutdown()
    }

    /// `finish`: the streams end and the listener stops.
    fn finish(&self) {
        let streams = self.locked();
        for entry in streams.iter() {
            entry.queue.close(StreamEnd::Ended);
            entry.subscription.unsubscribe();
            entry.active.store(false, Ordering::SeqCst);
        }
        self.stopped.store(true, Ordering::SeqCst);
        self.stop.send_replace(true);
        self.maybe_closed();
    }

    /// The daemon is closed when the listener stopped and no connection is left.
    fn maybe_closed(&self) {
        if self.stopped.load(Ordering::SeqCst) && self.live.load(Ordering::SeqCst) == 0 {
            self.closed.send_replace(true);
        }
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, Vec<Arc<StreamEntry>>> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The number of the streams that are still open.
    fn stream_count(&self) -> usize {
        self.locked()
            .iter()
            .filter(|entry| entry.active.load(Ordering::SeqCst))
            .count()
    }
}

/// One connection: hyper parses the request, the daemon answers it.
async fn serve_connection(stream: TcpStream, context: Arc<ServerContext>) {
    let (cancel, mut cancel_receiver) = watch::channel(false);
    let serving = Arc::clone(&context);
    let service = service_fn(move |request: Request<Incoming>| {
        let context = Arc::clone(&serving);
        let cancel = cancel.clone();
        async move { Ok::<_, std::convert::Infallible>(handle(request, context, cancel).await) }
    });
    tokio::select! {
        _ = hyper::server::conn::http1::Builder::new()
            .max_buf_size(MAX_HEADER_SIZE)
            .timer(hyper_util::rt::TokioTimer::new())
            .header_read_timeout(HEADER_READ_TIMEOUT)
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service) => {}
        // A stream that overflowed aborts its connection: the frames it lost are lost.
        _ = cancel_receiver.changed() => {}
    }
}

/// The request is answered without a deadline of its own: the receipt of the head and of the
/// body is what the timeouts cover, not the route.
///
/// The pipeline runs as its own task, so a handler that panics is an internal error of that one
/// request, like the unknown exception of the TS `catch`, instead of the end of the connection.
async fn handle(
    request: Request<Incoming>,
    context: Arc<ServerContext>,
    cancel: watch::Sender<bool>,
) -> Response<ResponseBody> {
    match tokio::spawn(respond(request, context, cancel)).await {
        Ok(response) => response,
        Err(_) => error_response(500, "internal"),
    }
}

/// The pipeline of one request.
async fn respond(
    request: Request<Incoming>,
    context: Arc<ServerContext>,
    cancel: watch::Sender<bool>,
) -> Response<ResponseBody> {
    let (parts, mut body) = request.into_parts();
    match route_request(&parts, &mut body, &context, cancel).await {
        Ok(response) => response,
        Err(error) => {
            // The body of a refused request is drained, like `request.resume()` in TS.
            drain(&mut body).await;
            error_response(error.status, &error.code)
        }
    }
}

async fn route_request(
    parts: &Parts,
    body: &mut Incoming,
    context: &Arc<ServerContext>,
    cancel: watch::Sender<bool>,
) -> Result<Response<ResponseBody>, ApiError> {
    authenticate(&parts.headers, &context.token)?;
    if context.shutdown_started.load(Ordering::SeqCst) {
        return Err(closed_error());
    }
    let target = parts
        .uri
        .path_and_query()
        .map(|target| target.as_str())
        .unwrap_or_default();
    // A query, an encoded path, an absolute-form target or an origin is not a transport this
    // daemon serves. The fragment is not checked: `http::Uri` drops it while parsing.
    if !target.starts_with('/')
        || target.contains('?')
        || target.contains('%')
        || parts.uri.scheme().is_some()
        || parts.uri.authority().is_some()
        || has_origin(&parts.headers)
    {
        return Err(ApiError {
            status: 400,
            code: "transport".into(),
        });
    }
    let method = parts.method.clone();
    if method != Method::GET && method != Method::POST {
        return Err(method_error());
    }
    // The body is the last part of the request the deadline covers: one that never arrives is
    // answered with a bare 408, without draining it.
    let value =
        match tokio::time::timeout(REQUEST_TIMEOUT, request_body(&parts.headers, &method, body))
            .await
        {
            Ok(value) => value?,
            Err(_) => return Ok(bare(StatusCode::REQUEST_TIMEOUT)),
        };
    if context.shutdown_started.load(Ordering::SeqCst) {
        return Err(closed_error());
    }
    if target == "/events" {
        if method != Method::GET {
            return Err(method_error());
        }
        return Ok(open_event_stream(context, cancel));
    }
    if target == "/shutdown" {
        if method != Method::POST {
            return Err(method_error());
        }
        fields(&value, &[])?;
        let result = context.shutdown().await;
        let response = json_response(StatusCode::OK, &result);
        context.finish();
        return Ok(response);
    }
    let value = route(&context.core, &method, target, &value).await?;
    Ok(json_response(StatusCode::OK, &value))
}

/// `openEventStream`: the subscription, the ready frame and the bounded queue of the stream.
fn open_event_stream(
    context: &Arc<ServerContext>,
    cancel: watch::Sender<bool>,
) -> Response<ResponseBody> {
    if context.stream_count() >= STREAM_CLIENTS {
        // The limit is a refusal, not a queue of waiting clients.
        return error_response(503, "stream-limit");
    }
    let active = Arc::new(AtomicBool::new(true));
    let (queue, receiver) = StreamQueue::new(STREAM_FRAMES, {
        let active = Arc::clone(&active);
        let cancel = cancel.clone();
        Arc::new(move |reason| {
            active.store(false, Ordering::SeqCst);
            if reason == StreamEnd::Overflow {
                // The queue overflowed: the connection is aborted, the frames are lost.
                cancel.send_replace(true);
            }
        })
    });
    let subscription = match context.core.subscribe({
        let queue = Arc::clone(&queue);
        Arc::new(move |event: &CoreEvent| {
            let frame = format!(
                "event: core\ndata: {}\n\n",
                serde_json::to_string(event).expect("a Core event is serializable")
            );
            queue.send(Bytes::from(frame));
        })
    }) {
        Ok(subscription) => subscription,
        Err(error) => return error_response(409, error.code.as_str()),
    };
    // The ready frame is the first one; the subscription is already in place.
    queue.send(Bytes::from_static(b"event: ready\ndata: {}\n\n"));
    let entry = Arc::new(StreamEntry {
        subscription,
        queue: Arc::clone(&queue),
        active,
    });
    let mut streams = context.locked();
    streams.retain(|entry| entry.active.load(Ordering::SeqCst));
    streams.push(Arc::clone(&entry));
    drop(streams);
    let body = SseBody {
        receiver,
        entry,
        failed: false,
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header("Connection", "close")
        .body(StreamBody::new(body).boxed())
        .expect("a valid event stream response")
}

/// The body of an event stream: the frames of the queue, in the order they were published.
struct SseBody {
    receiver: mpsc::Receiver<Bytes>,
    entry: Arc<StreamEntry>,
    failed: bool,
}

impl Stream for SseBody {
    type Item = Result<Frame<Bytes>, std::io::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(None);
        }
        match this.entry.queue.poll_frame(&mut this.receiver, cx) {
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(Frame::data(frame)))),
            Poll::Ready(Some(Err(error))) => {
                this.failed = true;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                this.failed = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for SseBody {
    fn drop(&mut self) {
        // The client is gone: the stream is over and the subscription ends with it.
        self.entry.active.store(false, Ordering::SeqCst);
        self.entry.subscription.unsubscribe();
    }
}

/// The JSON answer of a successful request.
///
/// Every answer closes its connection: keep-alive is off, and hyper does not write the header
/// itself, so a pooling client must not reuse a socket the daemon is about to close.
fn json_response<T: Serialize>(status: StatusCode, value: &T) -> Response<ResponseBody> {
    let body = serde_json::to_string(value).expect("a serializable answer");
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .header("Cache-Control", "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header("Connection", "close")
        .body(document(body))
        .expect("a valid JSON response")
}

/// A body that never fails.
fn document(text: String) -> ResponseBody {
    http_body_util::Full::new(Bytes::from(text))
        .map_err(|never: std::convert::Infallible| match never {})
        .boxed()
}

/// The JSON answer of a refused request; a private reason is never part of it.
fn error_response(status: u16, code: &str) -> Response<ResponseBody> {
    let body = serde_json::json!({ "error": { "code": code } }).to_string();
    let mut response = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header("Content-Type", "application/json")
        .header("Cache-Control", "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header("Connection", "close");
    if status == 401 {
        response = response.header("WWW-Authenticate", "Bearer");
    }
    response
        .body(document(body))
        .expect("a valid error response")
}

/// The answer of the HTTP parser itself: a bare status without a body.
fn bare(status: StatusCode) -> Response<ResponseBody> {
    Response::builder()
        .status(status)
        .header("Connection", "close")
        .body(document(String::new()))
        .expect("a valid bare response")
}

/// The body of a refused request is drained, so the answer can be written and the connection
/// closed without a reset.
async fn drain(body: &mut Incoming) {
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        while let Some(frame) = body.frame().await {
            if frame.is_err() {
                break;
            }
        }
    })
    .await;
}

/// `request.headers.origin` of TS is falsy when the header is empty: an empty `Origin:` is not a
/// refusal, any other value is. Several values are joined by Node into a non-empty string.
fn has_origin(headers: &hyper::HeaderMap) -> bool {
    let values = headers.get_all("origin");
    values.iter().count() > 1 || values.iter().any(|value| !value.is_empty())
}

fn closed_error() -> ApiError {
    ApiError {
        status: 503,
        code: "closed".into(),
    }
}

fn method_error() -> ApiError {
    ApiError {
        status: 405,
        code: "method".into(),
    }
}

/// `^[A-Za-z0-9_-]{32,256}$`: the token of the private config.
fn is_token(token: &str) -> bool {
    (32..=256).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}
