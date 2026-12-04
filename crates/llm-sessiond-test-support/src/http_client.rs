//! A dependency-free HTTP/JSON and SSE client: `test/api-client.mjs` over a plain TCP socket.
//!
//! The client speaks HTTP/1.1 itself, so the daemon tests read the wire as it is and do not
//! depend on a client library. It is also the base of the client crate of the port.

use std::fmt;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// How long a client waits for the evidence it asked for.
const EVIDENCE_DEADLINE: Duration = Duration::from_secs(15);

/// The client of one daemon.
#[derive(Clone, Debug)]
pub struct ApiClient {
    port: u16,
    token: String,
}

impl ApiClient {
    pub fn new(port: u16, token: impl Into<String>) -> Self {
        ApiClient {
            port,
            token: token.into(),
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// The base address of the daemon.
    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The request with the bearer token of the daemon.
    pub fn authorized(&self, spec: RequestSpec) -> RequestSpec {
        spec.with_header("Authorization", &format!("Bearer {}", self.token))
    }

    /// `request(path, body)`: the JSON answer of a request with the expected status.
    pub async fn request(&self, path: &str, body: Option<&Value>) -> Result<Value, ClientError> {
        self.request_status(path, body, 200).await
    }

    /// `request(path, body, status)`: the JSON answer, with the status asserted.
    pub async fn request_status(
        &self,
        path: &str,
        body: Option<&Value>,
        status: u16,
    ) -> Result<Value, ClientError> {
        let mut spec = match body {
            Some(body) => RequestSpec::post(path).with_json(body),
            None => RequestSpec::get(path),
        };
        spec = self.authorized(spec);
        let response = self.send(&spec).await?;
        if response.status != status {
            return Err(ClientError::Status {
                expected: status,
                actual: response.status,
                body: String::from_utf8_lossy(&response.body).into_owned(),
            });
        }
        serde_json::from_slice(&response.body)
            .map_err(|error| ClientError::Format(format!("{error}: {}", response.body.len())))
    }

    /// One request, sent as it is written down.
    pub async fn send(&self, spec: &RequestSpec) -> Result<HttpResponse, ClientError> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await?;
        let mut head = format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n",
            spec.method, spec.path, self.port
        );
        for (name, value) in &spec.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        if spec.chunked {
            head.push_str("Transfer-Encoding: chunked\r\n");
        } else if let Some(body) = &spec.body {
            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        head.push_str("Connection: close\r\n\r\n");
        stream.write_all(head.as_bytes()).await?;
        if let Some(body) = &spec.body {
            if spec.chunked {
                stream
                    .write_all(format!("{:x}\r\n", body.len()).as_bytes())
                    .await?;
                stream.write_all(body).await?;
                stream.write_all(b"\r\n0\r\n\r\n").await?;
            } else {
                stream.write_all(body).await?;
            }
        }
        stream.flush().await?;
        read_response(&mut stream).await
    }

    /// The event stream of the daemon; the ready frame is already read.
    pub async fn stream(&self) -> Result<EventStream, ClientError> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await?;
        let head = format!(
            "GET /events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nAccept: text/event-stream\r\n\r\n",
            self.port, self.token
        );
        stream.write_all(head.as_bytes()).await?;
        stream.flush().await?;
        let (status, headers, rest) = read_head(&mut stream).await?;
        if status != 200 {
            return Err(ClientError::Status {
                expected: 200,
                actual: status,
                body: String::new(),
            });
        }
        let content_type = header(&headers, "content-type").unwrap_or_default();
        if !content_type.starts_with("text/event-stream") {
            return Err(ClientError::Format(format!(
                "the event stream answered {content_type}"
            )));
        }
        let mut events = EventStream {
            stream,
            buffer: rest,
            chunked: header(&headers, "transfer-encoding")
                .is_some_and(|value| value.to_ascii_lowercase().contains("chunked")),
            text: String::new(),
            frames: Vec::new(),
            ended: false,
            failure: None,
        };
        events.next(|frame| frame.event == "ready").await?;
        Ok(events)
    }

    /// The event stream without reading its body: a consumer that stops reading.
    pub async fn open_events(&self) -> Result<RawStream, ClientError> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await?;
        let head = format!(
            "GET /events HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nAccept: text/event-stream\r\n\r\n",
            self.port, self.token
        );
        stream.write_all(head.as_bytes()).await?;
        stream.flush().await?;
        let (status, _headers, rest) = read_head(&mut stream).await?;
        Ok(RawStream {
            stream,
            buffer: rest,
            status,
        })
    }
}

/// One request, written down as it goes to the wire.
#[derive(Clone, Debug, Default)]
pub struct RequestSpec {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    /// The body is sent with a chunked transfer encoding.
    pub chunked: bool,
}

