//! `api-client.ts`: the HTTP/SSE transport of the CLI.
//!
//! One fresh loopback connection per call: no keep-alive reuse, no proxy, no redirect following,
//! no retry and no deadline for the answer.

use std::fmt;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

/// The daemon's per-stream byte budget also bounds an unfinished SSE frame.
const EVENT_BYTES: usize = 1_048_576;
/// How much of a body is read at once.
const READ_BYTES: usize = 8192;
/// The longest line of the chunked framing of a body.
const FRAMING_LINE_BYTES: usize = 8192;

/// Why a call failed; the CLI reports one fixed diagnostic and never the reason.
#[derive(Debug)]
pub enum TransportError {
    /// The connection, the answer or the output failed.
    Io(io::Error),
    /// The status line or the framing of the answer is not readable.
    Head,
    /// The answer redirects: the bearer token is never forwarded.
    Redirect,
    /// The content type is not the one of the answer.
    ContentType,
    /// The body is not valid UTF-8 or JSON.
    Body,
    /// An event frame is malformed, repeated or over the byte limit.
    Frame,
    /// The event stream ended before the ready frame or inside a frame.
    Incomplete,
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TransportError::Io(_) => "connection",
            TransportError::Head => "head",
            TransportError::Redirect => "redirect",
            TransportError::ContentType => "content type",
            TransportError::Body => "body",
            TransportError::Frame => "frame",
            TransportError::Incomplete => "incomplete stream",
        })
    }
}

impl std::error::Error for TransportError {}

impl From<io::Error> for TransportError {
    fn from(error: io::Error) -> Self {
        TransportError::Io(error)
    }
}

/// `callApi`: one request, its whole answer on `out` and the exit code of the status.
///
/// An event stream is forwarded as NDJSON while it arrives; every other answer is written as one
/// JSON line. A redirect, a wrong content type, an unreadable body or a broken stream is an error.
pub async fn call_api(
    port: u16,
    token: &str,
    method: &str,
    path: &str,
    payload: Option<&str>,
    events: bool,
    out: &mut (impl AsyncWrite + Unpin),
) -> Result<u8, TransportError> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n"
    );
    if let Some(payload) = payload {
        request.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;
    if let Some(payload) = payload {
        stream.write_all(payload.as_bytes()).await?;
    }
    stream.flush().await?;

    let (status, headers, prefix) = read_head(&mut stream).await?;
    if (300..400).contains(&status) {
        return Err(TransportError::Redirect);
    }
    let streaming = events && status == 200;
    let expected = if streaming {
        "text/event-stream"
    } else {
        "application/json"
    };
    if !content_type_matches(header(&headers, "content-type").as_deref(), expected) {
        return Err(TransportError::ContentType);
    }
    let mut body = Body::new(stream, prefix, &headers)?;
    if streaming {
        forward_events(&mut body, out).await?;
        return Ok(0);
    }
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes).await?;
    // The decoder of the TS client keeps a byte order mark in the text: it is not valid JSON.
    let text = String::from_utf8(bytes).map_err(|_| TransportError::Body)?;
    let value: Value = serde_json::from_str(&text).map_err(|_| TransportError::Body)?;
    write_output(out, &format!("{value}\n")).await?;
    Ok(if status == 200 { 0 } else { 1 })
}

/// `writeOutput`: written means the write completed and was flushed, output errors included.
pub async fn write_output(
    out: &mut (impl AsyncWrite + Unpin),
    text: &str,
) -> Result<(), TransportError> {
    out.write_all(text.as_bytes()).await?;
    out.flush().await?;
    Ok(())
}

