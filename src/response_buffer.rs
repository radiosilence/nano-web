use bytes::{BufMut, Bytes, BytesMut};
use std::sync::Arc;

/// Headers identical on every 200 response.
const SECURITY_HEADERS: [(&str, &str); 6] = [
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "SAMEORIGIN"),
    ("referrer-policy", "strict-origin-when-cross-origin"),
    (
        "strict-transport-security",
        "max-age=63072000; includeSubDomains",
    ),
    (
        "permissions-policy",
        "camera=(), microphone=(), geolocation=()",
    ),
    ("x-dns-prefetch-control", "off"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Encoding {
    Identity,
    Gzip,
    Brotli,
    Zstd,
}

impl Encoding {
    pub const ALL: [Self; 4] = [Self::Identity, Self::Gzip, Self::Brotli, Self::Zstd];

    /// Parse Accept-Encoding header, priority: br > zstd > gzip > identity.
    /// Splits on comma to avoid substring false positives (e.g. "br" matching "vibrant").
    /// Respects q=0 (encoding explicitly rejected by client).
    pub fn from_accept_encoding(accept: &str) -> Self {
        let mut best = Self::Identity;
        for part in accept.split(',') {
            let mut segments = part.split(';');
            let token = segments.next().unwrap_or("").trim();

            // q=0 means the encoding is explicitly rejected
            let rejected = segments.any(|s| {
                s.trim()
                    .strip_prefix("q=")
                    .and_then(|v| v.trim().parse::<f32>().ok())
                    .is_some_and(|q| q == 0.0)
            });
            if rejected {
                continue;
            }

            match token {
                "br" => return Self::Brotli, // highest priority, short-circuit
                "zstd" => best = Self::Zstd,
                "gzip" if !matches!(best, Self::Zstd) => best = Self::Gzip,
                _ => {}
            }
        }
        best
    }
}

/// One file in one encoding, with its responses written out when it is loaded.
/// A response is sent as `head`, the connection's `Date` line and the blank
/// line ending the head, then `body`: only the date changes between requests.
#[derive(Debug, Clone)]
pub struct ResponseBuffer {
    /// The 200 response's status line and headers, each ending in CRLF.
    pub head: Bytes,
    /// The 304 response's status line and headers, for a matching
    /// `If-None-Match`.
    pub not_modified: Bytes,
    pub body: Bytes,
    pub etag: Arc<str>,
}

impl ResponseBuffer {
    pub fn new(
        body: Bytes,
        content_type: &str,
        content_encoding: Option<&'static str>,
        etag: Arc<str>,
        last_modified: &str,
        cache_control: &str,
        vary_encoding: bool,
    ) -> Self {
        let content_length = body.len().to_string();
        let mut fields = vec![
            ("content-type", content_type),
            ("etag", &etag),
            ("last-modified", last_modified),
            ("cache-control", cache_control),
            ("content-length", &content_length),
        ];
        if let Some(encoding) = content_encoding {
            fields.push(("content-encoding", encoding));
        }
        if vary_encoding {
            fields.push(("vary", "Accept-Encoding"));
        }
        fields.extend(SECURITY_HEADERS);
        let ok = head("200 OK", &fields);
        // A 304 carries the Vary its 200 would (RFC 9110, 15.4.5).
        let mut revalidated = vec![("etag", &*etag), ("cache-control", cache_control)];
        if vary_encoding {
            revalidated.push(("vary", "Accept-Encoding"));
        }
        let not_modified = head("304 Not Modified", &revalidated);
        Self {
            head: ok,
            not_modified,
            body,
            etag,
        }
    }
}

/// A response's status line and header fields, without the blank line that
/// ends the head. Every value comes from the server (mime types, quoted hex
/// etags, HTTP dates, lengths), never from a request.
pub fn head(status: &str, fields: &[(&str, &str)]) -> Bytes {
    let mut out = BytesMut::with_capacity(256);
    out.put_slice(b"HTTP/1.1 ");
    out.put_slice(status.as_bytes());
    out.put_slice(b"\r\n");
    for (name, value) in fields {
        debug_assert!(!value.contains(['\r', '\n']), "{name}: {value:?}");
        out.put_slice(name.as_bytes());
        out.put_slice(b": ");
        out.put_slice(value.as_bytes());
        out.put_slice(b"\r\n");
    }
    out.freeze()
}

/// Whether an `If-None-Match` value names `etag`, so a 304 answers it:
/// `*`, or a list of entity tags compared weakly, where `W/"x"` matches
/// `"x"` (RFC 9110, 13.1.2). A malformed value matches nothing.
pub fn etag_matches(if_none_match: &[u8], etag: &str) -> bool {
    let etag = etag.as_bytes();
    let etag = etag.strip_prefix(b"W/").unwrap_or(etag);
    let mut rest = if_none_match.trim_ascii();
    if rest == b"*" {
        return true;
    }
    loop {
        rest = rest.trim_ascii_start();
        if let Some(next) = rest.strip_prefix(b",") {
            rest = next;
            continue;
        }
        if rest.is_empty() {
            return false;
        }
        let tag = rest.strip_prefix(b"W/").unwrap_or(rest);
        // An entity tag is a quoted string with no quote inside it.
        let Some(end) = tag
            .strip_prefix(b"\"")
            .and_then(|inner| inner.iter().position(|&b| b == b'"'))
        else {
            return false;
        };
        if tag[..end + 2] == *etag {
            return true;
        }
        rest = tag[end + 2..].trim_ascii_start();
        if !rest.is_empty() && !rest.starts_with(b",") {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_304_varies_as_its_200_does() {
        let buffer = |vary| {
            ResponseBuffer::new(
                Bytes::from_static(b"x"),
                "text/plain",
                None,
                Arc::from("\"1\""),
                "Thu, 01 Jan 1970 00:00:00 GMT",
                "no-cache",
                vary,
            )
        };
        let varied = buffer(true);
        assert!(varied.head.ends_with(b"\r\n"));
        for head in [&varied.head, &varied.not_modified] {
            let text = std::str::from_utf8(head).unwrap();
            assert!(text.contains("\r\nvary: Accept-Encoding\r\n"), "{text}");
        }
        let plain = std::str::from_utf8(&buffer(false).not_modified)
            .unwrap()
            .to_owned();
        assert_eq!(
            plain,
            "HTTP/1.1 304 Not Modified\r\netag: \"1\"\r\ncache-control: no-cache\r\n"
        );
    }

    #[test]
    fn if_none_match_lists_and_weak_tags() {
        let etag = "\"abc123\"";
        for matching in [
            "\"abc123\"",
            "W/\"abc123\"",
            "*",
            " \"x\", W/\"abc123\" ",
            "\"x\",\"abc123\"",
            ", \"abc123\"",
        ] {
            assert!(etag_matches(matching.as_bytes(), etag), "{matching}");
        }
        for other in [
            "",
            "\"abc12\"",
            "\"abc1234\"",
            "abc123",
            "\"abc123",
            "\"x\" \"abc123\"",
            "\"a,\"abc123\"",
            "**",
        ] {
            assert!(!etag_matches(other.as_bytes(), etag), "{other}");
        }
        assert!(etag_matches(b"\"abc123\"", "W/\"abc123\""));
    }

    #[test]
    fn test_encoding_priority() {
        assert_eq!(
            Encoding::from_accept_encoding("gzip, br, zstd"),
            Encoding::Brotli
        );
        assert_eq!(Encoding::from_accept_encoding("br"), Encoding::Brotli);
        assert_eq!(Encoding::from_accept_encoding("gzip, zstd"), Encoding::Zstd);
        assert_eq!(Encoding::from_accept_encoding("zstd"), Encoding::Zstd);
        assert_eq!(Encoding::from_accept_encoding("gzip"), Encoding::Gzip);
        assert_eq!(
            Encoding::from_accept_encoding("deflate"),
            Encoding::Identity
        );
        assert_eq!(Encoding::from_accept_encoding(""), Encoding::Identity);
    }

    #[test]
    fn test_encoding_no_substring_false_positives() {
        assert_eq!(
            Encoding::from_accept_encoding("vibrant"),
            Encoding::Identity
        );
        assert_eq!(Encoding::from_accept_encoding("broken"), Encoding::Identity);
    }

    #[test]
    fn test_encoding_with_quality_values() {
        assert_eq!(
            Encoding::from_accept_encoding("gzip;q=1.0, br;q=0.8"),
            Encoding::Brotli
        );
        assert_eq!(
            Encoding::from_accept_encoding("gzip;q=0.5, zstd;q=1.0"),
            Encoding::Zstd
        );
    }

    #[test]
    fn test_encoding_respects_q_zero() {
        // q=0 means explicitly rejected
        assert_eq!(
            Encoding::from_accept_encoding("br;q=0, gzip"),
            Encoding::Gzip
        );
        assert_eq!(
            Encoding::from_accept_encoding("br;q=0, zstd;q=0, gzip"),
            Encoding::Gzip
        );
        assert_eq!(
            Encoding::from_accept_encoding("br;q=0, zstd;q=0, gzip;q=0"),
            Encoding::Identity
        );
        assert_eq!(
            Encoding::from_accept_encoding("gzip;q=0"),
            Encoding::Identity
        );
    }
}
