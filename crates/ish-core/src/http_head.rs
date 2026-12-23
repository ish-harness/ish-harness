//! The request head and the lines of a chunked body, read the same way by both local HTTP servers:
//! `serve_http` ([`crate::session_http`], async) and the agent server (`ffi::http_listener`,
//! blocking). Each server only fills a buffer from its socket; where a head or a line ends, how
//! long it may be, what is refused and with which reason is decided here, once.

use ish_data_plane::protocols::{http_field_line, is_http_token, trim_ows};

/// Longest request head (request line and headers, empty lines before it and the empty line after
/// it included) and longest trailer line; also the most either server keeps of what a client
/// sends ahead while its previous request is being answered.
pub(crate) const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Longest chunk-size line, its extension included and its CRLF not.
pub(crate) const MAX_CHUNK_LINE_BYTES: usize = 1024;

/// The reason of a request with a LF or CR that is not part of a CRLF.
pub(crate) const BARE_LINE_BREAK: &str = "a line break other than CRLF";
/// The reason of a first line that is not `method SP target SP version`.
pub(crate) const MALFORMED_REQUEST_LINE: &str = "malformed request line";
/// The reason (431) of a head over [`MAX_HEAD_BYTES`].
pub(crate) const HEAD_TOO_LARGE: &str = "request head too large";
/// The reason of a connection whose client stopped sending in the middle of a head.
pub(crate) const CLOSED_INSIDE_HEAD: &str = "connection closed inside a request head";

/// A refused head: the HTTP status and the reason.
pub(crate) type Refusal = (u16, String);

fn refuse<T>(reason: &str) -> Result<T, Refusal> {
    Err((400, reason.to_string()))
}

/// Whether the request that starts in `buffer` is a HEAD one, whose answer never carries a body: for
/// a head that was refused, or did not arrive whole.
pub(crate) fn asks_head(buffer: &[u8]) -> bool {
    let start = buffer
        .iter()
        .take_while(|&&byte| byte == b'\r' || byte == b'\n')
        .count();
    buffer[start..].starts_with(b"HEAD ")
}

/// Whether the connection ends after a request with these Connection header values: the option
/// `close`, or HTTP/1.0 without `keep-alive`.
pub(crate) fn ends_connection(http11: bool, connection: &[&str]) -> bool {
    let has = |wanted: &str| {
        connection
            .iter()
            .flat_map(|value| value.split(','))
            .any(|option| trim_ows(option).eq_ignore_ascii_case(wanted))
    };
    has("close") || (!http11 && !has("keep-alive"))
}

/// Whether the byte at `index` shows a line break other than CRLF: a LF not after a CR, or
/// anything but a LF after a CR. It looks one byte back, so a CRLF split over two reads is whole.
fn breaks_a_crlf(buffer: &[u8], index: usize) -> bool {
    let after_cr = index > 0 && buffer[index - 1] == b'\r';
    after_cr != (buffer[index] == b'\n')
}

/// Finds the end of a request head in a buffer that grows from read to read. Every byte is looked
/// at once: a call goes on where the last one stopped.
#[derive(Default)]
pub(crate) struct HeadScanner {
    scanned: usize,
    line_start: usize,
    begun: bool,
}

impl HeadScanner {
    /// The length of the head, its final empty line included, once `buffer` holds all of it.
    /// `buffer` is the one of the last call, with more bytes at its end.
    pub(crate) fn scan(&mut self, buffer: &[u8]) -> Result<Option<usize>, Refusal> {
        while self.scanned < buffer.len() {
            let index = self.scanned;
            if index >= MAX_HEAD_BYTES {
                return Err((431, HEAD_TOO_LARGE.to_string()));
            }
            if breaks_a_crlf(buffer, index) {
                return refuse(BARE_LINE_BREAK);
            }
            self.scanned += 1;
            match buffer[index] {
                b'\n' => {
                    let empty = self.line_start + 1 == index;
                    self.line_start = self.scanned;
                    // empty lines before the request line are skipped (RFC 9112 2.2)
                    if empty && self.begun {
                        return Ok(Some(self.scanned));
                    }
                }
                b'\r' => {}
                _ => self.begun = true,
            }
        }
        Ok(None)
    }

    /// Whether a request started: a byte other than those of the empty lines before one arrived.
    pub(crate) fn begun(&self) -> bool {
        self.begun
    }
}

