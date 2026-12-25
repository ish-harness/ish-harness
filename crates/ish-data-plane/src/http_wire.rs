//! HTTP wire formatters shared by ish-core's per-agent HTTP adapter and the
//! `ish-server` control plane, so both encode SSE records and JSON bodies the
//! same way.

use serde_json::Value;

/// Encode one JSON payload as a Server-Sent Events record.
pub fn format_sse_frame(event_type: Option<&str>, data: &Value) -> Result<String, String> {
    if let Some(event_type) = event_type {
        if event_type.is_empty()
            || event_type
                .chars()
                .any(|character| matches!(character, '\r' | '\n' | '\0'))
        {
            return Err(
                "SSE event type must be non-empty and contain no line breaks or NUL".into(),
            );
        }
    }
    let serialized = serde_json::to_string(data)
        .map_err(|error| format!("Could not serialize SSE data: {error}"))?;
    let mut frame = String::new();
    if let Some(event_type) = event_type {
        frame.push_str("event: ");
        frame.push_str(event_type);
        frame.push('\n');
    }
    frame.push_str("data: ");
    frame.push_str(&serialized);
    frame.push_str("\n\n");
    Ok(frame)
}

/// Serialize a JSON HTTP response body using the shared Rust JSON encoder.
pub fn format_json_response_body(data: &Value) -> Result<String, String> {
    serde_json::to_string(data)
        .map_err(|error| format!("Could not serialize HTTP response: {error}"))
}

/// Whether the header, variable or flag `name` says that it holds a credential.
pub fn holds_a_credential(name: &str) -> bool {
    let name = name.to_ascii_lowercase().replace('_', "-");
    // the file, path or variable that has one is not one
    if ["-file", "-path", "-env", "-name"]
        .iter()
        .any(|end| name.ends_with(end))
    {
        return false;
    }
    matches!(
        name.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "api-key"
            | "x-api-key"
            | "x-goog-api-key"
    ) || name.ends_with("-api-key")
        || name
            .split('-')
            .any(|word| matches!(word, "apikey" | "secret" | "password" | "passwd" | "token"))
}

/// Whether a part of a URL or an argument, with no name beside it, is a key by its look: a known form, a
/// UUID, or a long run of letters that has digits or both cases.
pub fn looks_like_a_credential(part: &str) -> bool {
    let known = crate::masking::secret_patterns()
        .iter()
        .any(|(form, _)| form.is_match(part));
    known
        || uuid::Uuid::try_parse(part).is_ok()
        || part.split(['-', '_', '.', '~']).any(|run| {
            let has = |one: fn(&u8) -> bool| run.bytes().any(|byte| one(&byte));
            run.bytes().all(|byte| byte.is_ascii_alphanumeric())
                && ((run.len() >= 16 && has(u8::is_ascii_digit) && has(u8::is_ascii_alphabetic))
                    || (run.len() >= 24
                        && has(u8::is_ascii_uppercase)
                        && has(u8::is_ascii_lowercase)))
        })
}

/// The segments of the path of `url` that [`look like a credential`](looks_like_a_credential).
pub fn url_path_credentials(url: &str) -> Vec<String> {
    let Some((_, rest)) = url.split_once("://") else {
        return Vec::new();
    };
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    rest.split('/')
        .skip(1)
        .filter(|segment| looks_like_a_credential(segment))
        .map(str::to_string)
        .collect()
}

/// A URL with the parts that can hold a secret removed: userinfo, query, fragment and each segment of
/// the path that looks like a key. Host, port and the rest of the path stay, since they help debugging.
/// Text that is not a URL is cut at `?`/`#`.
/// The one implementation for every HTTP client of the workspace (model providers, MCP).
pub fn redact_url(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut parsed) => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.set_query(None);
            parsed.set_fragment(None);
            let path: Vec<&str> = parsed
                .path()
                .split('/')
                .map(|segment| match looks_like_a_credential(segment) {
                    true => "redacted",
                    false => segment,
                })
                .collect();
            let path = path.join("/");
            if path != parsed.path() {
                parsed.set_path(&path);
            }
            parsed.to_string()
        }
        Err(_) => url.split(['?', '#']).next().unwrap_or("").to_string(),
    }
}

/// A URL reduced to its origin, for errors a model sees: scheme, host and port, with any path,
/// query or fragment replaced by `/…` (a hosted MCP URL often carries a secret in its path).
/// Text that is not a URL with a host becomes `…`.
pub fn redact_url_to_origin(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) if parsed.host_str().is_some() => {
            let origin = parsed.origin().ascii_serialization();
            let bare =
                parsed.path() == "/" && parsed.query().is_none() && parsed.fragment().is_none();
            if bare {
                format!("{origin}/")
            } else {
                format!("{origin}/…")
            }
        }
        _ => "…".to_string(),
    }
}

