use ish_data_plane::net::is_non_public_ip;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use url::Url;

#[derive(Clone, Debug)]
pub(super) struct ValidatedHttpTarget {
    pub(super) url: Url,
    pub(super) addresses: Vec<SocketAddr>,
}

pub(super) fn validate_target(
    url: Url,
    allow_private_hosts: bool,
) -> Result<ValidatedHttpTarget, String> {
    validate_target_with(url, allow_private_hosts, |host, port| {
        #[cfg(test)]
        if let Some(addresses) = test_names::lookup(host, port) {
            return Ok(addresses);
        }
        (host, port).to_socket_addrs().map(Iterator::collect)
    })
}

/// Whether [`validate_target`] of `url` looks a name up; else its answer is there at once.
pub(super) fn looks_a_name_up(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let address = host.trim_start_matches('[').trim_end_matches(']');
    matches!(url.scheme(), "http" | "https")
        && !host.is_empty()
        && address.parse::<IpAddr>().is_err()
}

/// Names that only the tests of this crate know, so that they can hold a lookup and see how often
/// one is made.
#[cfg(test)]
pub(super) mod test_names {
    use std::net::SocketAddr;
    use std::sync::Arc;

    type Answer = Arc<dyn Fn(u16) -> Vec<SocketAddr> + Send + Sync>;

    static NAMES: parking_lot::Mutex<Vec<(String, Answer)>> = parking_lot::Mutex::new(Vec::new());

    pub(in crate::ffi) fn name(
        host: &str,
        answer: impl Fn(u16) -> Vec<SocketAddr> + Send + Sync + 'static,
    ) {
        NAMES.lock().push((host.to_owned(), Arc::new(answer)));
    }

    pub(super) fn lookup(host: &str, port: u16) -> Option<Vec<SocketAddr>> {
        let answer = NAMES
            .lock()
            .iter()
            .find(|(name, _)| name == host)
            .map(|(_, answer)| answer.clone())?;
        Some(answer(port))
    }
}

/// [`validate_target`] with the name lookup given (`resolve(host, port)`).
fn validate_target_with(
    url: Url,
    allow_private_hosts: bool,
    resolve: impl Fn(&str, u16) -> std::io::Result<Vec<SocketAddr>>,
) -> Result<ValidatedHttpTarget, String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(crate::ffi::invalid_argument("URL must use http or https"));
    }
    let host = url
        .host_str()
        .ok_or_else(|| crate::ffi::invalid_argument("URL must include a host"))?;
    let host_for_lookup = host.trim_start_matches('[').trim_end_matches(']');
    let port = url
        .port_or_known_default()
        .ok_or_else(|| crate::ffi::invalid_argument("URL must include a valid port"))?;
    let addresses = if let Ok(ip) = host_for_lookup.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        resolve(host_for_lookup, port)
            .map_err(|error| format!("Could not resolve URL host '{host}': {error}"))?
    };
    if addresses.is_empty() {
        return Err(format!("URL host '{host}' resolved to no addresses"));
    }
    if !allow_private_hosts {
        if let Some(address) = addresses
            .iter()
            .find(|address| is_non_public_ip(address.ip()))
        {
            return Err(format!(
                "URL host '{host}' resolves to a non-public address ({})",
                address.ip()
            ));
        }
    }
    Ok(ValidatedHttpTarget { url, addresses })
}

pub(super) fn validate_redirect(
    source: &Url,
    status: reqwest::StatusCode,
    location: &str,
    allow_private_hosts: bool,
) -> Result<ValidatedHttpTarget, String> {
    if !status.is_redirection() {
        return Err("response is not a redirect".into());
    }
    let url = source
        .join(location)
        .map_err(|error| format!("invalid redirect URL: {error}"))?;
    validate_target(url, allow_private_hosts)
}

