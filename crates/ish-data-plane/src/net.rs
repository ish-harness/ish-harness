//! Address checks shared by everything that connects to a URL a client named: which addresses are
//! not on the public internet (private, loopback, link-local, shared, documentation, multicast and
//! the IPv6 transition ranges).

use std::net::{IpAddr, ToSocketAddrs};

/// Whether `ip` is not a public internet address.
pub fn is_non_public_ip(ip: IpAddr) -> bool {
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

/// The addresses of `host` (a name the system resolver is asked for, or an IP address as written
/// in a URL, brackets or not) when every one of them is public; `Err` with the reason when the
/// name does not resolve or an address is not public. Asks the resolver, so it blocks: the one
/// check for a client's URL when it is accepted and for each connection made to it later (the
/// addresses returned are the ones to connect to).
pub fn public_addresses(host: &str) -> Result<Vec<IpAddr>, String> {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let addresses: Vec<IpAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![ip],
        Err(_) => (host, 0)
            .to_socket_addrs()
            .map_err(|error| format!("cannot resolve '{host}': {error}"))?
            .map(|address| address.ip())
            .collect(),
    };
    if addresses.is_empty() {
        return Err(format!("'{host}' resolves to no address"));
    }
    match addresses.iter().find(|ip| is_non_public_ip(**ip)) {
        Some(ip) => Err(format!("its address {ip} is not public")),
        None => Ok(addresses),
    }
}

/// The host of `url` as [`public_addresses`] takes it; `Err` when it is not a URL with a host.
pub fn url_host(url: &str) -> Result<String, String> {
    let parsed = url::Url::parse(url).map_err(|error| format!("invalid URL '{url}': {error}"))?;
    parsed
        .host_str()
        .map(str::to_string)
        .ok_or_else(|| format!("URL '{url}' has no host"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses_are_the_hosts_addresses_only_when_all_are_public() {
        assert_eq!(
            public_addresses("93.184.216.34").unwrap(),
            ["93.184.216.34".parse::<IpAddr>().unwrap()]
        );
        assert_eq!(
            public_addresses("[2606:2800:220:1::1]").unwrap(),
            ["2606:2800:220:1::1".parse::<IpAddr>().unwrap()]
        );
        for private in [
            "127.0.0.1",
            "10.1.2.3",
            "169.254.169.254",
            "[::1]",
            "::ffff:10.0.0.1",
            "0.0.0.0",
        ] {
            let refused = public_addresses(private).unwrap_err();
            assert!(refused.contains("is not public"), "{private}: {refused}");
        }
        // a name: asked of the system resolver, and refused for the address it has
        let refused = public_addresses("localhost").unwrap_err();
        assert!(refused.contains("is not public"), "{refused}");
    }

    #[test]
    fn the_host_of_a_url_is_what_the_address_check_takes() {
        assert_eq!(
            url_host("http://Example.COM:8080/mcp").unwrap(),
            "example.com"
        );
        assert_eq!(url_host("https://[::1]:9/").unwrap(), "[::1]");
        assert_eq!(url_host("http://127.1/").unwrap(), "127.0.0.1");
        assert!(url_host("not a url").is_err());
        assert!(url_host("file:///etc/hosts")
            .unwrap_err()
            .contains("no host"));
    }
}
