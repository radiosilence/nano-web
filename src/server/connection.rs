//! HTTP/1.1 over one connection. Every response but the health check is
//! written out ahead of time, so answering a request is a parse, a lookup and
//! one vectored write of the head, the date and the body.

use bytes::{Buf, Bytes, BytesMut};
use std::cell::RefCell;
use std::mem::MaybeUninit;
use std::ops::Range;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{Duration, Instant, timeout, timeout_at};
use tracing::{debug, info, warn};

use super::{AppState, Limits};
use crate::response_buffer::{etag_matches, head};

/// The longest request head read; a longer one is answered 431.
const MAX_HEAD: usize = 64 << 10;
/// The most header fields a request may carry; more are answered 431.
const MAX_HEADERS: usize = 100;
/// How long, and for how many bytes, a connection closed with request data
/// unread is read from before the socket is dropped: dropping it with data
/// unread resets the connection, and the reset can destroy the response before
/// the client reads it.
const LINGER: Duration = Duration::from_secs(1);
const LINGER_BYTES: usize = 1 << 20;

const BAD_REQUEST: Response = Response::fixed(
    400,
    "HTTP/1.1 400 Bad Request\r\ncontent-length: 11\r\n",
    "Bad Request",
);
const NOT_FOUND: Response = Response::fixed(
    404,
    "HTTP/1.1 404 Not Found\r\ncontent-length: 9\r\n",
    "Not Found",
);
const METHOD_NOT_ALLOWED: Response = Response::fixed(
    405,
    "HTTP/1.1 405 Method Not Allowed\r\nallow: GET, HEAD\r\ncontent-length: 18\r\n",
    "Method Not Allowed",
);
const HEAD_TOO_LARGE: Response = Response::fixed(
    431,
    "HTTP/1.1 431 Request Header Fields Too Large\r\ncontent-length: 31\r\n",
    "Request Header Fields Too Large",
);

struct Response {
    status: u16,
    /// Status line and header fields, each ending in CRLF.
    head: Bytes,
    body: Bytes,
}

impl Response {
    const fn fixed(status: u16, head: &'static str, body: &'static str) -> Self {
        Self {
            status,
            head: Bytes::from_static(head.as_bytes()),
            body: Bytes::from_static(body.as_bytes()),
        }
    }
}

/// What a request head says, as ranges into the buffer it was read into.
struct Request {
    /// The head's length, after which the next request starts.
    len: usize,
    method: Method,
    /// The target's path, without a query or an absolute-form scheme and host.
    path: Range<usize>,
    accept_encoding: Option<Range<usize>>,
    if_none_match: Option<Range<usize>>,
    http_10: bool,
    keep_alive: bool,
    /// Whether a body follows the head. Bodies are never read: the connection
    /// closes after the response.
    body: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Method {
    Get,
    Head,
    Other,
}

impl Method {
    fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Other => "other",
        }
    }
}

enum Parsed {
    Complete(Request),
    Partial,
    Invalid(Response),
}

