//! The admission of one request: `daemon-request.ts`.
//!
//! The bearer token is compared in constant time, and the body is read before the Core is
//! touched: a malformed, oversized or wrongly typed body never reaches a session.

use bytes::BytesMut;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, TRANSFER_ENCODING};
use hyper::{HeaderMap, Method};
use llm_sessiond_api::{ApiError, BODY_LIMIT, record};
use serde_json::{Map, Value};

/// `authenticate`: exactly one `Authorization: Bearer <token>` header.
///
/// A repeated header is a refusal, not a choice of one of them: the count is checked before the
/// value, and the value is compared in constant time.
pub fn authenticate(headers: &HeaderMap, token: &str) -> Result<(), ApiError> {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let header = values
        .next()
        .map(|value| value.to_str().unwrap_or_default())
        .unwrap_or_default();
    let count = headers.get_all(AUTHORIZATION).iter().count();
    let supplied = bearer_token(header);
    let expected = token.as_bytes();
    if count != 1 || supplied.len() != expected.len() || !constant_time_eq(supplied, expected) {
        return Err(ApiError {
            status: 401,
            code: "auth".into(),
        });
    }
    Ok(())
}

/// `requestBody`: the declared and the actual body limits, the content type and the JSON object.
///
/// The body is left unread when the request is refused before it, so the caller can drain it.
pub async fn request_body(
    headers: &HeaderMap,
    method: &Method,
    body: &mut Incoming,
) -> Result<Map<String, Value>, ApiError> {
    if let Some(length) = headers.get(CONTENT_LENGTH) {
        let length = length.to_str().unwrap_or_default();
        if length.is_empty() || !length.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(too_large());
        }
        if length.parse::<usize>().unwrap_or(usize::MAX) > BODY_LIMIT {
            return Err(too_large());
        }
    }
    if method == Method::GET {
        if headers.contains_key(TRANSFER_ENCODING) {
            return Err(schema_error());
        }
        if declared_length(headers) != 0 {
            return Err(schema_error());
        }
        return Ok(Map::new());
    }
    if !is_json_content_type(headers) {
        return Err(ApiError {
            status: 415,
            code: "content-type".into(),
        });
    }
    let mut buffer = BytesMut::new();
    loop {
        let frame = match body.frame().await {
            Some(Ok(frame)) => frame,
            Some(Err(_)) => {
                return Err(ApiError {
                    status: 400,
                    code: "transport".into(),
                });
            }
            None => break,
        };
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if buffer.len() + data.len() > BODY_LIMIT {
            return Err(too_large());
        }
        buffer.extend_from_slice(&data);
    }
    let text = std::str::from_utf8(&buffer).map_err(|_| json_error())?;
    let value: Value = serde_json::from_str(text).map_err(|_| json_error())?;
    Ok(record(&value)?.clone())
}

/// The token of a `Bearer` header, or nothing when the header is not one.
fn bearer_token(header: &str) -> &[u8] {
    let bytes = header.as_bytes();
    if bytes.len() < 7 || !bytes[..6].eq_ignore_ascii_case(b"Bearer") || bytes[6] != b' ' {
        return &[];
    }
    let token = &bytes[7..];
    if !(32..=256).contains(&token.len()) {
        return &[];
    }
    if !token
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return &[];
    }
    token
}

/// A comparison whose time does not depend on the first differing byte.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

/// `^application/json(?:\s*;\s*charset=utf-8)?$`, case-insensitive.
fn is_json_content_type(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(CONTENT_TYPE).iter();
    let Some(value) = values.next() else {
        return false;
    };
    // A repeated header is joined by Node and never matches the pattern.
    if values.next().is_some() {
        return false;
    }
    let Ok(value) = value.to_str() else {
        return false;
    };
    let Some(rest) = strip_prefix_ci(value, "application/json") else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    let rest = rest.trim_start_matches(char::is_whitespace);
    let Some(rest) = rest.strip_prefix(';') else {
        return false;
    };
    let rest = rest.trim_start_matches(char::is_whitespace);
    let Some(rest) = strip_prefix_ci(rest, "charset=utf-8") else {
        return false;
    };
    rest.is_empty()
}

fn strip_prefix_ci<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let (head, tail) = value.split_at_checked(prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(tail)
    } else {
        None
    }
}

fn declared_length(headers: &HeaderMap) -> usize {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0)
}

fn schema_error() -> ApiError {
    ApiError {
        status: 400,
        code: "schema".into(),
    }
}

fn json_error() -> ApiError {
    ApiError {
        status: 400,
        code: "json".into(),
    }
}

fn too_large() -> ApiError {
    ApiError {
        status: 413,
        code: "body-too-large".into(),
    }
}
