//! HTTP/1.1 for the `AF_XDP` server: requests parsed with httparse, and
//! responses that are byte strings built at startup, which the TCP sends and
//! resends slices of. Answers what `serve` answers, from the same route table,
//! except that nothing carries a `Date` header and `/_health` has no
//! timestamp: either would make a response change while it is in flight.

use crate::path::validate_request_path;
use crate::response_buffer::{Encoding, ResponseBuffer, etag_matches};
use crate::routes::NanoWeb;
use rustc_hash::FxHashMap;
use tracing::warn;

/// Longer requests are refused, so one connection can hold no more than this.
pub const MAX_REQUEST: usize = 8192;
/// Headers parsed in place; a request with more is parsed again with room
/// for `MAX_HEADERS`, as many as `serve` takes.
const HEADERS: usize = 32;
const MAX_HEADERS: usize = 100;
/// Slices a response passes to `send`, at most: its head, or its head less
/// the blank line and then `CONNECTION_CLOSE`, and its body.
pub const SLICES_PER_RESPONSE: usize = 3;
/// Larger files are not served. The TCP queues responses until a megabyte is
/// waiting, and a queue past that by one response must still fit in its
/// 32-bit sequence space.
const MAX_BODY: usize = 1 << 31;
/// Sent between the head and the body of a response that ends the connection:
/// without it, a client that asked to close keeps the connection and sends
/// its next request into the closing one.
const CONNECTION_CLOSE: &[u8] = b"connection: close\r\n\r\n";

/// A response, kept for the life of the process.
#[derive(Clone, Copy)]
struct Prepared {
    /// The status line and headers, through the blank line that ends them.
    head: &'static [u8],
    body: &'static [u8],
}

impl Prepared {
    fn new(head: Vec<u8>, body: &'static [u8]) -> Self {
        Self {
            head: Box::leak(head.into_boxed_slice()),
            body,
        }
    }

    /// Passes the response to `send`, without its body for HEAD, and with
    /// `connection: close` when the connection ends after it. Returns how
    /// many bytes that came to.
    fn send(self, head_only: bool, close: bool, send: &mut impl FnMut(&'static [u8])) -> usize {
        let mut total = 0;
        let mut put = |slice: &'static [u8]| {
            send(slice);
            total += slice.len();
        };
        if close {
            // The head without the blank line that ends it.
            put(&self.head[..self.head.len() - 2]);
            put(CONNECTION_CLOSE);
        } else {
            put(self.head);
        }
        if !head_only && !self.body.is_empty() {
            put(self.body);
        }
        total
    }

    /// A response with a fixed status and a short text body.
    fn plain(status: &str, content_type: Option<&str>, body: &'static str) -> Self {
        let content_type = content_type.map_or_else(String::new, |content_type| {
            format!("content-type: {content_type}\r\n")
        });
        let head = format!(
            "HTTP/1.1 {status}\r\n{content_type}content-length: {}\r\n\r\n",
            body.len()
        );
        Self::new(head.into_bytes(), body.as_bytes())
    }
}

/// A file in one encoding. Its body is the route table's, which `Site::new`
/// keeps alive for good, so the server holds each file once.
struct Variant {
    ok: Prepared,
    not_modified: Prepared,
    etag: &'static str,
}

impl Variant {
    fn new(buffer: &'static ResponseBuffer) -> Self {
        let mut head = Vec::with_capacity(512);
        head.extend_from_slice(b"HTTP/1.1 200 OK\r\n");
        for (name, value) in &buffer.headers {
            head.extend_from_slice(name.as_str().as_bytes());
            head.extend_from_slice(b": ");
            head.extend_from_slice(value.as_bytes());
            head.extend_from_slice(b"\r\n");
        }
        head.extend_from_slice(b"\r\n");
        let not_modified = format!(
            "HTTP/1.1 304 Not Modified\r\netag: {}\r\ncache-control: {}\r\n\r\n",
            buffer.etag, buffer.cache_control
        );
        Self {
            ok: Prepared::new(head, &buffer.body),
            not_modified: Prepared::new(not_modified.into_bytes(), &[]),
            etag: &buffer.etag,
        }
    }
}

/// What a run of requests came to.
pub struct Answered {
    /// Bytes taken: every request answered. The rest is requests left for
    /// want of room, or the start of one still arriving.
    pub consumed: usize,
    /// The connection ends once the responses are sent.
    pub close: bool,
    /// Answering stopped for want of room, with bytes left.
    pub full: bool,
}

/// Every response the server can send.
pub struct Site {
    routes: FxHashMap<Box<str>, [Option<Variant>; 4]>,
    spa: bool,
    health: Prepared,
    bad_request: Prepared,
    not_found: Prepared,
    method_not_allowed: Prepared,
}

