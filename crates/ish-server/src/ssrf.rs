//! The public-address rule of a URL a request names for the server to connect to (an MCP server
//! of a session): the address ranges of `ish_data_plane::net`, which the webhook sender of ish-core
//! refuses too.

use ish_data_plane::net::is_non_public_ip;
use reqwest::Url;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

/// Refuse a URL that is not http or https or whose host is, or resolves to, a non-public address
/// (loopback, private, link-local, shared, documentation, multicast, reserved, and their IPv6
/// and IPv4-mapped forms). Returns the addresses that were checked; the reason, without the URL,
/// on refusal.
///
/// This is the check of a request. The connection itself is held to the same ranges by the
/// session API, which gives the MCP transport only addresses it has checked.
pub(crate) fn check_public_url(url: &str) -> Result<Vec<SocketAddr>, String> {
    check_public_url_with(url, LOOKUP_TIMEOUT, |host, port| {
        (host, port).to_socket_addrs().map(Iterator::collect)
    })
}

/// Longest a name lookup is waited for. The wait cannot be cancelled, so it also bounds how long
/// one can delay the server's stop.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

/// [`check_public_url`] with `resolve` as the name lookup.
fn check_public_url_with(
    url: &str,
    limit: Duration,
    resolve: impl FnOnce(&str, u16) -> std::io::Result<Vec<SocketAddr>> + Send + 'static,
) -> Result<Vec<SocketAddr>, String> {
    let url = Url::parse(url).map_err(|error| format!("invalid URL: {error}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("the URL must use http or https".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "the URL has no host".to_string())?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "the URL has no valid port".to_string())?;
    let addresses: Vec<SocketAddr> = match bare.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => {
            // on a thread of its own, which is left behind if the lookup does not answer
            let (answer, answered) = std::sync::mpsc::channel();
            let name = bare.to_string();
            std::thread::spawn(move || {
                let _ = answer.send(resolve(&name, port));
            });
            off_the_worker(|| answered.recv_timeout(limit))
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| format!("the host '{host}' could not be resolved"))?
        }
    };
    if addresses.is_empty() {
        return Err(format!("the host '{host}' resolved to no address"));
    }
    if let Some(address) = addresses.iter().find(|a| is_non_public_ip(a.ip())) {
        return Err(format!(
            "the host '{host}' is a non-public address ({})",
            address.ip()
        ));
    }
    Ok(addresses)
}

/// Run `work`, which blocks, with the other tasks of this runtime worker moved off it.
pub(crate) fn off_the_worker<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

#[cfg(test)]
mod tests {
    use super::{check_public_url, check_public_url_with, LOOKUP_TIMEOUT};

    #[test]
    fn a_name_lookup_that_does_not_answer_is_given_up() {
        let (answer, wait) = std::sync::mpsc::channel::<()>();
        let started = std::time::Instant::now();
        let refused = check_public_url_with(
            "http://silent.test/",
            std::time::Duration::from_millis(100),
            move |_, port| {
                let _ = wait.recv_timeout(std::time::Duration::from_secs(3));
                Ok(vec![([93, 184, 216, 34], port).into()])
            },
        );
        assert!(refused.unwrap_err().contains("could not be resolved"));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        drop(answer);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_slow_name_lookup_does_not_hold_a_worker() {
        let (answer, wait) = std::sync::mpsc::channel();
        let lookup = tokio::spawn(async move {
            check_public_url_with("http://slow.test/", LOOKUP_TIMEOUT, move |_, port| {
                // answered by another task, which needs the worker this one was on
                wait.recv_timeout(std::time::Duration::from_secs(5))
                    .map_err(std::io::Error::other)?;
                Ok(vec![([93, 184, 216, 34], port).into()])
            })
        });
        let other = tokio::spawn(async move { answer.send(()) });
        assert_eq!(
            lookup.await.unwrap(),
            Ok(vec![([93, 184, 216, 34], 80).into()])
        );
        other.await.unwrap().unwrap();
    }

    #[test]
    fn refuses_non_public_and_non_http_urls_and_accepts_public_literals() {
        for url in [
            "http://127.0.0.1:9/mcp",
            "http://10.2.3.4/",
            "http://172.16.1.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest",
            "http://100.64.0.1/",
            "http://[::1]/",
            "http://[fe80::1]/",
            "http://[fc00::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::]/",
            "http://0.0.0.0/",
            "http://localhost:9/mcp",
            "ftp://8.8.8.8/",
            "not a url",
        ] {
            assert!(check_public_url(url).is_err(), "accepted {url}");
        }
        for url in ["https://8.8.8.8/mcp", "http://[2606:4700::1111]/"] {
            assert!(check_public_url(url).is_ok(), "refused {url}");
        }
    }
}
