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
    if !matches!(url.scheme(), "http" | "https") {
        return Err("URL must use http or https".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "URL must include a host".to_string())?;
    let host_for_lookup = host.trim_start_matches('[').trim_end_matches(']');
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "URL must include a valid port".to_string())?;
    let addresses = if let Ok(ip) = host_for_lookup.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, port)]
    } else {
        (host_for_lookup, port)
            .to_socket_addrs()
            .map_err(|error| format!("Could not resolve URL host '{host}': {error}"))?
            .collect::<Vec<_>>()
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

pub(super) fn pin_builder(
    builder: reqwest::ClientBuilder,
    target: &ValidatedHttpTarget,
) -> reqwest::ClientBuilder {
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

pub(super) fn pin_blocking_builder(
    builder: reqwest::blocking::ClientBuilder,
    target: &ValidatedHttpTarget,
) -> reqwest::blocking::ClientBuilder {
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

fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip == std::net::Ipv4Addr::BROADCAST
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return is_non_public_ip(IpAddr::V4(mapped));
            }
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_unspecified()
                || ip.is_multicast()
        }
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
            "http://[::1]/",
            "http://[fe80::1]/",
            "http://[fc00::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:169.254.169.254]/",
            "http://[::]/",
            "http://[ff02::1]/",
        ] {
            let target = Url::parse(url).unwrap();
            assert!(validate_target(target, false).is_err(), "accepted {url}");
            assert!(validate_target(Url::parse(url).unwrap(), true).is_ok());
        }
    }

    #[test]
    fn resolves_and_pins_public_dns_target() {
        let target = validate_target(Url::parse("https://example.com/").unwrap(), false).unwrap();
        assert!(!target.addresses.is_empty());
        let builder = pin_builder(reqwest::Client::builder(), &target);
        assert!(builder.build().is_ok());
    }

    #[test]
    fn redirect_target_is_validated_before_following() {
        let source = Url::parse("http://example.com/start").unwrap();
        let location = "http://127.0.0.1:12345/private";
        assert!(validate_redirect(&source, reqwest::StatusCode::FOUND, location, false).is_err());
    }
}