/// The error for an endpoint that answered a request with a redirect (HTTP 3xx). No HTTP client
/// of the workspace that sends a credential (model providers, MCP servers) follows a redirect:
/// the credential headers would go along to wherever it points. A model or MCP endpoint that
/// redirects is misconfigured, so the error names the status and says where the redirect goes,
/// without a URL's userinfo, path, query or fragment (the request URL appears as its
/// [`redact_url_to_origin`] form): "the same URL with a trailing `/`", "the same URL over
/// https" (or http), "another path on the same host", or else the target's origin
/// (`scheme://host:port`). `location` is the response's `Location` header, resolved against
/// `request_url`.
pub fn redirect_refused(status: u16, request_url: &str, location: Option<&str>) -> String {
    let base = url::Url::parse(request_url).ok();
    let target = location.and_then(|location| {
        base.as_ref()
            .and_then(|base| base.join(location).ok())
            .or_else(|| url::Url::parse(location).ok())
    });
    let to = match (&base, &target) {
        (_, None) => "a location that is not a usable URL".to_string(),
        (Some(base), Some(target)) => redirect_target(base, target),
        (None, Some(target)) => target_origin(target),
    };
    format!(
        "{} answered HTTP {status}, a redirect to {to}; redirects are not followed, so that \
         credentials are never sent to another location: configure the URL it redirects to",
        redact_url_to_origin(request_url)
    )
}

/// Where a redirect from `base` to `target` goes, in words that reveal no path or query.
fn redirect_target(base: &url::Url, target: &url::Url) -> String {
    let same_host = base.host_str() == target.host_str();
    let same_origin = same_host
        && base.scheme() == target.scheme()
        && base.port_or_known_default() == target.port_or_known_default();
    let same_rest = base.path() == target.path() && base.query() == target.query();
    if same_origin && base.query() == target.query() && target.path() == format!("{}/", base.path())
    {
        "the same URL with a trailing `/`".to_string()
    } else if same_host
        && base.scheme() != target.scheme()
        && same_rest
        && base.port() == target.port()
    {
        format!("the same URL over {}", target.scheme())
    } else if same_origin {
        "another path on the same host".to_string()
    } else {
        target_origin(target)
    }
}

/// `scheme://host[:port]` of a redirect target on another host (or port).
fn target_origin(target: &url::Url) -> String {
    match (target.host_str(), target.port()) {
        (Some(host), Some(port)) => format!("{}://{host}:{port}", target.scheme()),
        (Some(host), None) => format!("{}://{host}", target.scheme()),
        (None, _) => "a location that is not a usable URL".to_string(),
    }
}

/// The text of an error and of every cause in its `source()` chain, joined by `: `. An HTTP
/// library's own text names only the kind of failure ("error sending request"); the reason (an
/// untrusted certificate, a refused connection, a name that does not resolve) is in its causes.
/// A cause whose text the message already carries is not repeated. The text can hold the
/// request's URL: see [`redact_error_text`] and [`redact_error_text_to_origin`].
pub fn error_chain_text(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        let more = error.to_string();
        let carried =
            text.ends_with(&more) || format!(": {text}: ").contains(&format!(": {more}: "));
        if !carried {
            text.push_str(": ");
            text.push_str(&more);
        }
        cause = error.source();
    }
    text
}

/// An HTTP client error's text with the URL it names (an HTTP library prints the full URL)
/// replaced by its [`redact_url_to_origin`] form, for an error a model sees.
pub fn redact_error_text_to_origin(text: &str, url: Option<&str>) -> String {
    match url {
        Some(url) if !url.is_empty() => text.replace(url, &redact_url_to_origin(url)),
        _ => text.to_string(),
    }
}

