// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 PADL Software Pty Ltd

//! A minimal HTTP/1.x codec: one request head in (parsed by `httparse`), one complete
//! response out.

use std::fmt;

const MAX_HEADERS: usize = 64;

/// A parsed request head, borrowing from the receive buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request<'a> {
    pub method: &'a str,
    /// The request-target as sent, query included.
    pub target: &'a str,
}

/// A complete request head and the octets the whole request occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parsed<'a> {
    pub request: Request<'a>,
    /// Head length.
    pub head_length: usize,
    /// Content-Length of the body following the head.
    pub body_length: usize,
}

impl Parsed<'_> {
    /// Octets of head plus body.
    #[must_use]
    pub fn length(&self) -> usize {
        self.head_length.saturating_add(self.body_length)
    }
}

/// Why a request head could not be parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// The head is not complete yet.
    Incomplete,
    /// Not an HTTP/1.x request head.
    Malformed,
    /// More header fields than the server accepts.
    TooManyHeaders,
    /// An HTTP version other than 1.0 or 1.1.
    UnsupportedVersion,
    /// A Transfer-Encoding body, which no route accepts.
    UnsupportedTransferEncoding,
}

impl ParseError {
    /// The response for an unparseable request; None while it may yet complete.
    #[must_use]
    pub fn status(self) -> Option<Status> {
        match self {
            Self::Incomplete => None,
            Self::Malformed => Some(Status::BadRequest),
            Self::TooManyHeaders => Some(Status::RequestHeaderFieldsTooLarge),
            Self::UnsupportedVersion => Some(Status::HttpVersionNotSupported),
            Self::UnsupportedTransferEncoding => Some(Status::NotImplemented),
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Incomplete => "incomplete request",
            Self::Malformed => "malformed request",
            Self::TooManyHeaders => "too many header fields",
            Self::UnsupportedVersion => "unsupported HTTP version",
            Self::UnsupportedTransferEncoding => "unsupported transfer encoding",
        })
    }
}

impl std::error::Error for ParseError {}

/// Parses the request head at the start of `buf`; any bytes after the request are left.
///
/// # Errors
/// `Incomplete` until the blank line arrives, otherwise why the head is unacceptable.
pub fn parse_request(buf: &[u8]) -> Result<Parsed<'_>, ParseError> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    let head_length = match request.parse(buf) {
        Ok(httparse::Status::Complete(length)) => length,
        Ok(httparse::Status::Partial) => return Err(ParseError::Incomplete),
        Err(httparse::Error::TooManyHeaders) => return Err(ParseError::TooManyHeaders),
        Err(httparse::Error::Version) => return Err(ParseError::UnsupportedVersion),
        Err(_) => return Err(ParseError::Malformed),
    };
    let (Some(method), Some(target)) = (request.method, request.path) else {
        return Err(ParseError::Malformed);
    };
    let mut body_length = None;
    for header in request.headers.iter() {
        if header.name.eq_ignore_ascii_case("content-length") {
            let value = header.value.trim_ascii();
            let length = std::str::from_utf8(value)
                .ok()
                .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|v| v.parse::<usize>().ok())
                .ok_or(ParseError::Malformed)?;
            if body_length.is_some_and(|previous| previous != length) {
                return Err(ParseError::Malformed);
            }
            body_length = Some(length);
        } else if header.name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(ParseError::UnsupportedTransferEncoding);
        }
    }
    Ok(Parsed {
        request: Request { method, target },
        head_length,
        body_length: body_length.unwrap_or(0),
    })
}

/// The response statuses the server produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    BadRequest,
    NotFound,
    ContentTooLarge,
    RequestHeaderFieldsTooLarge,
    InternalServerError,
    NotImplemented,
    HttpVersionNotSupported,
}

