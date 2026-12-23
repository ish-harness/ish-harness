//! The browser guard of a local session server: what a listener checks in a request head, before it
//! reads the body, so that a web page open in the user's browser cannot drive the API.
//!
//! * **Host** (only when the listener is bound to a loopback address): the request must name the
//!   server as `localhost`, a loopback IP (`127.0.0.1`, `[::1]`) and the bound port (or no port, for
//!   a hand-written request). A page that rebinds its own DNS name to 127.0.0.1 sends its own name
//!   here, so DNS rebinding is refused.
//! * **Origin**: a request that carries `Origin` is accepted only from the server's own origin: the
//!   authority the Host header names, the same host name and the same port (an origin with no port
//!   means its scheme's default, 80 for `http://` and 443 for `https://`). On a loopback bind the
//!   scheme is `http://` and the port is the bound one, so a page served by another loopback name
//!   or port (`http://[::1]:4100` for a server on `127.0.0.1:4100`) is refused; beyond loopback
//!   `https://` is accepted too, for a TLS-terminating reverse proxy. No cross-origin access is
//!   granted, so a preflight (`OPTIONS` with a foreign `Origin`) is refused too and no
//!   `Access-Control-*` header is ever sent.
//! * **Sec-Fetch-Site**: browsers send it on every request, images and navigations included, and
//!   other clients do not. `cross-site` and `same-site` are refused (an `<img>` or a link on another
//!   page sends a GET with a loopback Host and no Origin, which the checks above let through).
//!   `none` (the user typed the URL or opened a bookmark) is refused on a request that runs the
//!   agent or changes state (`acts`), and accepted on a read-only one; `same-origin` is accepted.
//!   A browser too old to send `Sec-Fetch-Site` at all is out of scope: such a request is judged
//!   by the other checks alone.
//! * **Content-Type**: a request with a body must declare `application/json` (parameters allowed).
//!   A browser can send another type without a preflight; it cannot send this one.
//!
//! Each refusal is `invalid_request` (F's error shape) with 403 (Host, Origin, Sec-Fetch-Site) or
//! 415 (Content-Type); a repeated Host, Origin or Sec-Fetch-Site header is 400.

use ish_data_plane::events::UiError;
use ish_data_plane::protocols::trim_ows;
use std::net::{IpAddr, SocketAddr};

/// A refused request: the HTTP status and the error body to send.
pub type GuardRefusal = (u16, UiError);

fn values<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| trim_ows(value))
        .collect()
}

/// Split `host[:port]`; `None` when it is malformed. IPv6 literals must be bracketed.
fn split_authority(authority: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':')?),
        };
        (inside, port)
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = match port {
        None => None,
        Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            Some(digits.parse::<u16>().ok()?)
        }
        Some(_) => return None,
    };
    Some((host, port))
}

/// The Host check on a loopback bind: `localhost` or a loopback IP literal, with the bound port or
/// no port. A client writing the header by hand often leaves the port out (documentation examples
/// send `Host: 127.0.0.1`), so a Host with no port is accepted for any bound port; a browser always
/// names a port other than 80. Port 0 (a request checked with no bound socket, e.g. by an
/// operation) accepts any port here; the Origin check then holds the origin to the Host's own
/// authority, never to any loopback port.
fn names_this_loopback_server(authority: &str, port: u16) -> bool {
    let Some((host, given)) = split_authority(authority) else {
        return false;
    };
    let local = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    local && given.is_none_or(|given| port == 0 || given == port)
}

/// Whether an Origin's authority (after its scheme, whose default port is `scheme_port`) is the
/// authority the Host header names: the same host name, case ignored, and the same port. An origin
/// with no port is on `scheme_port` (a browser leaves out only the default). A Host with no port
/// is on `host_port` when one is known (the bound port of a loopback server, the scheme's default
/// behind a proxy); with none known, no origin matches it.
fn same_authority(origin: &str, scheme_port: u16, host: &str, host_port: Option<u16>) -> bool {
    let (Some((origin_name, origin_port)), Some((host_name, given))) =
        (split_authority(origin), split_authority(host))
    else {
        return false;
    };
    origin_name.eq_ignore_ascii_case(host_name)
        && given
            .or(host_port)
            .is_some_and(|port| port == origin_port.unwrap_or(scheme_port))
}

fn refuse(status: u16, message: impl Into<String>) -> GuardRefusal {
    (status, UiError::invalid_request(message))
}