impl Site {
    /// Every response to `routes`' files. Their buffers are kept for the life
    /// of the process, so `routes` can be dropped.
    pub fn new(routes: &NanoWeb, spa: bool) -> Self {
        let mut table: FxHashMap<Box<str>, [Option<Variant>; 4]> = FxHashMap::default();
        for (path, encoding, buffer) in routes.responses() {
            if buffer.body.len() > MAX_BODY {
                warn!("{path} is too large to serve through AF_XDP");
                continue;
            }
            // A reference that is never dropped: the TCP sends from the body
            // for as long as the process runs.
            let buffer: &'static ResponseBuffer = Box::leak(Box::new(buffer));
            table.entry(Box::from(&*path)).or_default()[index(encoding)] =
                Some(Variant::new(buffer));
        }
        Self {
            routes: table,
            spa,
            health: Prepared::plain("200 OK", Some("application/json"), r#"{"status":"ok"}"#),
            bad_request: Prepared::plain("400 Bad Request", None, "Bad Request"),
            not_found: Prepared::plain("404 Not Found", None, "Not Found"),
            method_not_allowed: Prepared::plain(
                "405 Method Not Allowed",
                None,
                "Method Not Allowed",
            ),
        }
    }

    /// Answers each complete request at the start of `data`, in order, by
    /// passing its response to `send`. Stops at a request still arriving,
    /// after one that ends the connection, or once the responses come to
    /// `room` bytes or `slices` slices, which leaves the requests after that
    /// one unanswered.
    pub fn answer(
        &self,
        data: &[u8],
        room: usize,
        slices: usize,
        mut send: impl FnMut(&'static [u8]),
    ) -> Answered {
        let mut consumed = 0;
        let mut queued = 0;
        let mut responses = 0;
        let answered = |consumed, close, full| Answered {
            consumed,
            close,
            full,
        };
        loop {
            if consumed == data.len() {
                return answered(consumed, false, false);
            }
            if queued >= room || responses * SLICES_PER_RESPONSE >= slices {
                return answered(consumed, false, true);
            }
            match self.parse(&data[consumed..]) {
                Parsed::Request(len, response, head_only, close) => {
                    consumed += len;
                    responses += 1;
                    queued += response.send(head_only, close, &mut send);
                    if close {
                        return answered(consumed, true, false);
                    }
                }
                Parsed::Partial if data.len() - consumed <= MAX_REQUEST => {
                    return answered(consumed, false, false);
                }
                Parsed::Partial | Parsed::Invalid => {
                    self.bad_request.send(false, true, &mut send);
                    return answered(data.len(), true, false);
                }
            }
        }
    }

    /// Parses the request at the start of `data` and works out its response.
    fn parse(&self, data: &[u8]) -> Parsed {
        let mut headers = [httparse::EMPTY_HEADER; HEADERS];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(data) {
            Ok(httparse::Status::Complete(len)) => {
                let (response, head_only, close) = self.respond(&request);
                Parsed::Request(len, response, head_only, close)
            }
            Ok(httparse::Status::Partial) => Parsed::Partial,
            Err(httparse::Error::TooManyHeaders) => {
                let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
                let mut request = httparse::Request::new(&mut headers);
                match request.parse(data) {
                    Ok(httparse::Status::Complete(len)) => {
                        let (response, head_only, close) = self.respond(&request);
                        Parsed::Request(len, response, head_only, close)
                    }
                    Ok(httparse::Status::Partial) => Parsed::Partial,
                    Err(_) => Parsed::Invalid,
                }
            }
            Err(_) => Parsed::Invalid,
        }
    }

    /// The response to one request, whether only its head is sent, and
    /// whether the connection ends after it.
    fn respond(&self, request: &httparse::Request) -> (Prepared, bool, bool) {
        let head_only = match request.method {
            Some("GET") => false,
            Some("HEAD") => true,
            _ => return (self.method_not_allowed, false, true),
        };
        // HTTP/1.0 keep-alive needs a header in the response, which these
        // responses do not have, so 1.0 connections close.
        let mut close = request.version == Some(0);
        let mut accept_encoding = "";
        let mut if_none_match = None;
        for header in &*request.headers {
            let name = header.name;
            if name.eq_ignore_ascii_case("connection") {
                close |= header
                    .value
                    .split(|&b| b == b',')
                    .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"close"));
            } else if name.eq_ignore_ascii_case("accept-encoding") {
                accept_encoding = std::str::from_utf8(header.value).unwrap_or("");
            } else if name.eq_ignore_ascii_case("if-none-match") {
                if_none_match = Some(header.value);
            } else if (name.eq_ignore_ascii_case("content-length") && header.value != b"0")
                || name.eq_ignore_ascii_case("transfer-encoding")
            {
                // A body this server would have to read past.
                return (self.bad_request, false, true);
            }
        }

        let raw = origin_form(request.path.unwrap_or("/"));
        let raw = raw.split(['?', '#']).next().unwrap_or(raw);
        if raw == "/_health" {
            return (self.health, head_only, close);
        }
        let Ok(path) = validate_request_path(raw) else {
            return (self.bad_request, head_only, close);
        };

        let encoding = Encoding::from_accept_encoding(accept_encoding);
        let variant = self
            .find(&path, encoding)
            .or_else(|| {
                (!path.ends_with('/'))
                    .then(|| self.find(&format!("{path}/"), encoding))
                    .flatten()
            })
            .or_else(|| self.spa.then(|| self.find("/", encoding)).flatten());
        let response = match variant {
            Some(variant)
                if if_none_match.is_some_and(|value| etag_matches(value, variant.etag)) =>
            {
                variant.not_modified
            }
            Some(variant) => variant.ok,
            None => self.not_found,
        };
        (response, head_only, close)
    }