/// The client of a validated target. It uses no proxy: a proxy (the environment's) resolves the name
/// itself, which would get past the address check and the pin.
pub(super) fn pin_builder(
    builder: reqwest::ClientBuilder,
    target: &ValidatedHttpTarget,
) -> reqwest::ClientBuilder {
    let builder = builder.no_proxy();
    let Some(host) = target.url.host_str() else {
        return builder;
    };
    if host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok()
    {
        builder
    } else {
        builder.resolve_to_addrs(host, &target.addresses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_public_ipv4_and_ipv6_addresses() {
        for url in [
            "http://127.0.0.1/",
            "http://10.2.3.4/",
            "http://172.16.1.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/",
            "http://100.64.0.1/",
            "http://192.0.2.1/",
            "http://198.18.0.1/",
            "http://198.51.100.1/",
            "http://203.0.113.1/",
            "http://[::1]/",
            "http://[fe80::1]/",
            "http://[fc00::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[2001:db8::1]/",
            "http://[2002::1]/",
            "http://[3fff::1]/",
            "http://[::]/",
            "http://[ff02::1]/",
        ] {
            let target = Url::parse(url).unwrap();
            assert!(validate_target(target, false).is_err(), "accepted {url}");
            assert!(validate_target(Url::parse(url).unwrap(), true).is_ok());
        }
    }

    /// A host name is resolved once and the client is pinned to those addresses (`localhost`
    /// resolves without DNS; private hosts are allowed here so it is accepted). Without the
    /// allowance the same name is refused for resolving to loopback.
    #[test]
    fn resolves_and_pins_a_named_target() {
        let target = validate_target(Url::parse("http://localhost:9/").unwrap(), true).unwrap();
        assert!(!target.addresses.is_empty());
        assert!(target
            .addresses
            .iter()
            .all(|address| address.ip().is_loopback()));
        let builder = pin_builder(reqwest::Client::builder(), &target);
        assert!(builder.build().is_ok());
        let refused = validate_target(Url::parse("http://localhost:9/").unwrap(), false);
        assert!(refused.unwrap_err().contains("non-public address"));
    }

    /// A lookup that knows only the names of `table` (no network).
    fn table(
        table: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str, u16) -> std::io::Result<Vec<SocketAddr>> {
        move |host, port| {
            table
                .iter()
                .filter(|(name, _)| *name == host)
                .map(|(_, ip)| Ok(SocketAddr::new(ip.parse().unwrap(), port)))
                .collect::<std::io::Result<Vec<_>>>()
                .and_then(|found| {
                    if found.is_empty() {
                        Err(std::io::Error::new(std::io::ErrorKind::NotFound, "unknown"))
                    } else {
                        Ok(found)
                    }
                })
        }
    }

    #[test]
    fn resolves_and_pins_public_dns_target() {
        let lookup = table(&[("public.example", "93.184.215.14")]);
        let target = validate_target_with(
            Url::parse("https://public.example/").unwrap(),
            false,
            lookup,
        )
        .unwrap();
        assert_eq!(target.addresses, ["93.184.215.14:443".parse().unwrap()]);
        let builder = pin_builder(reqwest::Client::builder(), &target);
        assert!(builder.build().is_ok());
        // a name whose lookup gives a private address is refused, trailing dot or not
        let lookup = table(&[
            ("inside.example", "10.1.2.3"),
            ("inside.example.", "10.1.2.3"),
        ]);
        for url in ["http://inside.example/", "http://inside.example./"] {
            let error = validate_target_with(Url::parse(url).unwrap(), false, &lookup).unwrap_err();
            assert!(error.contains("non-public"), "{url}: {error}");
        }
    }

    /// The pin holds for a host name with a trailing dot: the client connects to the validated
    /// address, never to what its own lookup of the name would give (here: nothing, the name
    /// exists only in the test's table).
    #[test]
    fn the_pin_holds_for_a_host_name_with_a_trailing_dot() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut served = 0;
            while served < 2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                    head.push(byte[0]);
                }
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\npinned",
                    )
                    .unwrap();
                served += 1;
            }
        });
        let lookup = table(&[
            ("pinned.invalid", "127.0.0.1"),
            ("pinned.invalid.", "127.0.0.1"),
        ]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for host in ["pinned.invalid", "pinned.invalid."] {
            let url = Url::parse(&format!("http://{host}:{port}/hook")).unwrap();
            assert_eq!(
                url.host_str(),
                Some(host),
                "the URL keeps the name as written"
            );
            let target = validate_target_with(url.clone(), true, &lookup).unwrap();
            let client = pin_builder(reqwest::Client::builder().no_proxy(), &target)
                .build()
                .unwrap();
            let body = runtime
                .block_on(async { client.get(url).send().await.unwrap().text().await.unwrap() });
            assert_eq!(body, "pinned", "{host}");
        }
        server.join().unwrap();
    }

    /// A proxy resolves the name of what it is asked for itself, so a pinned client goes to the
    /// validated address directly, whatever proxy the builder or the environment names.
    #[test]
    fn a_pinned_client_uses_no_proxy() {
        use std::io::{Read, Write};
        fn serve_once(answer: &'static str) -> u16 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
                    head.push(byte[0]);
                }
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            });
            port
        }
        let (port, proxy) = (serve_once("pinned"), serve_once("proxy"));
        let url = Url::parse(&format!("http://pinned.invalid:{port}/hook")).unwrap();
        let lookup = table(&[("pinned.invalid", "127.0.0.1")]);
        let target = validate_target_with(url.clone(), true, &lookup).unwrap();
        let proxied = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{proxy}")).unwrap());
        let client = pin_builder(proxied, &target).build().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let body =
            runtime.block_on(async { client.get(url).send().await.unwrap().text().await.unwrap() });
        assert_eq!(body, "pinned");
    }

    #[test]
    fn redirect_target_is_validated_before_following() {
        let source = Url::parse("http://example.com/start").unwrap();
        let location = "http://127.0.0.1:12345/private";
        assert!(validate_redirect(&source, reqwest::StatusCode::FOUND, location, false).is_err());
    }
}