/// Check a request head. `bound` is the listener's address; `has_body` is whether the request
/// declares a non-empty body (a positive `Content-Length` or a chunked body); `acts` is whether
/// the request runs the agent or changes state (it decides `Sec-Fetch-Site: none`).
pub fn guard_request(
    headers: &[(String, String)],
    has_body: bool,
    bound: SocketAddr,
    acts: bool,
) -> Result<(), GuardRefusal> {
    let loopback = bound.ip().is_loopback();
    let hosts = values(headers, "host");
    if hosts.len() > 1 {
        return Err(refuse(400, "more than one Host header"));
    }
    let host = hosts.first().copied();
    if loopback && !host.is_some_and(|host| names_this_loopback_server(host, bound.port())) {
        return Err(refuse(
            403,
            format!(
                "the Host header must name this server: localhost, 127.0.0.1 or [::1] with port {}",
                bound.port()
            ),
        ));
    }
    let origins = values(headers, "origin");
    if origins.len() > 1 {
        return Err(refuse(400, "more than one Origin header"));
    }
    if let Some(origin) = origins.first() {
        let after = |scheme: &str, port: u16| {
            origin
                .get(..scheme.len())
                .filter(|given| given.eq_ignore_ascii_case(scheme))
                .and(origin.get(scheme.len()..))
                .map(|authority| (authority, port))
        };
        // Beyond loopback the server may sit behind a reverse proxy that terminates TLS, so its
        // own pages carry `https://` and the same host. A loopback bind serves plain HTTP only.
        let authority =
            after("http://", 80).or_else(|| (!loopback).then(|| after("https://", 443)).flatten());
        // A Host with no port: on a loopback bind it is the bound port (0, unknown, matches no
        // origin); behind a proxy it is the default port of the scheme the page was loaded with.
        let same = match (authority, host) {
            (Some((authority, scheme_port)), Some(host)) => {
                let host_port = if loopback {
                    Some(bound.port()).filter(|port| *port != 0)
                } else {
                    Some(scheme_port)
                };
                same_authority(authority, scheme_port, host, host_port)
            }
            _ => false,
        };
        if !same {
            return Err(refuse(
                403,
                format!("cross-origin requests are not accepted (Origin: {origin})"),
            ));
        }
    }
    let sites = values(headers, "sec-fetch-site");
    if sites.len() > 1 {
        return Err(refuse(400, "more than one Sec-Fetch-Site header"));
    }
    if let Some(site) = sites.first() {
        let allowed = if site.eq_ignore_ascii_case("same-origin") {
            true
        } else if site.eq_ignore_ascii_case("none") {
            !acts
        } else {
            // cross-site, same-site and any value a browser does not define
            false
        };
        if !allowed {
            return Err(refuse(
                403,
                format!(
                    "requests sent by a browser are not accepted here (Sec-Fetch-Site: {site})"
                ),
            ));
        }
    }
    if has_body {
        let types = values(headers, "content-type");
        let json = matches!(types.as_slice(), [one] if trim_ows(one.split(';').next().unwrap_or(""))
            .eq_ignore_ascii_case("application/json"));
        if !json {
            return Err(refuse(
                415,
                "a request body must be sent with Content-Type: application/json",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ish_data_plane::events::UiErrorCode;

    fn head(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()))
            .collect()
    }

    /// A request that acts (runs the agent or changes state): the strictest form.
    fn guard(
        headers: &[(String, String)],
        has_body: bool,
        bound: SocketAddr,
    ) -> Result<(), GuardRefusal> {
        guard_request(headers, has_body, bound, true)
    }

    fn loopback() -> SocketAddr {
        "127.0.0.1:4100".parse().unwrap()
    }

    fn status(result: Result<(), GuardRefusal>) -> u16 {
        match result {
            Ok(()) => 200,
            Err((status, error)) => {
                assert_eq!(error.code, UiErrorCode::InvalidRequest);
                status
            }
        }
    }

    #[test]
    fn loopback_hosts_with_the_bound_port_are_accepted() {
        for host in [
            "localhost:4100",
            "LOCALHOST:4100",
            "127.0.0.1:4100",
            "[::1]:4100",
            "127.0.0.1",
            "localhost",
        ] {
            assert_eq!(
                status(guard(&head(&[("Host", host)]), false, loopback())),
                200,
                "{host}"
            );
        }
        let v6: SocketAddr = "[::1]:4100".parse().unwrap();
        assert_eq!(
            status(guard(&head(&[("Host", "[::1]:4100")]), false, v6)),
            200
        );
    }

    #[test]
    fn other_hosts_are_refused_on_a_loopback_bind() {
        for host in [
            "evil.example:4100",
            "evil.example",
            "localhost:4101",
            "127.0.0.1:80",
            "localhost.:4100",
            "sub.localhost:4100",
            "::1:4100",
            "[::1]4100",
            "127.0.0.1:",
            "127.0.0.1:x",
            "10.0.0.1:4100",
            "",
        ] {
            assert_eq!(
                status(guard(&head(&[("Host", host)]), false, loopback())),
                403,
                "{host}"
            );
        }
        assert_eq!(status(guard(&[], false, loopback())), 403);
        assert_eq!(
            status(guard(
                &head(&[("Host", "localhost:4100"), ("Host", "evil.example")]),
                false,
                loopback()
            )),
            400
        );
    }

    #[test]
    fn only_the_servers_own_origin_is_accepted() {
        let with = |origin: &str| {
            status(guard(
                &head(&[("Host", "127.0.0.1:4100"), ("Origin", origin)]),
                false,
                loopback(),
            ))
        };
        assert_eq!(with("http://127.0.0.1:4100"), 200);
        assert_eq!(with("HTTP://127.0.0.1:4100"), 200);
        for origin in [
            "https://evil.example",
            "http://evil.example:4100",
            "null",
            "https://127.0.0.1:4100",
            "http://127.0.0.1:4101",
            "http://127.0.0.1:4100/path",
            "",
            // another loopback name on the same port is another origin (another process may
            // serve `[::1]:4100`): the origin must be the authority the Host header names
            "http://[::1]:4100",
            "http://localhost:4100",
            // no port is port 80, not the bound port (the Host header may leave it out)
            "http://127.0.0.1",
            "http://localhost",
            "http://[::1]",
        ] {
            assert_eq!(with(origin), 403, "{origin}");
        }
        let at = |bound: &str, host: &str, origin: &str| {
            status(guard(
                &head(&[("Host", host), ("Origin", origin)]),
                false,
                bound.parse().unwrap(),
            ))
        };
        assert_eq!(at("[::1]:4100", "[::1]:4100", "http://[::1]:4100"), 200);
        assert_eq!(
            at("127.0.0.1:4100", "localhost:4100", "http://localhost:4100"),
            200
        );
        // a Host with no port is the bound port
        assert_eq!(
            at("127.0.0.1:4100", "127.0.0.1", "http://127.0.0.1:4100"),
            200
        );
        assert_eq!(at("127.0.0.1:80", "127.0.0.1", "http://127.0.0.1"), 200);
        assert_eq!(at("127.0.0.1:80", "127.0.0.1", "http://127.0.0.1:80"), 200);
        assert_eq!(at("127.0.0.1:80", "localhost:80", "http://localhost"), 200);
        // port 0 (checked with no bound socket): the origin must be the Host's own authority,
        // never any loopback port
        assert_eq!(
            at("127.0.0.1:0", "127.0.0.1:4100", "http://127.0.0.1:4100"),
            200
        );
        for (host, origin) in [
            ("127.0.0.1:4100", "http://127.0.0.1:4101"),
            ("127.0.0.1:4100", "http://[::1]:4100"),
            ("127.0.0.1", "http://127.0.0.1:4100"),
            ("127.0.0.1", "http://127.0.0.1"),
        ] {
            assert_eq!(at("127.0.0.1:0", host, origin), 403, "{host} {origin}");
        }
    }

    #[test]
    fn a_non_loopback_bind_skips_the_host_check_but_not_the_origin_check() {
        let public: SocketAddr = "0.0.0.0:4100".parse().unwrap();
        assert_eq!(
            status(guard(
                &head(&[("Host", "agents.example:4100")]),
                false,
                public
            )),
            200
        );
        assert_eq!(status(guard(&[], false, public)), 200);
        assert_eq!(
            status(guard(
                &head(&[
                    ("Host", "agents.example:4100"),
                    ("Origin", "http://agents.example:4100")
                ]),
                false,
                public
            )),
            200
        );
        assert_eq!(
            status(guard(
                &head(&[
                    ("Host", "agents.example:4100"),
                    ("Origin", "https://evil.example")
                ]),
                false,
                public
            )),
            403
        );
        // behind a proxy the Origin is compared with its scheme's default port
        let proxied = |host: &str, origin: &str| {
            status(guard(
                &head(&[("Host", host), ("Origin", origin)]),
                false,
                public,
            ))
        };
        for (host, origin) in [
            ("agents.example", "https://agents.example"),
            ("agents.example:443", "https://agents.example"),
            ("agents.example", "https://agents.example:443"),
            ("Agents.Example", "http://agents.example:80"),
        ] {
            assert_eq!(proxied(host, origin), 200, "{host} {origin}");
        }
        for (host, origin) in [
            ("agents.example", "https://agents.example:4100"),
            ("agents.example:443", "http://agents.example"),
            ("agents.example:4100", "https://agents.example"),
            ("other.example", "https://agents.example"),
        ] {
            assert_eq!(proxied(host, origin), 403, "{host} {origin}");
        }
    }

    #[test]
    fn behind_a_tls_proxy_the_https_origin_of_the_same_host_is_the_servers_own() {
        let public: SocketAddr = "0.0.0.0:8080".parse().unwrap();
        let with = |host: &str, origin: &str, bound: SocketAddr| {
            status(guard(
                &head(&[("Host", host), ("Origin", origin)]),
                false,
                bound,
            ))
        };
        assert_eq!(
            with("agents.example", "https://agents.example", public),
            200
        );
        assert_eq!(
            with("agents.example", "HTTPS://Agents.Example", public),
            200
        );
        assert_eq!(
            with("agents.example:8443", "https://agents.example:8443", public),
            200
        );
        assert_eq!(with("agents.example", "https://evil.example", public), 403);
        assert_eq!(
            with("agents.example", "https://agents.example:444", public),
            403
        );
        assert_eq!(with("agents.example", "wss://agents.example", public), 403);
        // a loopback bind serves plain HTTP: https is never its own origin
        assert_eq!(
            with("localhost:4100", "https://localhost:4100", loopback()),
            403
        );
        assert_eq!(
            with("localhost:4100", "http://localhost:4100", loopback()),
            200
        );
    }

    /// Only spaces and tabs around a value are ignored: other Unicode whitespace is part of it.
    #[test]
    fn only_spaces_and_tabs_are_trimmed_from_a_value() {
        for (name, value, refused) in [
            ("Host", "localhost:4100", 403),
            ("Origin", "http://localhost:4100", 403),
            ("Sec-Fetch-Site", "same-origin", 403),
            ("Content-Type", "application/json", 415),
        ] {
            let with = |value: String| {
                let mut headers = head(&[
                    ("Host", "localhost:4100"),
                    ("Content-Type", "application/json"),
                ]);
                headers.retain(|(key, _)| !key.eq_ignore_ascii_case(name));
                headers.push((name.to_ascii_lowercase(), value));
                status(guard(&headers, true, loopback()))
            };
            assert_eq!(with(format!(" \t{value}\t ")), 200, "{name}");
            for space in ['\u{a0}', '\u{85}', '\u{b}'] {
                assert_eq!(with(format!("{space}{value}")), refused, "{name} {space:?}");
                assert_eq!(with(format!("{value}{space}")), refused, "{name} {space:?}");
            }
        }
        let parameter = head(&[
            ("Host", "localhost:4100"),
            ("Content-Type", "application/json\u{a0};charset=utf-8"),
        ]);
        assert_eq!(status(guard(&parameter, true, loopback())), 415);
    }

    #[test]
    fn a_body_needs_a_json_content_type() {
        let with = |types: &[&str], has_body: bool| {
            let mut pairs = vec![("Host", "localhost:4100")];
            pairs.extend(types.iter().map(|value| ("Content-Type", *value)));
            status(guard(&head(&pairs), has_body, loopback()))
        };
        assert_eq!(with(&["application/json"], true), 200);
        assert_eq!(with(&["Application/JSON; charset=utf-8"], true), 200);
        assert_eq!(with(&[], false), 200);
        assert_eq!(with(&["text/plain"], false), 200);
        for types in [
            &[][..],
            &["text/plain"][..],
            &["text/plain;charset=UTF-8"][..],
            &["application/x-www-form-urlencoded"][..],
            &["multipart/form-data; boundary=x"][..],
            &["application/jsonp"][..],
            &["application/json", "text/plain"][..],
        ] {
            assert_eq!(with(types, true), 415, "{types:?}");
        }
    }

    #[test]
    fn browser_fetch_metadata_is_refused_unless_same_origin() {
        let with = |site: &str, acts: bool| {
            status(guard_request(
                &head(&[("Host", "localhost:4100"), ("Sec-Fetch-Site", site)]),
                false,
                loopback(),
                acts,
            ))
        };
        for acts in [true, false] {
            assert_eq!(with("same-origin", acts), 200);
            assert_eq!(
                with("cross-site", acts),
                403,
                "an <img> or link on another site"
            );
            assert_eq!(with("same-site", acts), 403, "another port of localhost");
            assert_eq!(with("unheard-of", acts), 403);
        }
        // a typed URL or a bookmark may read, never act
        assert_eq!(with("none", false), 200);
        assert_eq!(with("none", true), 403);
        assert_eq!(
            status(guard(
                &head(&[
                    ("Host", "localhost:4100"),
                    ("Sec-Fetch-Site", "same-origin"),
                    ("Sec-Fetch-Site", "cross-site")
                ]),
                false,
                loopback()
            )),
            400
        );
        // non-browser clients send none of it
        assert_eq!(
            status(guard(
                &head(&[("Host", "localhost:4100")]),
                false,
                loopback()
            )),
            200
        );
    }

    #[test]
    fn an_unknown_bound_port_accepts_any_port_on_a_loopback_name() {
        let unbound: SocketAddr = "127.0.0.1:0".parse().unwrap();
        assert_eq!(
            status(guard(&head(&[("Host", "localhost:8123")]), false, unbound)),
            200
        );
        assert_eq!(
            status(guard(
                &head(&[("Host", "evil.example:8123")]),
                false,
                unbound
            )),
            403
        );
    }
}