impl Status {
    #[must_use]
    pub fn code(self) -> u16 {
        match self {
            Self::Ok => 200,
            Self::BadRequest => 400,
            Self::NotFound => 404,
            Self::ContentTooLarge => 413,
            Self::RequestHeaderFieldsTooLarge => 431,
            Self::InternalServerError => 500,
            Self::NotImplemented => 501,
            Self::HttpVersionNotSupported => 505,
        }
    }

    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::BadRequest => "Bad Request",
            Self::NotFound => "Not Found",
            Self::ContentTooLarge => "Content Too Large",
            Self::RequestHeaderFieldsTooLarge => "Request Header Fields Too Large",
            Self::InternalServerError => "Internal Server Error",
            Self::NotImplemented => "Not Implemented",
            Self::HttpVersionNotSupported => "HTTP Version Not Supported",
        }
    }
}

/// A complete response; the connection always closes after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: Status,
    /// A JSON body, or none.
    pub body: Option<Vec<u8>>,
}

impl Response {
    #[must_use]
    pub fn json(body: Vec<u8>) -> Self {
        Self {
            status: Status::Ok,
            body: Some(body),
        }
    }

    /// A status with an empty body.
    #[must_use]
    pub fn empty(status: Status) -> Self {
        Self { status, body: None }
    }

    /// The status line and headers (sorted, as FlyingFox wrote them).
    #[must_use]
    pub fn head(&self) -> Vec<u8> {
        let content_type = if self.body.is_some() {
            "Content-Type: application/json\r\n"
        } else {
            ""
        };
        format!(
            "HTTP/1.1 {} {}\r\nConnection: close\r\nContent-Length: {}\r\n{content_type}\r\n",
            self.status.code(),
            self.status.reason(),
            self.body.as_ref().map_or(0, Vec::len),
        )
        .into_bytes()
    }

    /// Appends the head and body.
    pub fn serialize(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.head());
        out.extend_from_slice(self.body.as_deref().unwrap_or_default());
    }
}