/// Why a line of a chunked body was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineRefusal {
    BareLineBreak,
    TooLong,
}

/// Finds the end of one CRLF-terminated line, as [`HeadScanner`] finds the end of a head.
#[derive(Default)]
pub(crate) struct LineScanner {
    scanned: usize,
}

impl LineScanner {
    /// The length of the line at the start of `buffer`, without its CRLF, once `buffer` holds all
    /// of it. A line over `limit` bytes is refused however its bytes arrived.
    pub(crate) fn scan(
        &mut self,
        buffer: &[u8],
        limit: usize,
    ) -> Result<Option<usize>, LineRefusal> {
        while self.scanned < buffer.len() {
            let index = self.scanned;
            if breaks_a_crlf(buffer, index) {
                return Err(LineRefusal::BareLineBreak);
            }
            if buffer[index] == b'\n' {
                return Ok(Some(index - 1));
            }
            if index >= limit && buffer[index] != b'\r' {
                return Err(LineRefusal::TooLong);
            }
            self.scanned += 1;
        }
        Ok(None)
    }
}

/// A parsed request head.
#[derive(Debug)]
pub(crate) struct RequestHead {
    pub method: String,
    /// The target in origin form: an absolute path and its query.
    pub target: String,
    /// HTTP/1.1 (persistent by default, transfer codings) rather than HTTP/1.0.
    pub http11: bool,
    /// Lowercased names; values without the spaces and tabs around them.
    pub headers: Vec<(String, String)>,
}

impl RequestHead {
    /// Parse the bytes [`HeadScanner::scan`] delimited.
    pub(crate) fn parse(raw: &[u8]) -> Result<Self, Refusal> {
        let Ok(text) = std::str::from_utf8(raw) else {
            return refuse("request head is not UTF-8");
        };
        let mut lines = text
            .split("\r\n")
            .skip_while(|line| line.is_empty())
            .take_while(|line| !line.is_empty());
        let mut parts = lines.next().unwrap_or("").split(' ');
        let (Some(method), Some(target), Some(version), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return refuse(MALFORMED_REQUEST_LINE);
        };
        // methods are case-sensitive (RFC 9110 9.1) and none in use has a lowercase letter
        if !is_http_token(method) || method.bytes().any(|byte| byte.is_ascii_lowercase()) {
            return refuse("malformed method");
        }
        let http11 = match version {
            "HTTP/1.1" => true,
            "HTTP/1.0" => false,
            _ => return refuse("unsupported HTTP version"),
        };
        if target
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte == b'#')
        {
            return refuse("a control character or a fragment in the request target");
        }
        let (authority, target) = split_target(target)?;
        let mut headers = lines
            .map(http_field_line)
            .collect::<Result<Vec<_>, Refusal>>()?;
        if let Some(authority) = authority {
            // the host of an absolute target replaces the Host header (RFC 9112 3.2.2), so the
            // browser guard judges the host the request really names
            match headers.iter_mut().find(|(name, _)| name == "host") {
                Some((_, host)) => *host = authority,
                None => headers.push(("host".to_string(), authority)),
            }
        }
        Ok(Self {
            method: method.to_string(),
            target,
            http11,
            headers,
        })
    }

    /// Every value of the header `name` (lowercase), one per header line.
    pub(crate) fn values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    }

    /// Whether the connection ends after this request (see [`ends_connection`]).
    pub(crate) fn wants_close(&self) -> bool {
        ends_connection(self.http11, &self.values("connection"))
    }
}