    /// The file at `path` in `encoding`, or unencoded when it has no such
    /// variant.
    fn find(&self, path: &str, encoding: Encoding) -> Option<&Variant> {
        let variants = self.routes.get(path)?;
        variants[index(encoding)].as_ref().or(variants[0].as_ref())
    }
}

/// What the request at the start of some bytes came to.
enum Parsed {
    /// Its length, its response, whether only the head is sent, and whether
    /// the connection ends after it.
    Request(usize, Prepared, bool, bool),
    /// Not all of it has arrived.
    Partial,
    Invalid,
}

/// The path of a request target. A client must send the path alone, but
/// may send the absolute form, which a server must accept (RFC 9112,
/// 3.2.2): `http://host/path` asks for `/path`.
fn origin_form(target: &str) -> &str {
    for scheme in ["http://", "https://"] {
        let bytes = target.as_bytes();
        if bytes.len() >= scheme.len()
            && bytes[..scheme.len()].eq_ignore_ascii_case(scheme.as_bytes())
        {
            // The scheme is ASCII, so the authority starts on a character.
            let rest = &target[scheme.len()..];
            return match rest.find(['/', '?', '#']) {
                Some(at) if rest[at..].starts_with('/') => &rest[at..],
                _ => "/",
            };
        }
    }
    target
}