/// `forwardEvents`: the frames of an event stream as NDJSON lines, in the order they arrive.
///
/// A frame is two lines and an empty one: `event: ready|core`, `data: <JSON object>`. The stream
/// starts with one `ready` frame carrying `{}` and never repeats it. Nothing is pulled from
/// `source` while a frame waits for its write, and a clean end on a frame boundary is a success.
pub async fn forward_events(
    mut source: impl AsyncRead + Unpin,
    out: &mut (impl AsyncWrite + Unpin),
) -> Result<(), TransportError> {
    let mut decoder = Utf8Decoder::default();
    let mut buffer: Vec<u8> = Vec::new();
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut frame_bytes = 0usize;
    let mut ready = false;
    let mut chunk = [0u8; READ_BYTES];
    loop {
        let read = source.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        // An invalid byte fails at once, before any frame of this chunk is written.
        decoder.push(&chunk[..read])?;
        buffer.extend_from_slice(&chunk[..read]);
        let mut start = 0;
        while let Some(offset) = buffer[start..].iter().position(|byte| *byte == b'\n') {
            let end = start + offset;
            let mut line = &buffer[start..end];
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            start = end + 1;
            frame_bytes += line.len() + 1;
            if frame_bytes > EVENT_BYTES {
                return Err(TransportError::Frame);
            }
            if !line.is_empty() {
                lines.push(line.to_vec());
                continue;
            }
            if lines.len() != 2 {
                return Err(TransportError::Frame);
            }
            let event = match lines[0].as_slice() {
                b"event: ready" => "ready",
                b"event: core" => "core",
                _ => return Err(TransportError::Frame),
            };
            let data = lines[1]
                .strip_prefix(b"data: ")
                .ok_or(TransportError::Frame)?;
            let data = std::str::from_utf8(data).map_err(|_| TransportError::Body)?;
            let data: Value = serde_json::from_str(data).map_err(|_| TransportError::Frame)?;
            let object = data.as_object().ok_or(TransportError::Frame)?;
            if (!ready && event != "ready")
                || (ready && event == "ready")
                || (event == "ready" && !object.is_empty())
            {
                return Err(TransportError::Frame);
            }
            ready = true;
            write_output(out, &format!("{{\"event\":\"{event}\",\"data\":{data}}}\n")).await?;
            lines.clear();
            frame_bytes = 0;
        }
        buffer.drain(..start);
        if frame_bytes + buffer.len() > EVENT_BYTES {
            return Err(TransportError::Frame);
        }
    }
    decoder.finish()?;
    if !ready || !buffer.is_empty() || !lines.is_empty() {
        return Err(TransportError::Incomplete);
    }
    Ok(())
}

/// A strict streaming UTF-8 decoder: an invalid byte fails at once, an unfinished sequence at the
/// end of the stream. The text itself is never needed: lines are cut at the ASCII line feed.
#[derive(Default)]
struct Utf8Decoder {
    /// The bytes of the sequence that is not complete yet.
    pending: [u8; 4],
    len: usize,
    /// The length of the sequence that is being read.
    width: usize,
}

impl Utf8Decoder {
    fn push(&mut self, chunk: &[u8]) -> Result<(), TransportError> {
        for &byte in chunk {
            if self.len == 0 {
                self.width = match byte {
                    0x00..=0x7F => continue,
                    0xC2..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    0xF0..=0xF4 => 4,
                    _ => return Err(TransportError::Body),
                };
                self.pending[0] = byte;
                self.len = 1;
                continue;
            }
            let (lowest, highest) = match (self.len, self.pending[0]) {
                // No overlong form, no surrogate and nothing above U+10FFFF.
                (1, 0xE0) => (0xA0, 0xBF),
                (1, 0xED) => (0x80, 0x9F),
                (1, 0xF0) => (0x90, 0xBF),
                (1, 0xF4) => (0x80, 0x8F),
                _ => (0x80, 0xBF),
            };
            if !(lowest..=highest).contains(&byte) {
                return Err(TransportError::Body);
            }
            self.pending[self.len] = byte;
            self.len += 1;
            if self.len == self.width {
                self.len = 0;
            }
        }
        Ok(())
    }

    fn finish(&self) -> Result<(), TransportError> {
        if self.len == 0 {
            Ok(())
        } else {
            Err(TransportError::Body)
        }
    }
}