/// An HTTP client error's text with the URL it names (an HTTP library prints the full URL)
/// replaced by its [`redact_url`] form.
pub fn redact_error_text(text: &str, url: Option<&str>) -> String {
    match url {
        Some(url) if !url.is_empty() => text.replace(url, &redact_url(url)),
        _ => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_key_in_the_path_is_cut_there_and_not_in_the_host() {
        let url = "https://sk-abcdef0123456789.example/v1/sk-abcdef0123456789";
        assert_eq!(
            super::redact_url(url),
            "https://sk-abcdef0123456789.example/v1/redacted"
        );
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn a_refused_redirect_says_where_it_goes_but_no_secret() {
        let text = redirect_refused(
            307,
            "http://user:pw-secret@127.0.0.1:1/v1?key=q-secret",
            Some("http://other.example:8443/steal?key=l-secret"),
        );
        assert!(text.contains("HTTP 307"), "{text}");
        assert!(
            text.contains("a redirect to http://other.example:8443;"),
            "{text}"
        );
        assert!(text.contains("http://127.0.0.1:1/… answered"), "{text}");
        assert!(!text.contains("/v1"), "{text}");
        assert!(!text.contains("secret"), "{text}");
        let to = |from: &str, location: &str| {
            let text = redirect_refused(302, from, Some(location));
            assert!(!text.contains("s3cret"), "{text}");
            text
        };
        assert!(to("http://h:8000/s3cret/mcp", "/s3cret/mcp/")
            .contains("a redirect to the same URL with a trailing `/`;"));
        assert!(to("http://h/s3cret/mcp", "https://h/s3cret/mcp")
            .contains("a redirect to the same URL over https;"));
        assert!(to("https://h/s3cret/mcp", "http://h/s3cret/mcp")
            .contains("a redirect to the same URL over http;"));
        assert!(to("https://api.example/v1/x", "/v2/s3cret")
            .contains("a redirect to another path on the same host;"));
        assert!(to("http://h/x", "https://h:8443/x").contains("a redirect to https://h:8443;"));
        assert!(to("http://h/x", "//elsewhere.example/s3cret")
            .contains("a redirect to http://elsewhere.example;"));
        assert!(redirect_refused(301, "https://a.example/", None)
            .contains("a redirect to a location that is not a usable URL"));
    }

    #[test]
    fn sse_frame_has_event_and_data_lines() {
        assert_eq!(
            format_sse_frame(Some("token"), &json!({"a": 1})).unwrap(),
            "event: token\ndata: {\"a\":1}\n\n"
        );
        assert_eq!(
            format_sse_frame(None, &json!("x")).unwrap(),
            "data: \"x\"\n\n"
        );
        assert!(format_sse_frame(Some(""), &json!(1)).is_err());
        assert!(format_sse_frame(Some("a\nb"), &json!(1)).is_err());
    }

    #[test]
    fn json_body_is_compact() {
        assert_eq!(
            format_json_response_body(&json!({"ok": true})).unwrap(),
            "{\"ok\":true}"
        );
    }

    #[test]
    fn origin_form_hides_path_query_and_userinfo() {
        assert_eq!(
            redact_url_to_origin("https://user:pw@mcp.example:8443/s3cr3t-path/mcp?token=s#f"),
            "https://mcp.example:8443/…"
        );
        assert_eq!(
            redact_url_to_origin("https://mcp.example/"),
            "https://mcp.example/"
        );
        assert_eq!(redact_url_to_origin("not a url /secret"), "…");
        let text = redact_error_text_to_origin(
            "error sending request for url (http://127.0.0.1:9/key-abc/mcp)",
            Some("http://127.0.0.1:9/key-abc/mcp"),
        );
        assert_eq!(text, "error sending request for url (http://127.0.0.1:9/…)");
    }

    /// An error that prints `text` and has `cause` as its source.
    #[derive(Debug)]
    struct Caused {
        text: String,
        cause: Option<Box<Caused>>,
    }

    impl std::fmt::Display for Caused {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(&self.text)
        }
    }

    impl std::error::Error for Caused {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.cause
                .as_deref()
                .map(|cause| cause as &(dyn std::error::Error + 'static))
        }
    }

    /// An error whose causes print `texts`, outermost first.
    fn caused(texts: &[&str]) -> Caused {
        let (first, rest) = texts.split_first().unwrap();
        Caused {
            text: first.to_string(),
            cause: (!rest.is_empty()).then(|| Box::new(caused(rest))),
        }
    }

    #[test]
    fn an_error_text_names_every_cause_once() {
        let text = |texts: &[&str]| error_chain_text(&caused(texts));
        assert_eq!(text(&["builder error"]), "builder error");
        assert_eq!(
            text(&[
                "error sending request",
                "client error (Connect)",
                "invalid peer certificate: UnknownIssuer",
            ]),
            "error sending request: client error (Connect): invalid peer certificate: UnknownIssuer"
        );
        // A wrapper that already prints its cause, at the end or in the middle of its text.
        assert_eq!(text(&["read: reset", "reset"]), "read: reset");
        assert_eq!(text(&["a: b: c", "b", "c", "d"]), "a: b: c: d");
        // A cause that only shares letters with the text is still named.
        assert_eq!(text(&["disclosed key", "closed"]), "disclosed key: closed");
    }

    #[test]
    fn an_error_text_with_causes_keeps_its_url_shortened() {
        let url = "https://h:1/key-abc/mcp?token=s3cret";
        let error = caused(&[
            &format!("error sending request for url ({url})"),
            "client error (Connect)",
            "certificate verify failed",
        ]);
        assert_eq!(
            redact_error_text_to_origin(&error_chain_text(&error), Some(url)),
            "error sending request for url (https://h:1/…): client error (Connect): certificate verify failed"
        );
        assert_eq!(
            redact_error_text(&error_chain_text(&error), Some(url)),
            "error sending request for url (https://h:1/key-abc/mcp): client error (Connect): certificate verify failed"
        );
    }

    #[test]
    fn urls_and_error_texts_lose_their_secrets() {
        assert_eq!(
            super::redact_url("https://user:pw@example.com:8443/mcp?token=s#frag"),
            "https://example.com:8443/mcp"
        );
        assert_eq!(super::redact_url("not a url?token=s"), "not a url");
        let url = "http://u:p@h/x?k=v";
        assert_eq!(
            super::redact_error_text(&format!("error sending request for url ({url})"), Some(url)),
            "error sending request for url (http://h/x)"
        );
    }
}