/// Serves requests on `stream` until the client closes it, it sits idle for
/// the header timeout, a request ends it, or the sender of `stop` is dropped
/// while no request is in progress.
pub(super) async fn serve(
    mut stream: TcpStream,
    state: Arc<AppState>,
    limits: Limits,
    mut stop: watch::Receiver<()>,
) {
    let probe = stop.clone();
    // Waits for the stop signal across every read rather than registering
    // anew for each.
    let mut stopping = std::pin::pin!(stop.changed());
    // Send each response as soon as it is written. Under Nagle's algorithm a
    // short segment waits while an earlier one is unacknowledged, and clients
    // delay that ACK by tens of milliseconds.
    if let Err(e) = stream.set_nodelay(true) {
        debug!("Failed to set TCP_NODELAY: {e}");
    }
    let mut buf = BytesMut::with_capacity(4096);
    loop {
        let deadline = Instant::now() + limits.header_read;
        let request = loop {
            if !buf.is_empty() {
                match parse(&buf) {
                    // A read can complete a head that has grown past the limit.
                    Parsed::Complete(request) if request.len > MAX_HEAD => {
                        let _ = send(&mut stream, HEAD_TOO_LARGE, Connection::Close, false).await;
                        return linger(stream).await;
                    }
                    Parsed::Complete(request) => break request,
                    Parsed::Invalid(response) => {
                        let _ = send(&mut stream, response, Connection::Close, false).await;
                        return linger(stream).await;
                    }
                    Parsed::Partial if buf.len() >= MAX_HEAD => {
                        let _ = send(&mut stream, HEAD_TOO_LARGE, Connection::Close, false).await;
                        return linger(stream).await;
                    }
                    Parsed::Partial => {}
                }
            }
            if buf.capacity() - buf.len() < 1024 {
                buf.reserve(4096);
            }
            let read = if buf.is_empty() {
                tokio::select! {
                    read = timeout_at(deadline, stream.read_buf(&mut buf)) => read,
                    _ = &mut stopping => return,
                }
            } else {
                timeout_at(deadline, stream.read_buf(&mut buf)).await
            };
            match read {
                Ok(Ok(0)) | Err(_) => return,
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    debug!("Read failed: {e}");
                    return;
                }
            }
        };

        if state.config.dev && request.method != Method::Other {
            reload(&state, path(&buf, &request)).await;
        }
        let response = respond(&state, &buf, &request);
        if state.config.log_requests {
            info!(
                method = request.method.as_str(),
                path = path(&buf, &request),
                status = response.status,
                "request"
            );
        }

        let close = !request.keep_alive || request.body || probe.has_changed().is_err();
        let connection = if close {
            Connection::Close
        } else if request.http_10 {
            Connection::KeepAlive
        } else {
            Connection::Default
        };
        if let Err(e) = send(
            &mut stream,
            response,
            connection,
            request.method == Method::Head,
        )
        .await
        {
            debug!("Write failed: {e}");
            return;
        }
        if close {
            // Pipelined requests or a body may still be unread.
            return linger(stream).await;
        }
        buf.advance(request.len);
    }
}

/// The request's path; `/` for an absolute-form target with none.
fn path<'a>(buf: &'a [u8], request: &Request) -> &'a str {
    match std::str::from_utf8(&buf[request.path.clone()]).unwrap_or_default() {
        "" => "/",
        path => path,
    }
}

fn header<'a>(buf: &'a [u8], range: Option<&Range<usize>>) -> Option<&'a [u8]> {
    range.map(|range| &buf[range.clone()])
}

fn parse(buf: &[u8]) -> Parsed {
    let mut headers = [const { MaybeUninit::<httparse::Header>::uninit() }; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut []);
    let len = match req.parse_with_uninit_headers(buf, &mut headers) {
        Ok(httparse::Status::Complete(len)) => len,
        Ok(httparse::Status::Partial) => return Parsed::Partial,
        Err(httparse::Error::TooManyHeaders) => return Parsed::Invalid(HEAD_TOO_LARGE),
        Err(_) => return Parsed::Invalid(BAD_REQUEST),
    };
    let (Some(method), Some(target), Some(version)) = (req.method, req.path, req.version) else {
        return Parsed::Invalid(BAD_REQUEST);
    };
    let range = |part: &[u8]| {
        let start = part.as_ptr() as usize - buf.as_ptr() as usize;
        start..start + part.len()
    };

    let mut accept_encoding = None;
    let mut if_none_match = None;
    let (mut close, mut keep_alive, mut body) = (false, false, false);
    for field in req.headers.iter() {
        let name = field.name;
        if name.eq_ignore_ascii_case("accept-encoding") {
            accept_encoding = accept_encoding.or_else(|| Some(range(field.value)));
        } else if name.eq_ignore_ascii_case("if-none-match") {
            if_none_match = if_none_match.or_else(|| Some(range(field.value)));
        } else if name.eq_ignore_ascii_case("connection") {
            for option in field.value.split(|&b| b == b',') {
                let option = option.trim_ascii();
                close |= option.eq_ignore_ascii_case(b"close");
                keep_alive |= option.eq_ignore_ascii_case(b"keep-alive");
            }
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            body = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            let Some(length) = std::str::from_utf8(field.value)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
            else {
                return Parsed::Invalid(BAD_REQUEST);
            };
            body |= length > 0;
        }
    }

    let http_10 = version == 0;
    Parsed::Complete(Request {
        len,
        method: match method {
            "GET" => Method::Get,
            "HEAD" => Method::Head,
            _ => Method::Other,
        },
        path: range(path_of(target).as_bytes()),
        accept_encoding,
        if_none_match,
        http_10,
        keep_alive: !close && (!http_10 || keep_alive),
        body,
    })
}