/// The authority (absolute form only) and the origin form of a request target.
fn split_target(target: &str) -> Result<(Option<String>, String), Refusal> {
    if target.starts_with('/') {
        return Ok((None, target.to_string()));
    }
    let absolute = target
        .split_once("://")
        .filter(|(scheme, _)| {
            scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
        })
        .map(|(_, rest)| rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len())))
        .filter(|(authority, _)| !authority.is_empty());
    let Some((authority, rest)) = absolute else {
        return refuse("the request target must be an absolute path or an http URL");
    };
    let slash = if rest.starts_with('/') { "" } else { "/" };
    Ok((Some(authority.to_string()), format!("{slash}{rest}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(bytes: &[u8]) -> Result<Option<usize>, Refusal> {
        HeadScanner::default().scan(bytes)
    }

    fn parse(text: &str) -> Result<RequestHead, Refusal> {
        RequestHead::parse(text.as_bytes())
    }

    fn reason<T>(result: Result<T, Refusal>) -> String {
        result.err().expect("refused").1
    }

    #[test]
    fn only_crlf_ends_a_head_line() {
        let whole = b"GET / HTTP/1.1\r\nHost: a\r\n\r\n";
        assert_eq!(scan(whole), Ok(Some(whole.len())));
        assert_eq!(scan(b"GET / HTTP/1.1\r"), Ok(None), "the LF may still come");
        for bare in [
            &b"GET / HTTP/1.1\nHost: a\r\n"[..],
            b"\n",
            b"\r\r\n",
            b"X: a\rb\r\n",
            b"GET / HTTP/1.1\r\nHost: a\r\n\n",
        ] {
            let text = String::from_utf8_lossy(bare).into_owned();
            assert_eq!(reason(scan(bare)), BARE_LINE_BREAK, "{text:?}");
        }
    }

    /// Where the reads fall never changes the answer: every split in two, and one byte per read.
    #[test]
    fn a_head_is_read_alike_however_its_bytes_arrive() {
        for text in [
            "GET / HTTP/1.1\r\nHost: a\r\n\r\nGET /next",
            "\r\n\r\nGET / HTTP/1.1\r\n\r\n",
            "GET / HTTP/1.1\nHost: a\r\n\r\n",
            "GET / HTTP/1.1\r\nX: a\rb\r\n\r\n",
            "GET / HTTP/1.1\r\n\n",
            "\r\n\r",
        ] {
            let bytes = text.as_bytes();
            let expected = scan(bytes);
            for cut in 0..=bytes.len() {
                let mut scanner = HeadScanner::default();
                let first = scanner.scan(&bytes[..cut]);
                let answer = match first {
                    Ok(None) => scanner.scan(bytes),
                    decided => decided,
                };
                assert_eq!(answer, expected, "{text:?} cut at {cut}");
            }
            let mut scanner = HeadScanner::default();
            let answer = (1..=bytes.len())
                .map(|end| scanner.scan(&bytes[..end]))
                .find(|answer| *answer != Ok(None))
                .unwrap_or(Ok(None));
            assert_eq!(answer, expected, "{text:?} byte by byte");
        }
    }

    /// The bytes of earlier reads are not looked at again: they are replaced here by line breaks
    /// that would be refused.
    #[test]
    fn a_scan_goes_on_where_the_last_one_stopped() {
        let first = b"GET / HTTP/1.1\r\nHo";
        let mut scanner = HeadScanner::default();
        assert_eq!(scanner.scan(first), Ok(None));
        let grown = [&vec![b'\n'; first.len()][..], b"st: a\r\n\r\n"].concat();
        assert_eq!(scanner.scan(&grown), Ok(Some(grown.len())));
        let mut scanner = LineScanner::default();
        assert_eq!(scanner.scan(b"5;ext", 64), Ok(None));
        assert_eq!(scanner.scan(b"\n\n\n\nt=1\r\n", 64), Ok(Some(7)));
    }

    #[test]
    fn a_head_and_a_line_have_one_limit_however_their_bytes_arrive() {
        let head = |length: usize| {
            let fill = length - "GET / HTTP/1.1\r\nX: \r\n\r\n".len();
            format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(fill)).into_bytes()
        };
        assert_eq!(scan(&head(MAX_HEAD_BYTES)), Ok(Some(MAX_HEAD_BYTES)));
        let over = head(MAX_HEAD_BYTES + 1);
        assert_eq!(scan(&over), Err((431, HEAD_TOO_LARGE.to_string())));
        assert_eq!(scan(&over[..MAX_HEAD_BYTES]), Ok(None));

        let line = |length: usize| format!("{}\r\n", "a".repeat(length)).into_bytes();
        for limit in [0, 1, 8] {
            let scan = |bytes: &[u8]| LineScanner::default().scan(bytes, limit);
            assert_eq!(scan(&line(limit)), Ok(Some(limit)));
            assert_eq!(scan(&line(limit + 1)), Err(LineRefusal::TooLong));
            assert_eq!(
                scan(&line(limit + 1)[..limit + 1]),
                Err(LineRefusal::TooLong)
            );
        }
        let bare = LineScanner::default().scan(b"2\n{}", 8);
        assert_eq!(bare, Err(LineRefusal::BareLineBreak));
    }

    #[test]
    fn empty_lines_before_a_request_do_not_start_one() {
        let mut scanner = HeadScanner::default();
        assert_eq!(scanner.scan(b"\r\n\r\n\r"), Ok(None));
        assert!(!scanner.begun());
        assert_eq!(scanner.scan(b"\r\n\r\n\r\nG"), Ok(None));
        assert!(scanner.begun());
        let head = parse("\r\n\r\nGET /a HTTP/1.1\r\nHost: b\r\n\r\n").unwrap();
        assert_eq!((head.method.as_str(), head.target.as_str()), ("GET", "/a"));
        assert_eq!(head.values("host"), ["b"]);
    }

    #[test]
    fn a_request_line_has_one_reading() {
        for (line, expected) in [
            ("GARBAGE", MALFORMED_REQUEST_LINE),
            ("GET  / HTTP/1.1", MALFORMED_REQUEST_LINE),
            ("GET / HTTP/1.1 ", MALFORMED_REQUEST_LINE),
            ("get / HTTP/1.1", "malformed method"),
            ("G\tT / HTTP/1.1", "malformed method"),
            ("GET / HTTP/2.0", "unsupported HTTP version"),
            ("GET / http/1.1", "unsupported HTTP version"),
            (
                "GET /a\tb HTTP/1.1",
                "a control character or a fragment in the request target",
            ),
            (
                "GET /a\0b HTTP/1.1",
                "a control character or a fragment in the request target",
            ),
            (
                "GET /a#b HTTP/1.1",
                "a control character or a fragment in the request target",
            ),
            (
                "GET * HTTP/1.1",
                "the request target must be an absolute path or an http URL",
            ),
            (
                "GET ftp://a/b HTTP/1.1",
                "the request target must be an absolute path or an http URL",
            ),
            (
                "GET http:///b HTTP/1.1",
                "the request target must be an absolute path or an http URL",
            ),
        ] {
            let head = format!("{line}\r\nHost: a\r\n\r\n");
            assert_eq!(reason(parse(&head)), expected, "{line:?}");
        }
        for (target, expected) in [
            ("/a?u=http://b/c", "/a?u=http://b/c"),
            ("http://a:1/b?c", "/b?c"),
            ("HTTP://a", "/"),
            ("https://a?q", "/?q"),
        ] {
            let head = parse(&format!("GET {target} HTTP/1.1\r\n\r\n")).unwrap();
            assert_eq!(head.target, expected, "{target}");
        }
    }

    #[test]
    fn the_host_of_an_absolute_target_replaces_the_host_header() {
        let hosts = |headers: &str| {
            parse(&format!(
                "GET http://evil.example/ HTTP/1.1\r\n{headers}\r\n"
            ))
            .unwrap()
            .values("host")
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
        };
        assert_eq!(hosts(""), ["evil.example"]);
        assert_eq!(hosts("Host: localhost\r\n"), ["evil.example"]);
        // a repeated Host stays repeated: the browser guard refuses it
        assert_eq!(hosts("Host: a\r\nHost: b\r\n").len(), 2);
    }

    #[test]
    fn a_head_request_is_known_before_its_head_is_whole() {
        assert!(asks_head(b"HEAD /a"));
        assert!(asks_head(b"\r\n\r\nHEAD "));
        assert!(!asks_head(b"HEAD"));
        assert!(!asks_head(b"HEADER / HTTP/1.1"));
        assert!(!asks_head(b"GET /?HEAD "));
    }

    #[test]
    fn a_connection_header_is_a_list_of_options() {
        let closes = |version: &str, connection: &str| {
            parse(&format!(
                "GET / {version}\r\nConnection: {connection}\r\n\r\n"
            ))
            .unwrap()
            .wants_close()
        };
        assert!(!closes("HTTP/1.1", ""));
        assert!(closes("HTTP/1.1", "x,\tClose "));
        assert!(!closes("HTTP/1.1", "not-close"));
        assert!(
            !closes("HTTP/1.1", "x,\u{a0}close"),
            "only spaces and tabs are trimmed"
        );
        assert!(closes("HTTP/1.0", ""));
        assert!(closes("HTTP/1.0", "not-keep-alive"));
        assert!(!closes("HTTP/1.0", "Keep-Alive"));
        assert!(closes("HTTP/1.0", "keep-alive, close"));
    }
}
