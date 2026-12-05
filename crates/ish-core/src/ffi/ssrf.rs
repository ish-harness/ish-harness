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
            let value = u32::from(ip);
            ip4_range(value, 0x0000_0000, 8) // this network
                || ip4_range(value, 0x0a00_0000, 8) // private
                || ip4_range(value, 0x6440_0000, 10) // shared address space
                || ip4_range(value, 0x7f00_0000, 8) // loopback
                || ip4_range(value, 0xa9fe_0000, 16) // link-local
                || ip4_range(value, 0xac10_0000, 12) // private
                || ip4_range(value, 0xc000_0000, 24) // IETF protocol assignments
                || ip4_range(value, 0xc000_0200, 24) // documentation
                || ip4_range(value, 0xc058_6300, 24) // deprecated 6to4 relay anycast
                || ip4_range(value, 0xc0a8_0000, 16) // private
                || ip4_range(value, 0xc612_0000, 15) // benchmarking
                || ip4_range(value, 0xc633_6400, 24) // documentation
                || ip4_range(value, 0xcb00_7100, 24) // documentation
                || ip4_range(value, 0xe000_0000, 4) // multicast
                || ip4_range(value, 0xf000_0000, 4) // reserved, including broadcast
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return is_non_public_ip(IpAddr::V4(mapped));
            }
            let value = u128::from(ip);
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_multicast()
                || !ip6_range(value, 0x2000_0000_0000_0000_0000_0000_0000_0000, 3)
                || ip6_range(value, 0x2001_0000_0000_0000_0000_0000_0000_0000, 23)
                || ip6_range(value, 0x2001_0db8_0000_0000_0000_0000_0000_0000, 32)
                || ip6_range(value, 0x2001_0002_0000_0000_0000_0000_0000_0000, 48)
                || ip6_range(value, 0x2001_0010_0000_0000_0000_0000_0000_0000, 28)
                || ip6_range(value, 0x2001_0020_0000_0000_0000_0000_0000_0000, 28)
                || ip6_range(value, 0x2002_0000_0000_0000_0000_0000_0000_0000, 16)
                || ip6_range(value, 0x3fff_0000_0000_0000_0000_0000_0000_0000, 20)
        }
    }
}

fn ip4_range(address: u32, network: u32, prefix: u8) -> bool {
    address & (u32::MAX << (32 - prefix)) == network
}

fn ip6_range(address: u128, network: u128, prefix: u8) -> bool {
    address & (u128::MAX << (128 - prefix)) == network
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