/// The path of a request target, in origin form (`/a?b`) or absolute form
/// (`http://host/a?b`), as a slice of `target`: empty for an absolute form
/// with no path.
fn path_of(target: &str) -> &str {
    let scheme = |prefix: &str| {
        target
            .as_bytes()
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
            .then(|| &target[prefix.len()..])
    };
    let target = match scheme("http://").or_else(|| scheme("https://")) {
        Some(rest) => {
            let end = rest.find('?').unwrap_or(rest.len());
            rest[..end].find('/').map_or(&rest[..0], |i| &rest[i..])
        }
        None => target,
    };
    target.split_once('?').map_or(target, |(path, _)| path)
}

fn respond(state: &AppState, buf: &[u8], request: &Request) -> Response {
    if request.method == Method::Other {
        return METHOD_NOT_ALLOWED;
    }
    let raw_path = path(buf, request);
    if raw_path == "/_health" {
        let body = Bytes::from(format!(
            r#"{{"status":"ok","timestamp":"{}"}}"#,
            httpdate::fmt_http_date(SystemTime::now())
        ));
        let length = body.len().to_string();
        return Response {
            status: 200,
            head: head(
                "200 OK",
                &[
                    ("content-type", "application/json"),
                    ("content-length", &length),
                ],
            ),
            body,
        };
    }
    let path = match crate::path::validate_request_path(raw_path) {
        Ok(path) => path,
        Err(e) => {
            warn!("Path validation failed for '{raw_path}': {e}");
            return BAD_REQUEST;
        }
    };

    let accept_encoding = header(buf, request.accept_encoding.as_ref())
        .and_then(|v| std::str::from_utf8(v).ok())
        .unwrap_or("");
    let server = &state.server;
    let found = server
        .get_response(&path, accept_encoding)
        .or_else(|| {
            (!path.ends_with('/'))
                .then(|| server.get_response(&format!("{path}/"), accept_encoding))
                .flatten()
        })
        .or_else(|| {
            state.config.spa_mode.then(|| {
                debug!("SPA fallback for: {path}");
                server.get_response("/", accept_encoding)
            })?
        });
    let Some(found) = found else {
        debug!("Route not found: {path}");
        return NOT_FOUND;
    };

    if header(buf, request.if_none_match.as_ref()).is_some_and(|v| etag_matches(v, &found.etag)) {
        return Response {
            status: 304,
            head: found.not_modified.clone(),
            body: Bytes::new(),
        };
    }
    Response {
        status: 200,
        head: found.head.clone(),
        body: found.body.clone(),
    }
}

/// Reloads the file behind `path` if it changed on disk. That reads and
/// compresses the file, so it runs on the blocking pool rather than holding up
/// every other connection on this thread.
async fn reload(state: &Arc<AppState>, path: &str) {
    let Ok(path) = crate::path::validate_request_path(path) else {
        return;
    };
    let state = state.clone();
    let reloaded = tokio::task::spawn_blocking(move || {
        let config = &state.config;
        let refreshed =
            state
                .server
                .refresh_if_modified(&path, &config.public_dir, &config.config_prefix);
        (path, refreshed)
    })
    .await;
    if let Ok((path, Err(e))) = reloaded {
        debug!("Reloading {path} failed: {e}");
    }
}

enum Connection {
    /// HTTP/1.1's default: the connection stays open.
    Default,
    /// An HTTP/1.0 client asked for the connection to stay open.
    KeepAlive,
    Close,
}

async fn send(
    stream: &mut TcpStream,
    response: Response,
    connection: Connection,
    head_only: bool,
) -> std::io::Result<()> {
    let connection: &'static [u8] = match connection {
        Connection::Default => b"",
        Connection::KeepAlive => b"connection: keep-alive\r\n",
        Connection::Close => b"connection: close\r\n",
    };
    let body = if head_only {
        Bytes::new()
    } else {
        response.body
    };
    let mut out = response
        .head
        .chain(Bytes::from_static(connection))
        .chain(date())
        .chain(body);
    stream.write_all_buf(&mut out).await
}

thread_local! {
    static DATE: RefCell<Bytes> = const { RefCell::new(Bytes::new()) };
}

/// The `Date` field and the blank line ending a head, as `keep_date` last
/// set it on this thread.
fn date() -> Bytes {
    DATE.with_borrow_mut(|date| {
        if date.is_empty() {
            *date = render_date();
        }
        date.clone()
    })
}