/// Node's default `maxHeaderSize`: a larger head is a transport failure, never a slow read.
const HEAD_LIMIT: usize = 16_384;

/// The status, the headers and the bytes of the body that were read together with the head.
async fn read_head(
    stream: &mut TcpStream,
) -> Result<(u16, Vec<(String, String)>, Vec<u8>), TransportError> {
    let mut buffer = Vec::new();
    let mut scanned = 0;
    let end = loop {
        if let Some(position) = find(&buffer[scanned..], b"\r\n\r\n") {
            let end = scanned + position + 4;
            if end > HEAD_LIMIT {
                return Err(TransportError::Head);
            }
            break end;
        }
        if buffer.len() > HEAD_LIMIT {
            return Err(TransportError::Head);
        }
        // The terminator may straddle two reads; only the last three bytes stay unscanned.
        scanned = buffer.len().saturating_sub(3);
        let mut chunk = [0u8; 4096];
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Err(TransportError::Head);
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or(TransportError::Head)?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    Ok((status, headers, buffer[end..].to_vec()))
}

/// The value of one header, whatever its case; repeated values are joined like Node joins them.
fn header(headers: &[(String, String)], name: &str) -> Option<String> {
    let values: Vec<&str> = headers
        .iter()
        .filter(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .collect();
    if values.is_empty() {
        None
    } else {
        Some(values.join(", "))
    }
}

/// `^<expected>(?:\s*;\s*charset=utf-8)?$`, whatever the case.
fn content_type_matches(value: Option<&str>, expected: &str) -> bool {
    let Some(value) = value else {
        return false;
    };
    let bytes = value.as_bytes();
    if bytes.len() < expected.len()
        || !bytes[..expected.len()].eq_ignore_ascii_case(expected.as_bytes())
    {
        return false;
    }
    // The prefix matched an ASCII name: the rest starts at a character boundary.
    let rest = value[expected.len()..].trim_start();
    if rest.is_empty() {
        return true;
    }
    let Some(parameters) = rest.strip_prefix(';') else {
        return false;
    };
    parameters
        .trim_start()
        .eq_ignore_ascii_case("charset=utf-8")
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn unexpected_eof() -> io::Error {
    io::Error::from(io::ErrorKind::UnexpectedEof)
}

fn invalid_framing() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
}

/// The body of one answer: a fixed length, chunked frames or everything up to the end of the
/// connection. An answer that ends inside its framing is an error, never a short body.
struct Body {
    stream: TcpStream,
    /// The bytes of the body that were read together with the head.
    prefix: Vec<u8>,
    position: usize,
    kind: BodyKind,
}

enum BodyKind {
    Length(usize),
    Chunked(ChunkState),
    Eof,
}

enum ChunkState {
    /// The size line of the next chunk is being read.
    Size(Vec<u8>),
    /// How many bytes of the chunk are left.
    Data(usize),
    /// The end of a chunk is being read.
    Gap,
    /// The trailers after the last chunk are being read.
    Trailer(Vec<u8>),
    /// The body is over.
    Done,
}

impl Body {
    fn new(
        stream: TcpStream,
        prefix: Vec<u8>,
        headers: &[(String, String)],
    ) -> Result<Body, TransportError> {
        let chunked = header(headers, "transfer-encoding")
            .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
        let kind = if chunked {
            BodyKind::Chunked(ChunkState::Size(Vec::new()))
        } else if let Some(length) = header(headers, "content-length") {
            BodyKind::Length(length.parse().map_err(|_| TransportError::Head)?)
        } else {
            BodyKind::Eof
        };
        Ok(Body {
            stream,
            prefix,
            position: 0,
            kind,
        })
    }
}

impl AsyncRead for Body {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let Body {
            stream,
            prefix,
            position,
            kind,
        } = self.get_mut();
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            match kind {
                BodyKind::Length(left) => {
                    if *left == 0 {
                        return Poll::Ready(Ok(()));
                    }
                    let before = out.filled().len();
                    ready!(poll_raw(stream, prefix, position, cx, out))?;
                    let read = out.filled().len() - before;
                    if read == 0 {
                        return Poll::Ready(Err(unexpected_eof()));
                    }
                    *left -= read;
                    return Poll::Ready(Ok(()));
                }
                BodyKind::Eof => {
                    ready!(poll_raw(stream, prefix, position, cx, out))?;
                    return Poll::Ready(Ok(()));
                }
                BodyKind::Chunked(state) => match state {
                    ChunkState::Done => return Poll::Ready(Ok(())),
                    ChunkState::Size(line) => {
                        match ready!(poll_byte(stream, prefix, position, cx))? {
                            None => return Poll::Ready(Err(unexpected_eof())),
                            Some(b'\n') => {
                                let text = String::from_utf8_lossy(line);
                                let size = text.split(';').next().unwrap_or_default().trim();
                                let size = usize::from_str_radix(size, 16)
                                    .map_err(|_| invalid_framing())?;
                                *state = if size == 0 {
                                    ChunkState::Trailer(Vec::new())
                                } else {
                                    ChunkState::Data(size)
                                };
                            }
                            Some(byte) => {
                                line.push(byte);
                                if line.len() > FRAMING_LINE_BYTES {
                                    return Poll::Ready(Err(invalid_framing()));
                                }
                            }
                        }
                    }
                    ChunkState::Data(left) => {
                        if *left == 0 {
                            *state = ChunkState::Gap;
                            continue;
                        }
                        let wanted = (*left).min(out.remaining()).min(READ_BYTES);
                        let mut chunk = vec![0u8; wanted];
                        let mut buffer = ReadBuf::new(&mut chunk);
                        ready!(poll_raw(stream, prefix, position, cx, &mut buffer))?;
                        let read = buffer.filled().len();
                        if read == 0 {
                            return Poll::Ready(Err(unexpected_eof()));
                        }
                        out.put_slice(buffer.filled());
                        *left -= read;
                        return Poll::Ready(Ok(()));
                    }
                    ChunkState::Gap => match ready!(poll_byte(stream, prefix, position, cx))? {
                        None => return Poll::Ready(Err(unexpected_eof())),
                        Some(b'\n') => *state = ChunkState::Size(Vec::new()),
                        Some(_) => {}
                    },
                    ChunkState::Trailer(line) => {
                        match ready!(poll_byte(stream, prefix, position, cx))? {
                            None => return Poll::Ready(Err(unexpected_eof())),
                            Some(b'\n') => {
                                if line.iter().all(|byte| *byte == b'\r') {
                                    *state = ChunkState::Done;
                                } else {
                                    line.clear();
                                }
                            }
                            Some(byte) => {
                                line.push(byte);
                                if line.len() > FRAMING_LINE_BYTES {
                                    return Poll::Ready(Err(invalid_framing()));
                                }
                            }
                        }
                    }
                },
            }
        }
    }
}

/// Reads from the bytes that came with the head first, then from the connection.
fn poll_raw(
    stream: &mut TcpStream,
    prefix: &[u8],
    position: &mut usize,
    cx: &mut Context<'_>,
    out: &mut ReadBuf<'_>,
) -> Poll<io::Result<()>> {
    if *position < prefix.len() {
        let available = &prefix[*position..];
        let take = available.len().min(out.remaining());
        out.put_slice(&available[..take]);
        *position += take;
        return Poll::Ready(Ok(()));
    }
    Pin::new(stream).poll_read(cx, out)
}

/// One byte of the body or of its framing; `None` at the end of the connection.
fn poll_byte(
    stream: &mut TcpStream,
    prefix: &[u8],
    position: &mut usize,
    cx: &mut Context<'_>,
) -> Poll<io::Result<Option<u8>>> {
    let mut byte = [0u8; 1];
    let mut buffer = ReadBuf::new(&mut byte);
    ready!(poll_raw(stream, prefix, position, cx, &mut buffer))?;
    Poll::Ready(Ok(buffer.filled().first().copied()))
}