impl RequestSpec {
    pub fn new(method: &str, path: &str) -> Self {
        RequestSpec {
            method: method.to_owned(),
            path: path.to_owned(),
            headers: Vec::new(),
            body: None,
            chunked: false,
        }
    }

    pub fn get(path: &str) -> Self {
        RequestSpec::new("GET", path)
    }

    pub fn post(path: &str) -> Self {
        RequestSpec::new("POST", path)
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// A JSON body with the content type the daemon expects.
    pub fn with_json(mut self, body: &Value) -> Self {
        self.body = Some(serde_json::to_vec(body).unwrap());
        self.headers
            .push(("Content-Type".into(), "application/json".into()));
        self
    }

    pub fn chunked(mut self) -> Self {
        self.chunked = true;
        self
    }
}

/// The answer of one request.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// The value of one header, whatever its case.
    pub fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }
}

/// One frame of an event stream.
#[derive(Clone, Debug, PartialEq)]
pub struct SseEvent {
    pub event: String,
    pub data: Value,
}

/// The event stream of a daemon: the frames that arrived so far.
pub struct EventStream {
    stream: TcpStream,
    buffer: Vec<u8>,
    chunked: bool,
    text: String,
    frames: Vec<SseEvent>,
    ended: bool,
    failure: Option<String>,
}

impl EventStream {
    /// The frames that arrived so far.
    pub fn events(&self) -> &[SseEvent] {
        &self.frames
    }

    /// The next frame that matches; the deadline of the evidence is 15 seconds.
    pub async fn next(
        &mut self,
        predicate: impl Fn(&SseEvent) -> bool,
    ) -> Result<SseEvent, ClientError> {
        let deadline = tokio::time::Instant::now() + EVIDENCE_DEADLINE;
        loop {
            if let Some(frame) = self.frames.iter().find(|frame| predicate(frame)) {
                return Ok(frame.clone());
            }
            if let Some(failure) = &self.failure {
                return Err(ClientError::Stream(failure.clone()));
            }
            if self.ended {
                return Err(ClientError::Stream(
                    "the event stream ended before the evidence".into(),
                ));
            }
            tokio::time::timeout_at(deadline, self.read_more())
                .await
                .map_err(|_| ClientError::Deadline)??;
        }
    }

    /// Ends the stream: the daemon sees the client gone.
    pub fn close(self) {}

    async fn read_more(&mut self) -> Result<(), ClientError> {
        loop {
            let decoded = if self.chunked {
                self.decode_chunks()
            } else {
                std::mem::take(&mut self.buffer)
            };
            if !decoded.is_empty() {
                self.text.push_str(&String::from_utf8_lossy(&decoded));
                self.collect();
                return Ok(());
            }
            // Nothing complete yet: the wire has to deliver more.
            let mut chunk = [0u8; 8192];
            match self.stream.read(&mut chunk).await {
                Ok(0) => {
                    self.ended = true;
                    return Ok(());
                }
                Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
                Err(error) => {
                    self.failure = Some(error.to_string());
                    self.ended = true;
                    return Ok(());
                }
            }
        }
    }

    /// The body of a chunked answer, without the chunk headers.
    fn decode_chunks(&mut self) -> Vec<u8> {
        let mut decoded = Vec::new();
        loop {
            let Some(position) = find(&self.buffer, b"\r\n") else {
                break;
            };
            let line = String::from_utf8_lossy(&self.buffer[..position]).into_owned();
            let size = line
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned();
            let Ok(size) = usize::from_str_radix(&size, 16) else {
                break;
            };
            if self.buffer.len() < position + 2 + size + 2 {
                break;
            }
            decoded.extend_from_slice(&self.buffer[position + 2..position + 2 + size]);
            self.buffer.drain(..position + 2 + size + 2);
            if size == 0 {
                break;
            }
        }
        decoded
    }

    /// The frames of the text that arrived.
    fn collect(&mut self) {
        while let Some(position) = self.text.find("\n\n") {
            let frame = self.text[..position].to_owned();
            self.text = self.text[position + 2..].to_owned();
            let mut event = None;
            let mut data = None;
            for line in frame.split('\n') {
                if let Some(rest) = line.strip_prefix("event: ") {
                    event = Some(rest.to_owned());
                } else if let Some(rest) = line.strip_prefix("data: ") {
                    data = Some(rest.to_owned());
                }
            }
            let (Some(event), Some(data)) = (event, data) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            self.frames.push(SseEvent { event, data: value });
        }
    }
}

/// An event stream whose body is not read: a consumer that stops reading.
pub struct RawStream {
    stream: TcpStream,
    buffer: Vec<u8>,
    status: u16,
}