fn render_date() -> Bytes {
    Bytes::from(format!(
        "date: {}\r\n\r\n",
        httpdate::fmt_http_date(SystemTime::now())
    ))
}

/// Keeps this thread's `Date` line current, once a second, so no request
/// reads the clock for it.
pub(super) async fn keep_date() {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        DATE.set(render_date());
    }
}

/// Closes a connection that may still hold request data, after reading and
/// discarding what arrives for a moment, so the client reads the response
/// rather than a reset.
async fn linger(mut stream: TcpStream) {
    let _ = stream.shutdown().await;
    let mut discard = [0; 4096];
    let mut read = 0;
    let _ = timeout(LINGER, async {
        while read < LINGER_BYTES {
            match stream.read(&mut discard).await {
                Ok(0) | Err(_) => break,
                Ok(n) => read += n,
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(request: &str) -> Request {
        match parse(request.as_bytes()) {
            Parsed::Complete(request) => request,
            Parsed::Partial => panic!("partial: {request:?}"),
            Parsed::Invalid(response) => panic!("{}: {request:?}", response.status),
        }
    }

    #[test]
    fn targets_lose_their_query_and_scheme() {
        assert_eq!(path_of("/a/b?c=d"), "/a/b");
        assert_eq!(path_of("http://example.com/a?b"), "/a");
        assert_eq!(path_of("HTTPS://example.com/a"), "/a");
        assert_eq!(path_of("https://example.com"), "");
        assert_eq!(path_of("http://example.com?a=/b"), "");
        assert_eq!(path_of("/"), "/");
    }

    #[test]
    fn an_absolute_target_without_a_path_is_the_root() {
        for target in ["http://a", "http://a?x=/y", "HTTP://a"] {
            let head = format!("GET {target} HTTP/1.1\r\n\r\n");
            let request = parsed(&head);
            assert_eq!(path(head.as_bytes(), &request), "/", "{target}");
        }
    }

    #[test]
    fn the_first_of_repeated_fields_counts() {
        let head = "GET / HTTP/1.1\r\naccept-encoding: br\r\naccept-encoding: identity\r\n\r\n";
        let request = parsed(head);
        assert_eq!(
            header(head.as_bytes(), request.accept_encoding.as_ref()),
            Some(&b"br"[..])
        );
    }

    #[test]
    fn keep_alive_follows_the_version_and_connection_options() {
        assert!(parsed("GET / HTTP/1.1\r\n\r\n").keep_alive);
        assert!(!parsed("GET / HTTP/1.1\r\nConnection: Close\r\n\r\n").keep_alive);
        assert!(!parsed("GET / HTTP/1.0\r\n\r\n").keep_alive);
        assert!(parsed("GET / HTTP/1.0\r\nconnection: Keep-Alive\r\n\r\n").keep_alive);
        assert!(!parsed("GET / HTTP/1.0\r\nconnection: keep-alive, close\r\n\r\n").keep_alive);
    }

    #[test]
    fn bodies_are_noticed() {
        assert!(!parsed("POST / HTTP/1.1\r\ncontent-length: 0\r\n\r\n").body);
        assert!(parsed("POST / HTTP/1.1\r\ncontent-length: 5\r\n\r\n").body);
        assert!(parsed("POST / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n").body);
        assert!(matches!(
            parse(b"POST / HTTP/1.1\r\ncontent-length: x\r\n\r\n"),
            Parsed::Invalid(Response { status: 400, .. })
        ));
    }

    #[test]
    fn incomplete_and_malformed_heads() {
        assert!(matches!(
            parse(b"GET / HTTP/1.1\r\nhost: a"),
            Parsed::Partial
        ));
        assert!(matches!(
            parse(b"GET / HTTP/2.0\r\n\r\n"),
            Parsed::Invalid(Response { status: 400, .. })
        ));
        let many = format!(
            "GET / HTTP/1.1\r\n{}\r\n",
            "a: b\r\n".repeat(MAX_HEADERS + 1)
        );
        assert!(matches!(
            parse(many.as_bytes()),
            Parsed::Invalid(Response { status: 431, .. })
        ));
    }

    #[test]
    fn the_date_ends_the_head() {
        let date = date();
        assert!(date.starts_with(b"date: "));
        assert!(date.ends_with(b" GMT\r\n\r\n"));
    }
}