/// Splits a request-target's path into percent-decoded segments, dropping the query,
/// empty and `.` segments and resolving `..`; None if not valid UTF-8 once decoded.
#[must_use]
pub fn path_segments(target: &str) -> Option<Vec<String>> {
    let path = target.split(['?', '#']).next().unwrap_or_default();
    let mut segments: Vec<String> = Vec::new();
    for raw in path.split('/') {
        let segment = percent_decode(raw)?;
        match segment.as_str() {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(segment),
        }
    }
    Some(segments)
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `%XX` escapes decoded; None for a bad escape or non-UTF-8 result.
#[must_use]
pub fn percent_decode(s: &str) -> Option<String> {
    if !s.contains('%') {
        return Some(s.to_owned());
    }
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hi = hex_value(bytes.next()?)?;
            let lo = hex_value(bytes.next()?)?;
            out.push(hi << 4 | lo);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_simple_get() {
        let buf = b"GET /api/avb/mrp HTTP/1.1\r\nHost: x\r\n\r\n";
        let parsed = parse_request(buf).unwrap();
        assert_eq!(parsed.request.method, "GET");
        assert_eq!(parsed.request.target, "/api/avb/mrp");
        assert_eq!(parsed.length(), buf.len());
    }

    #[test]
    fn bare_line_feeds_and_leading_blank_lines_are_tolerated() {
        // RFC 9112 2.2 allows both
        assert_eq!(
            parse_request(b"GET / HTTP/1.1\n\n").unwrap().head_length,
            16
        );
        let parsed = parse_request(b"\r\nGET /x HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!((parsed.request.target, parsed.head_length), ("/x", 21));
        assert_eq!(parse_request(b"\r\n\r\n"), Err(ParseError::Incomplete));
    }

    #[test]
    fn partial_heads_are_incomplete() {
        let buf = b"GET /api/avb/mrp HTTP/1.1\r\nHost: x\r\n\r\n";
        for n in 0..buf.len() {
            assert_eq!(parse_request(&buf[..n]), Err(ParseError::Incomplete), "{n}");
        }
    }

    #[test]
    fn pipelined_requests_parse_one_at_a_time() {
        let buf = b"GET /a HTTP/1.1\r\n\r\nGET /b HTTP/1.1\r\n\r\n";
        let first = parse_request(buf).unwrap();
        assert_eq!(first.request.target, "/a");
        let second = parse_request(&buf[first.length()..]).unwrap();
        assert_eq!(second.request.target, "/b");
    }

    #[test]
    fn content_length_counts_the_body() {
        let buf = b"GET / HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello";
        let parsed = parse_request(buf).unwrap();
        assert_eq!(parsed.body_length, 5);
        assert_eq!(parsed.length(), buf.len());
        assert_eq!(
            parse_request(b"GET / HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\n"),
            Err(ParseError::Malformed)
        );
        assert_eq!(
            parse_request(b"GET / HTTP/1.1\r\nContent-Length: +5\r\n\r\n"),
            Err(ParseError::Malformed)
        );
        assert_eq!(
            parse_request(b"GET / HTTP/1.1\r\nContent-Length: 99999999999999999999999\r\n\r\n"),
            Err(ParseError::Malformed)
        );
    }

    #[test]
    fn rejects_malformed_heads() {
        for buf in [
            &b"GET /\r\n\r\n"[..],
            b"GET  / HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1 x\r\n\r\n",
            b"G\x01T / HTTP/1.1\r\n\r\n",
            b"GET /\x7f HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nNoColon\r\n\r\n",
            b"GET / HTTP/1.1\r\nBad Name: x\r\n\r\n",
            b"GET /\xff HTTP/1.1\r\n\r\n",
        ] {
            assert_eq!(parse_request(buf), Err(ParseError::Malformed), "{buf:?}");
        }
        for buf in [&b"GET / HTTP/2.0\r\n\r\n"[..], b"GET / FTP/1.1\r\n\r\n"] {
            assert_eq!(
                parse_request(buf),
                Err(ParseError::UnsupportedVersion),
                "{buf:?}"
            );
        }
        assert_eq!(
            parse_request(b"GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n"),
            Err(ParseError::UnsupportedTransferEncoding)
        );
        let many = format!(
            "GET / HTTP/1.1\r\n{}\r\n",
            "A: b\r\n".repeat(MAX_HEADERS + 1)
        );
        assert_eq!(
            parse_request(many.as_bytes()),
            Err(ParseError::TooManyHeaders)
        );
    }

    #[test]
    fn never_panics_on_arbitrary_bytes() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let alphabet = b"GET /\r\n:HTP1.0%a\x00\xff";
        for _ in 0..20_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let len = usize::try_from(seed % 48).unwrap();
            let buf: Vec<u8> = (0..len)
                .map(|i| alphabet[usize::try_from((seed >> (i % 60)) % 16).unwrap()])
                .collect();
            let _ = parse_request(&buf);
            if let Ok(s) = std::str::from_utf8(&buf) {
                let _ = path_segments(s);
            }
        }
    }

    #[test]
    fn decodes_paths() {
        assert_eq!(
            path_segments("/api//avb/./x/../mrp/?q=1").unwrap(),
            ["api", "avb", "mrp"]
        );
        assert_eq!(path_segments("/port/lan%300").unwrap(), ["port", "lan00"]);
        assert_eq!(path_segments("/a%2Fb").unwrap(), ["a/b"]);
        assert_eq!(path_segments("/caf%C3%A9").unwrap(), ["café"]);
        assert_eq!(path_segments("/../..").unwrap(), Vec::<String>::new());
        assert!(path_segments("/%zz").is_none());
        assert!(path_segments("/%4").is_none());
        assert!(path_segments("/%ff").is_none());
    }

    #[test]
    fn serializes_responses() {
        let mut out = Vec::new();
        Response::json(b"true".to_vec()).serialize(&mut out);
        assert_eq!(
            out,
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 4\r\n\
              Content-Type: application/json\r\n\r\ntrue"
        );
        out.clear();
        Response::empty(Status::NotFound).serialize(&mut out);
        assert_eq!(
            out,
            b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        );
    }
}
