//! This machine's own networks: its interface addresses, and the networks directly attached to
//! them.
//!
//! Private ranges don't cover them. IPv6 has no NAT, so a machine and everything else on its LAN
//! have globally routable addresses, and whoever this machine fetches a page from sees one. A
//! page that redirects there would otherwise read services nobody outside can reach.
//!
//! A short prefix says nothing about what is near: a VPN that carries all traffic has one. An
//! interface with a prefix shorter than /48 (IPv6) or /16 (IPv4) counts with its address only.
//! Attached networks with a longer one are refused whole because their other hosts are the operator's neighbours.
//! On a server with a public IPv4 address those may be strangers' public sites; an operator who
//! needs one lists it in `security.target_allowlist_cidrs`. Networks behind a router (another
//! VLAN of the same delegated prefix) can't be recognized from here.

use std::io;
use std::net::IpAddr;

use ipnet::IpNet;

/// Interfaces with a wider mask than these (a tunnel that carries everything) count with their
/// address only.
const WIDEST_V4: u8 = 16;
const WIDEST_V6: u8 = 48;

/// The network to refuse for an interface with `address` and `mask`.
pub(crate) fn network(address: IpAddr, mask: Option<IpAddr>) -> IpNet {
    let alone = IpNet::from(address);
    let widest = if address.is_ipv4() {
        WIDEST_V4
    } else {
        WIDEST_V6
    };
    mask.and_then(|mask| ipnet::ip_mask_to_prefix(mask).ok())
        // macOS can report a mask that is not one; a LAN's IPv6 prefix is 64.
        .or(address.is_ipv6().then_some(64))
        .filter(|prefix| *prefix >= widest)
        .and_then(|prefix| IpNet::new(address, prefix).ok())
        .map_or(alone, |net| net.trunc())
}

/// Every network this machine is on right now. Addresses come and go (privacy addresses, another
/// Wi-Fi), so this is asked for each connection.
///
/// # Errors
/// When the system can't list its interfaces.
#[cfg(unix)]
pub fn own_networks() -> io::Result<Vec<IpNet>> {
    use nix::sys::socket::SockaddrStorage;
    let ip = |address: &SockaddrStorage| {
        let v4 = address.as_sockaddr_in().map(|a| IpAddr::V4(a.ip()));
        v4.or_else(|| address.as_sockaddr_in6().map(|a| IpAddr::V6(a.ip())))
    };
    let mut networks: Vec<IpNet> = nix::ifaddrs::getifaddrs()?
        .filter_map(|interface| {
            let mask = interface.netmask.as_ref().and_then(ip);
            Some(network(interface.address.as_ref().and_then(ip)?, mask))
        })
        .collect();
    networks.sort_unstable();
    networks.dedup();
    Ok(networks)
}

/// See above.
///
/// # Errors
/// Always: there is no way to ask here.
#[cfg(not(unix))]
pub fn own_networks() -> io::Result<Vec<IpNet>> {
    Err(io::ErrorKind::Unsupported.into())
}

/// The public IPv4 networks of [`own_networks`], for a gateway in a container, which can't see
/// them itself and refuses IPv6 anyway ([`crate::EgressPolicy::without_ipv6`]).
///
/// # Errors
/// As [`own_networks`].
pub fn own_public_ipv4() -> io::Result<Vec<IpNet>> {
    let mut networks = own_networks()?;
    networks
        .retain(|net| net.addr().is_ipv4() && crate::egress::blocked_range(net.addr()).is_none());
    Ok(networks)
}

/// The arguments that keep a gateway away from the host's own networks, of which `public_ipv4`
/// are the ones it must be told. They are arguments, so a gateway image that doesn't know them
/// fails to start.
#[must_use]
pub fn gateway_arguments(public_ipv4: &[IpNet]) -> Vec<String> {
    let list: Vec<String> = public_ipv4.iter().map(ToString::to_string).collect();
    let mut args = vec!["--without-ipv6".to_owned()];
    if !list.is_empty() {
        args.push(format!("--deny-cidrs={}", list.join(",")));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_interface_stands_for_its_network_unless_that_is_everything() {
        let net = |address: &str, mask: Option<&str>| {
            network(address.parse().unwrap(), mask.map(|m| m.parse().unwrap())).to_string()
        };
        let lan = Some("ffff:ffff:ffff:ffff::");
        assert_eq!(net("2001:db8:1:2::9", lan), "2001:db8:1:2::/64");
        assert_eq!(
            net("2001:db8:1:2::9", Some("ffff:ffff:ffff::")),
            "2001:db8:1::/48"
        );
        assert_eq!(net("203.0.113.7", Some("255.255.255.0")), "203.0.113.0/24");
        // Point to point, and tunnels that carry everything.
        assert_eq!(
            net("203.0.113.7", Some("255.255.255.255")),
            "203.0.113.7/32"
        );
        assert_eq!(net("203.0.113.7", Some("0.0.0.0")), "203.0.113.7/32");
        assert_eq!(net("2001:db8::9", Some("ffff::")), "2001:db8::9/128");
        // No mask, or not one.
        assert_eq!(net("203.0.113.7", None), "203.0.113.7/32");
        assert_eq!(net("2001:db8:1:2::9", None), "2001:db8:1:2::/64");
        assert_eq!(
            net("2001:db8:1:2::9", Some("255.0.255.0")),
            "2001:db8:1:2::/64"
        );
    }

    #[cfg(unix)]
    #[test]
    fn this_machine_knows_its_networks() {
        let networks = own_networks().unwrap();
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(
            networks.iter().any(|n| n.contains(&loopback)),
            "{networks:?}"
        );
        for public in own_public_ipv4().unwrap() {
            assert!(networks.contains(&public) && public.addr().is_ipv4());
            assert!(!public.contains(&loopback));
        }
    }
}