fn index(encoding: Encoding) -> usize {
    match encoding {
        Encoding::Identity => 0,
        Encoding::Gzip => 1,
        Encoding::Brotli => 2,
        Encoding::Zstd => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site() -> (tempfile::TempDir, Site) {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("index.html"), "<p>home</p>".repeat(200)).expect("write");
        std::fs::write(dir.path().join("a.txt"), "hello").expect("write");
        let routes = NanoWeb::new();
        routes.populate_routes(dir.path(), "VITE_").expect("routes");
        (dir, Site::new(&routes, false))
    }

    /// The responses to `data`, each its slices joined: every response
    /// starts with a status line.
    fn answers(site: &Site, data: &[u8]) -> (Vec<String>, Answered) {
        let mut sent: Vec<String> = Vec::new();
        let answered = site.answer(data, usize::MAX, usize::MAX, |slice| {
            let slice = String::from_utf8_lossy(slice);
            match sent.last_mut() {
                Some(last) if !slice.starts_with("HTTP/1.1 ") => last.push_str(&slice),
                _ => sent.push(slice.into_owned()),
            }
        });
        (sent, answered)
    }

    #[test]
    fn pipelined_requests_are_answered_in_order() {
        let (_dir, site) = site();
        let data = b"GET /a.txt HTTP/1.1\r\nHost: x\r\n\r\nHEAD /missing HTTP/1.1\r\n\r\nGET /a.t";
        let (sent, answered) = answers(&site, data);
        assert_eq!(sent.len(), 2);
        assert!(sent[0].starts_with("HTTP/1.1 200 OK\r\n") && sent[0].ends_with("\r\n\r\nhello"));
        assert_eq!(
            sent[1],
            "HTTP/1.1 404 Not Found\r\ncontent-length: 9\r\n\r\n"
        );
        assert_eq!(answered.consumed, data.len() - b"GET /a.t".len());
        assert!(!answered.close && !answered.full);
    }

    #[test]
    fn encodings_etags_and_closing() {
        let (_dir, site) = site();
        let (sent, _) = answers(&site, b"GET / HTTP/1.1\r\nAccept-Encoding: br\r\n\r\n");
        assert!(sent[0].contains("content-encoding: br\r\n"));
        let etag = sent[0]
            .lines()
            .find_map(|line| line.strip_prefix("etag: "))
            .expect("etag")
            .to_owned();

        let request = format!(
            "GET /index.html HTTP/1.1\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
        );
        let (sent, answered) = answers(&site, request.as_bytes());
        assert!(sent[0].starts_with("HTTP/1.1 304 Not Modified\r\n"));
        assert!(sent[0].ends_with("\r\nconnection: close\r\n\r\n"));
        assert!(answered.close);

        let (sent, _) = answers(&site, b"GET /a.txt HTTP/1.0\r\n\r\n");
        assert!(sent[0].ends_with("\r\nconnection: close\r\n\r\nhello"));
    }

    #[test]
    fn bodies_and_other_methods_close_the_connection() {
        let (_dir, site) = site();
        let (sent, answered) = answers(&site, b"POST / HTTP/1.1\r\nContent-Length: 0\r\n\r\n");
        assert!(sent[0].starts_with("HTTP/1.1 405"));
        assert!(answered.close);
        let (sent, answered) = answers(&site, b"GET / HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc");
        assert!(sent[0].starts_with("HTTP/1.1 400"));
        assert!(answered.close);
    }

    #[test]
    fn answering_stops_once_the_responses_fill_the_room() {
        let (_dir, site) = site();
        let request = b"GET /a.txt HTTP/1.1\r\n\r\n";
        let data = request.repeat(3);
        let mut sent = 0;
        let answered = site.answer(&data, 1, usize::MAX, |slice| sent += slice.len());
        assert_eq!(answered.consumed, request.len());
        assert!(!answered.close && answered.full);
        let one = sent;
        let answered = site.answer(&data, one + 1, usize::MAX, |slice| sent += slice.len());
        assert_eq!(answered.consumed, 2 * request.len());
        assert_eq!(sent, 3 * one);
        // And once they come to the slices allowed.
        let answered = site.answer(&data, usize::MAX, SLICES_PER_RESPONSE, |_| {});
        assert_eq!(answered.consumed, request.len());
    }

    #[test]
    fn many_headers_absolute_targets_and_lists_of_etags() {
        let (_dir, site) = site();
        let mut request = b"GET /a.txt HTTP/1.1\r\n".to_vec();
        for i in 0..60 {
            request.extend_from_slice(format!("x-{i}: {i}\r\n").as_bytes());
        }
        request.extend_from_slice(b"\r\n");
        let (sent, _) = answers(&site, &request);
        assert!(sent[0].starts_with("HTTP/1.1 200 OK\r\n"), "{}", sent[0]);

        let mut request = b"GET /a.txt HTTP/1.1\r\n".to_vec();
        for i in 0..=MAX_HEADERS {
            request.extend_from_slice(format!("x-{i}: {i}\r\n").as_bytes());
        }
        request.extend_from_slice(b"\r\n");
        let (sent, answered) = answers(&site, &request);
        assert!(sent[0].starts_with("HTTP/1.1 400"));
        assert!(answered.close);

        for target in ["http://example.com/a.txt", "HTTPS://example.com/a.txt?x=1"] {
            let (sent, _) = answers(&site, format!("GET {target} HTTP/1.1\r\n\r\n").as_bytes());
            assert!(sent[0].ends_with("\r\n\r\nhello"), "{target}");
        }
        let (sent, _) = answers(&site, b"GET http://example.com HTTP/1.1\r\n\r\n");
        assert!(sent[0].starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(sent[0].contains("text/html"));

        let (sent, _) = answers(&site, b"GET /a.txt HTTP/1.1\r\n\r\n");
        let etag = sent[0]
            .lines()
            .find_map(|line| line.strip_prefix("etag: "))
            .expect("etag")
            .to_owned();
        let request = format!("GET /a.txt HTTP/1.1\r\nIf-None-Match: \"x\", W/{etag}\r\n\r\n");
        let (sent, _) = answers(&site, request.as_bytes());
        assert!(sent[0].starts_with("HTTP/1.1 304 Not Modified\r\n"));
        let (sent, _) = answers(&site, b"GET /a.txt HTTP/1.1\r\nIf-None-Match: *\r\n\r\n");
        assert!(sent[0].starts_with("HTTP/1.1 304 Not Modified\r\n"));
    }

    #[test]
    fn an_oversized_request_is_refused() {
        let (_dir, site) = site();
        let mut data = b"GET / HTTP/1.1\r\nX: ".to_vec();
        data.resize(MAX_REQUEST + 1, b'a');
        let (sent, answered) = answers(&site, &data);
        assert!(sent[0].starts_with("HTTP/1.1 400"));
        assert!(answered.close);
    }
}