impl RawStream {
    pub fn status(&self) -> u16 {
        self.status
    }

    /// One piece of the body; an empty answer means the connection is over.
    pub async fn read_some(&mut self) -> Result<Vec<u8>, ClientError> {
        if !self.buffer.is_empty() {
            return Ok(std::mem::take(&mut self.buffer));
        }
        let mut chunk = [0u8; 8192];
        match self.stream.read(&mut chunk).await {
            Ok(0) => Ok(Vec::new()),
            Ok(read) => {
                self.buffer.extend_from_slice(&chunk[..read]);
                Ok(std::mem::take(&mut self.buffer))
            }
            Err(error) => Err(ClientError::Io(error.to_string())),
        }
    }

    /// The rest of the body; a closed or reset connection is the end of the stream.
    pub async fn read_to_end(&mut self) -> Result<Vec<u8>, ClientError> {
        let mut body = std::mem::take(&mut self.buffer);
        let mut chunk = [0u8; 8192];
        loop {
            match self.stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => body.extend_from_slice(&chunk[..read]),
                Err(_) => break,
            }
        }
        Ok(body)
    }

    pub fn close(self) {}
}

/// What the client could not do.
#[derive(Debug)]
pub enum ClientError {
    Io(String),
    Format(String),
    Status {
        expected: u16,
        actual: u16,
        body: String,
    },
    Stream(String),
    Deadline,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Io(detail) => write!(f, "the connection failed: {detail}"),
            ClientError::Format(detail) => write!(f, "the answer is not readable: {detail}"),
            ClientError::Status {
                expected,
                actual,
                body,
            } => write!(f, "expected the status {expected}, got {actual}: {body}"),
            ClientError::Stream(detail) => write!(f, "the event stream failed: {detail}"),
            ClientError::Deadline => f.write_str("the evidence deadline passed"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<std::io::Error> for ClientError {
    fn from(error: std::io::Error) -> Self {
        ClientError::Io(error.to_string())
    }
}

/// The status, the headers and the body of one answer.
async fn read_response(stream: &mut TcpStream) -> Result<HttpResponse, ClientError> {
    let (status, headers, mut body) = read_head(stream).await?;
    let chunked = header(&headers, "transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    if chunked {
        let mut decoder = ChunkedDecoder {
            buffer: std::mem::take(&mut body),
            finished: false,
        };
        body = decoder.decode();
        while !decoder.finished {
            let mut chunk = [0u8; 8192];
            match stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => {
                    decoder.buffer.extend_from_slice(&chunk[..read]);
                    body.extend_from_slice(&decoder.decode());
                }
                Err(error) => return Err(ClientError::Io(error.to_string())),
            }
        }
    } else if let Some(length) = header(&headers, "content-length").and_then(|v| v.parse().ok()) {
        while body.len() < length {
            let mut chunk = [0u8; 8192];
            match stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => body.extend_from_slice(&chunk[..read]),
                Err(error) => return Err(ClientError::Io(error.to_string())),
            }
        }
        body.truncate(length);
    } else {
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk).await {
                Ok(0) => break,
                Ok(read) => body.extend_from_slice(&chunk[..read]),
                Err(error) => return Err(ClientError::Io(error.to_string())),
            }
        }
    }
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

/// The head of one answer: the status line and the headers.
async fn read_head(
    stream: &mut TcpStream,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), ClientError> {
    let mut buffer = Vec::new();
    let head_end = loop {
        if let Some(position) = find(&buffer, b"\r\n\r\n") {
            break position + 4;
        }
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(ClientError::Io("the answer ended before its head".into()));
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse::<u16>().ok())
        .unwrap_or(0);
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    Ok((status, headers, buffer[head_end..].to_vec()))
}

/// The value of one header, whatever its case.
fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// The position of a byte sequence.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The body of a chunked answer.
struct ChunkedDecoder {
    buffer: Vec<u8>,
    finished: bool,
}

impl ChunkedDecoder {
    fn decode(&mut self) -> Vec<u8> {
        let mut decoded = Vec::new();
        loop {
            let Some(position) = find(&self.buffer, b"\r\n") else {
                break;
            };
            let line = String::from_utf8_lossy(&self.buffer[..position]).into_owned();
            let size = line.split(';').next().unwrap_or_default().trim().to_owned();
            let Ok(size) = usize::from_str_radix(&size, 16) else {
                break;
            };
            if self.buffer.len() < position + 2 + size + 2 {
                break;
            }
            decoded.extend_from_slice(&self.buffer[position + 2..position + 2 + size]);
            self.buffer.drain(..position + 2 + size + 2);
            if size == 0 {
                self.finished = true;
                break;
            }
        }
        decoded
    }
}
