//! Destination policy for user-controlled fetches (`TargetFetcher`, `WebhookClient`, browser and
//! sandbox egress).
//!
//! Callers must apply [`EgressPolicy::check_ip`] to the **exact** address used for each
//! connection attempt (connection-bound validation): never validate a name and then let a second,
//! unchecked lookup choose the address.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use fc_core::config::Config;
use fc_core::{ErrorCode, FcError};
use ipnet::IpNet;
use url::{Host, Url};

/// Why a destination or request was refused.
/// Response header the egress proxy sets on its own refusals (`policy`, `unreachable`,
/// `malformed`), so a client can tell a proxy refusal from an origin's 403/502.
pub const EGRESS_REFUSAL_HEADER: &str = "X-Ferrocrawl-Egress-Refusal";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyViolation {
    #[error("scheme `{0}` is not allowed (only http and https)")]
    Scheme(String),
    #[error("URLs with embedded credentials are not allowed")]
    Userinfo,
    #[error("URL has no host")]
    NoHost,
    #[error("port {0} is not in the allowed port list")]
    Port(u16),
    #[error("destination {0} is in a blocked address range ({1})")]
    BlockedAddress(IpAddr, &'static str),
    #[error("host `{0}` resolved to no addresses")]
    NoAddresses(String),
    #[error("request header `{0}` may not be set by callers")]
    Header(String),
}

impl From<PolicyViolation> for FcError {
    fn from(v: PolicyViolation) -> Self {
        let code = match v {
            PolicyViolation::Scheme(_) | PolicyViolation::Userinfo | PolicyViolation::NoHost => {
                ErrorCode::InvalidUrl
            }
            PolicyViolation::Header(_) => ErrorCode::BadRequest,
            PolicyViolation::Port(_)
            | PolicyViolation::BlockedAddress(..)
            | PolicyViolation::NoAddresses(_) => ErrorCode::UrlBlocked,
        };
        FcError::new(code, v.to_string())
    }
}

/// Caller-supplied headers that are always rejected (hop-by-hop, routing and proxy credentials).
const FORBIDDEN_HEADERS: &[&str] = &[
    "host",
    "proxy-authorization",
    "proxy-connection",
    "connection",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
];

/// Destination policy for one class of user-controlled fetches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressPolicy {
    block_private: bool,
    allowlist: Vec<IpNet>,
    allowed_ports: Vec<u16>,
    /// Refused besides the fixed ranges.
    denied: Vec<IpNet>,
    /// Refuse this machine's own networks, as they are at each check.
    deny_own: bool,
    /// Refuse IPv6 addresses the allowlist doesn't name.
    v4_only: bool,
}

impl EgressPolicy {
    /// Build from explicit parts.
    #[must_use]
    pub fn new(block_private: bool, allowlist: Vec<IpNet>, allowed_ports: Vec<u16>) -> Self {
        Self {
            block_private,
            allowlist,
            allowed_ports,
            denied: Vec::new(),
            deny_own: false,
            v4_only: false,
        }
    }

    /// Also refuse `networks`: what a gateway in a container is told about the host's own.
    #[must_use]
    pub fn with_denied(mut self, networks: Vec<IpNet>) -> Self {
        self.denied = networks;
        self
    }

    /// Also refuse IPv6, except what the allowlist names: for a gateway in a container, which
    /// can't see the host's present IPv6 networks.
    #[must_use]
    pub fn without_ipv6(mut self) -> Self {
        self.v4_only = true;
        self
    }

    /// The `TargetFetcher` / `WebhookClient` policy from configuration.
    ///
    /// # Errors
    /// If an allowlist entry is not a valid CIDR.
    pub fn from_config(config: &Config) -> Result<Self, FcError> {
        let allowlist = config
            .security
            .target_allowlist_cidrs
            .iter()
            .map(|c| {
                c.parse::<IpNet>()
                    .or_else(|_| c.parse::<IpAddr>().map(IpNet::from))
                    .map_err(|_| {
                        FcError::bad_request(format!(
                            "invalid CIDR `{c}` in target_allowlist_cidrs"
                        ))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut policy = Self::new(
            config.security.block_private_networks,
            allowlist,
            config.fetch.allowed_ports.clone(),
        );
        policy.deny_own = true;
        Ok(policy)
    }

    /// Ports permitted for target URLs.
    #[must_use]
    pub fn allowed_ports(&self) -> &[u16] {
        &self.allowed_ports
    }

    /// Validate a URL before any connection: scheme, userinfo, host, port, and IP-literal hosts.
    ///
    /// Hostnames are *not* resolved here; the resolver applies [`Self::check_ip`] to each address.
    ///
    /// # Errors
    /// The first violated rule.
    pub fn check_url(&self, url: &Url) -> Result<(), PolicyViolation> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(PolicyViolation::Scheme(url.scheme().to_string()));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(PolicyViolation::Userinfo);
        }
        let host = url.host().ok_or(PolicyViolation::NoHost)?;
        let port = url.port_or_known_default().ok_or(PolicyViolation::NoHost)?;
        if !self.allowed_ports.contains(&port) {
            return Err(PolicyViolation::Port(port));
        }
        match host {
            Host::Ipv4(ip) => self.check_ip(IpAddr::V4(ip)),
            Host::Ipv6(ip) => self.check_ip(IpAddr::V6(ip)),
            Host::Domain(_) => Ok(()),
        }
    }

    /// Validate one resolved destination address.
    ///
    /// # Errors
    /// If the address is in a blocked range and not allowlisted.
    pub fn check_ip(&self, ip: IpAddr) -> Result<(), PolicyViolation> {
        if self.allowlist.iter().any(|net| net.contains(&ip)) {
            return Ok(());
        }
        if !self.block_private {
            return Ok(());
        }
        let reason = blocked_range(ip).or_else(|| self.own_range(ip));
        match reason {
            Some(reason) => Err(PolicyViolation::BlockedAddress(ip, reason)),
            None => Ok(()),
        }
    }

    fn own_range(&self, ip: IpAddr) -> Option<&'static str> {
        if within(ip, &self.denied) {
            return Some(OWN);
        }
        if self.v4_only && ip.is_ipv6() {
            return Some("IPv6, which this gateway does not reach");
        }
        self.deny_own
            .then(|| own_range(ip, crate::own::own_networks()))?
    }

    /// The addresses of `addrs` a connection may use at all. A gateway without IPv6 leaves those
    /// out, rather than refuse every site that has both kinds.
    #[must_use]
    pub fn usable(&self, mut addrs: Vec<IpAddr>) -> Vec<IpAddr> {
        if self.v4_only && self.block_private {
            addrs.retain(|ip| ip.is_ipv4() || self.check_ip(*ip).is_ok());
        }
        addrs
    }

    /// Validate every address a name resolved to. A name with *any* blocked address is refused
    /// entirely, so a mixed public/private answer cannot be used for a later rebinding hop.
    ///
    /// # Errors
    /// No addresses, or any blocked address.
    pub fn check_resolved(&self, host: &str, addrs: &[IpAddr]) -> Result<(), PolicyViolation> {
        if addrs.is_empty() {
            return Err(PolicyViolation::NoAddresses(host.to_string()));
        }
        addrs.iter().try_for_each(|ip| self.check_ip(*ip))
    }
}

/// Reject caller-supplied headers that could re-route or smuggle requests.
///
/// # Errors
/// The first forbidden header.
pub fn check_request_headers(headers: &BTreeMap<String, String>) -> Result<(), PolicyViolation> {
    for name in headers.keys() {
        let lower = name.to_ascii_lowercase();
        if FORBIDDEN_HEADERS.contains(&lower.as_str()) || lower.starts_with("proxy-") {
            return Err(PolicyViolation::Header(name.clone()));
        }
    }
    Ok(())
}

/// Whether two URLs share an origin (scheme, host, port).
#[must_use]
pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Headers to send after a redirect from `from` to `to`: on a cross-origin hop, credential
/// headers and **all** caller-supplied headers are dropped (they apply to the initial origin).
#[must_use]
pub fn headers_for_redirect(
    from: &Url,
    to: &Url,
    headers: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    if same_origin(from, to) {
        return headers.clone();
    }
    headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("accept-language"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn v4_in(ip: Ipv4Addr, net: [u8; 4], prefix: u8) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    };
    (u32::from(ip) & mask) == (u32::from(Ipv4Addr::from(net)) & mask)
}

fn blocked_v4(ip: Ipv4Addr) -> Option<&'static str> {
    const RANGES: &[([u8; 4], u8, &str)] = &[
        ([0, 0, 0, 0], 8, "this-network"),
        ([10, 0, 0, 0], 8, "private"),
        ([100, 64, 0, 0], 10, "carrier-grade NAT"),
        ([127, 0, 0, 0], 8, "loopback"),
        ([169, 254, 0, 0], 16, "link-local / cloud metadata"),
        ([172, 16, 0, 0], 12, "private"),
        ([192, 0, 0, 0], 24, "IETF protocol assignments"),
        ([192, 0, 2, 0], 24, "documentation"),
        ([192, 88, 99, 0], 24, "6to4 relay anycast"),
        ([192, 168, 0, 0], 16, "private"),
        ([198, 18, 0, 0], 15, "benchmarking"),
        ([198, 51, 100, 0], 24, "documentation"),
        ([203, 0, 113, 0], 24, "documentation"),
        ([224, 0, 0, 0], 4, "multicast"),
        ([240, 0, 0, 0], 4, "reserved / broadcast"),
    ];
    RANGES
        .iter()
        .find(|(net, p, _)| v4_in(ip, *net, *p))
        .map(|(_, _, why)| *why)
}

const OWN: &str = "this machine's own network";

fn within(ip: IpAddr, networks: &[IpNet]) -> bool {
    let hit = |ip: IpAddr| networks.iter().any(|net| net.contains(&ip));
    hit(ip) || embedded_v4(ip).is_some_and(|v4| hit(IpAddr::V4(v4)))
}

/// Why `ip` is refused on a machine with `own` networks. What can't be known is refused.
fn own_range(ip: IpAddr, own: std::io::Result<Vec<IpNet>>) -> Option<&'static str> {
    match own {
        Ok(networks) => within(ip, &networks).then_some(OWN),
        Err(_) => Some("unknown to be outside this machine's networks"),
    }
}

/// The IPv4 address an IPv6 one stands for (mapped, NAT64, 6to4), which is where it leads.
fn embedded_v4(ip: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V6(ip) = ip else { return None };
    let [a, b, c, d, e, f, g, h] = ip.segments();
    let v4 = |high: u16, low: u16| Ipv4Addr::from((u32::from(high) << 16) | u32::from(low));
    match (a, b) {
        (0, 0) => ip.to_ipv4_mapped(),
        (0x64, 0xff9b) if [c, d, e, f] == [0; 4] => Some(v4(g, h)),
        (0x2002, high) => Some(v4(high, c)),
        _ => None,
    }
}

fn blocked_v6(ip: Ipv6Addr) -> Option<&'static str> {
    let seg = ip.segments();
    if ip.is_unspecified() {
        return Some("unspecified");
    }
    if ip.is_loopback() {
        return Some("loopback");
    }
    // Embedded IPv4: mapped (::ffff:0:0/96), compatible (::/96), NAT64 (64:ff9b::/96), 6to4.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return blocked_v4(v4);
    }
    if seg[0..6] == [0, 0, 0, 0, 0, 0] {
        let v4 = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            seg[6] as u8,
            (seg[7] >> 8) as u8,
            seg[7] as u8,
        );
        return Some(blocked_v4(v4).unwrap_or("IPv4-compatible (deprecated)"));
    }
    if seg[0] == 0x64 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0] {
        let v4 = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            seg[6] as u8,
            (seg[7] >> 8) as u8,
            seg[7] as u8,
        );
        return blocked_v4(v4);
    }
    if seg[0] == 0x64 && seg[1] == 0xff9b && seg[2] == 1 {
        return Some("local-use NAT64");
    }
    if seg[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (seg[1] >> 8) as u8,
            seg[1] as u8,
            (seg[2] >> 8) as u8,
            seg[2] as u8,
        );
        return blocked_v4(v4).map(|_| "6to4 with blocked embedded IPv4");
    }
    match seg[0] {
        s if s & 0xfe00 == 0xfc00 => Some("unique local (incl. fd00:ec2::254 metadata)"),
        s if s & 0xffc0 == 0xfe80 => Some("link-local"),
        s if s & 0xffc0 == 0xfec0 => Some("site-local (deprecated)"),
        s if s & 0xff00 == 0xff00 => Some("multicast"),
        0x2001 if seg[1] == 0x0db8 => Some("documentation"),
        0x0100 if seg[1..4] == [0, 0, 0] => Some("discard-only"),
        _ => None,
    }
}

/// The blocked range an address falls into, if any.
#[must_use]
pub fn blocked_range(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => blocked_v6(v6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> EgressPolicy {
        EgressPolicy::new(true, Vec::new(), vec![80, 443, 8080, 8443])
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn ssrf_table_blocks_private_and_special_ranges() {
        let p = policy();
        for target in [
            "http://127.0.0.1/",
            "http://10.1.2.3/",
            "http://172.16.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://100.64.0.1/",
            "http://0.0.0.0/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:a9fe:a9fe]/",
            "http://[fd00:ec2::254]/",
            "http://[fe80::1]/",
            "http://[64:ff9b::7f00:1]/",
            "http://[2002:7f00:1::]/",
            "http://[64:ff9b:1::7f00:1]/", // local-use NAT64 (RFC 8215), whatever it embeds
            "http://[64:ff9b:1:ffff::1]/",
            "http://2130706433/", // decimal 127.0.0.1
            "http://0x7f.0.0.1/", // hex
            "http://0177.0.0.1/", // octal
            "http://127.1/",      // short form
            "http://[::]/",
            "http://224.0.0.1/",
        ] {
            let u = url(target);
            assert!(
                matches!(p.check_url(&u), Err(PolicyViolation::BlockedAddress(..))),
                "{target} (parsed as {u}) must be blocked"
            );
        }
    }

    #[test]
    fn public_addresses_and_names_pass_url_check() {
        let p = policy();
        for target in [
            "https://93.184.215.14/",
            "https://example.com/a",
            "http://[2606:4700::1111]/",
        ] {
            assert!(p.check_url(&url(target)).is_ok(), "{target}");
        }
    }

    #[test]
    fn url_rules() {
        let p = policy();
        assert_eq!(
            p.check_url(&url("ftp://example.com/")),
            Err(PolicyViolation::Scheme("ftp".into()))
        );
        assert_eq!(
            p.check_url(&url("https://u:p@example.com/")),
            Err(PolicyViolation::Userinfo)
        );
        assert_eq!(
            p.check_url(&url("https://example.com:22/")),
            Err(PolicyViolation::Port(22))
        );
        assert!(p.check_url(&url("http://example.com:8080/")).is_ok());
        assert!(p.check_url(&url("file:///etc/passwd")).is_err());
    }

    #[test]
    fn allowlist_permits_test_loopback_only() {
        let p = EgressPolicy::new(
            true,
            vec!["127.0.0.1/32".parse().unwrap()],
            vec![80, 443, 41234],
        );
        assert!(p.check_url(&url("http://127.0.0.1:41234/")).is_ok());
        assert!(p.check_url(&url("http://127.0.0.2:41234/")).is_err());
        assert!(p.check_url(&url("http://127.0.0.1:41235/")).is_err());
    }

    #[test]
    fn default_config_blocks_loopback_and_nondefault_ports() {
        let p = EgressPolicy::from_config(&Config::default()).unwrap();
        assert!(p.check_url(&url("http://127.0.0.1/")).is_err());
        assert_eq!(
            p.check_url(&url("http://example.com:3000/")),
            Err(PolicyViolation::Port(3000))
        );
    }

    #[test]
    fn denied_networks_are_refused_however_they_are_spelled() {
        let p = policy().with_denied(vec![
            "2600:1:2:3::/64".parse().unwrap(),
            "93.184.215.0/24".parse().unwrap(),
        ]);
        for target in [
            "http://[2600:1:2:3::9]/",
            "http://[2600:1:2:3:ffff::]:8080/",
            "http://93.184.215.14/",
            "http://[::ffff:93.184.215.14]/",
            "http://[64:ff9b::5db8:d70e]/",
            "http://[2002:5db8:d70e::1]/",
        ] {
            let refused = p.check_url(&url(target));
            assert!(
                matches!(refused, Err(PolicyViolation::BlockedAddress(_, why)) if why.contains("own")),
                "{target}: {refused:?}"
            );
            assert!(policy().check_url(&url(target)).is_ok(), "{target}");
        }
        for target in ["http://[2600:1:2:4::9]/", "http://93.184.216.14/"] {
            assert!(p.check_url(&url(target)).is_ok(), "{target}");
        }
        // The operator's allowlist wins, as over the fixed ranges.
        let mut allowed = p.clone();
        allowed.allowlist = vec!["2600:1:2:3::9/128".parse().unwrap()];
        assert!(allowed.check_url(&url("http://[2600:1:2:3::9]/")).is_ok());
        assert!(allowed.check_url(&url("http://[2600:1:2:3::8]/")).is_err());
    }

    #[test]
    fn own_addresses_come_from_the_interfaces_and_fail_closed() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        // A home LAN, a VPN that carries everything, and a server's public IPv4 interface.
        let interfaces = || {
            let net = |address: &str, mask: &str| crate::own::network(ip(address), Some(ip(mask)));
            vec![
                net("2601:1:2:3::10", "ffff:ffff:ffff:ffff::"),
                net("2a00:5::7", "e000::"),
                net("2c0f:1::7", "ffff:ffff:ffff::"),
                net("93.184.215.14", "255.255.255.0"),
                net("81.2.69.142", "0.0.0.0"),
            ]
        };
        for refused in [
            "2601:1:2:3::10",
            "2601:1:2:3:ffff::1",
            "2a00:5::7",
            "2c0f:1:0:ffff::1",
            "93.184.215.200",
            "81.2.69.142",
            "::ffff:81.2.69.142",
            "64:ff9b::5102:458e",
        ] {
            assert_eq!(
                own_range(ip(refused), Ok(interfaces())),
                Some(OWN),
                "{refused}"
            );
        }
        for allowed in [
            "2601:1:2:4::10",
            "2a00:5::8",
            "2606:4700::1111",
            "2c0f:1:1::1",
            "93.184.216.14",
            "81.2.69.143",
            "1.1.1.1",
        ] {
            assert_eq!(own_range(ip(allowed), Ok(interfaces())), None, "{allowed}");
        }
        assert_eq!(own_range(ip("1.1.1.1"), Ok(Vec::new())), None);
        let unknown = || Err(std::io::ErrorKind::Other.into());
        for any in ["1.1.1.1", "2606:4700::1111"] {
            assert!(own_range(ip(any), unknown()).is_some(), "{any}");
        }
    }

    #[test]
    fn a_gateway_without_ipv6_uses_the_ipv4_addresses_of_a_site() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let both = || vec![ip("2606:4700::1111"), ip("93.184.215.14")];
        let mut p = policy().without_ipv6();
        assert!(p.check_url(&url("http://[2606:4700::1111]/")).is_err());
        assert_eq!(p.usable(both()), [ip("93.184.215.14")]);
        assert!(p.usable(vec![ip("2606:4700::1111")]).is_empty());
        // A private IPv4 address still condemns the whole answer.
        let mixed = p.usable(vec![ip("93.184.215.14"), ip("10.0.0.5")]);
        assert!(p.check_resolved("a.test", &mixed).is_err());
        assert_eq!(policy().usable(both()), both());
        // The operator opts in by naming a network.
        p.allowlist = vec!["2606:4700::/32".parse().unwrap()];
        assert_eq!(p.usable(both()), both());
        assert!(p.check_url(&url("http://[2606:4700::1111]/")).is_ok());
        assert!(p.check_url(&url("http://[2607::1]/")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_configured_policy_refuses_every_address_of_this_machine() {
        let p = EgressPolicy::from_config(&Config::default()).unwrap();
        for net in crate::own::own_networks().unwrap() {
            assert!(p.check_ip(net.addr()).is_err(), "{net}");
        }
        assert!(p.check_ip("93.184.215.14".parse().unwrap()).is_ok());
    }

    #[test]
    fn mixed_resolution_is_refused_entirely() {
        let p = policy();
        let public: IpAddr = "93.184.215.14".parse().unwrap();
        let private: IpAddr = "10.0.0.5".parse().unwrap();
        assert!(p.check_resolved("a.test", &[public]).is_ok());
        assert!(p.check_resolved("a.test", &[public, private]).is_err());
        assert!(matches!(
            p.check_resolved("a.test", &[]),
            Err(PolicyViolation::NoAddresses(_))
        ));
    }

    #[test]
    fn forbidden_headers_are_rejected() {
        let mut h = BTreeMap::new();
        h.insert("X-Custom".to_string(), "1".to_string());
        assert!(check_request_headers(&h).is_ok());
        for bad in [
            "Host",
            "Proxy-Authorization",
            "Transfer-Encoding",
            "Connection",
            "proxy-foo",
        ] {
            let mut h = BTreeMap::new();
            h.insert(bad.to_string(), "x".to_string());
            assert!(check_request_headers(&h).is_err(), "{bad}");
        }
    }

    #[test]
    fn cross_origin_redirect_strips_caller_headers() {
        let mut h = BTreeMap::new();
        h.insert("Authorization".to_string(), "Bearer s".to_string());
        h.insert("Cookie".to_string(), "a=b".to_string());
        h.insert("X-Api-Key".to_string(), "k".to_string());
        h.insert("Accept-Language".to_string(), "de".to_string());
        let a = url("https://a.example/x");
        let same = headers_for_redirect(&a, &url("https://a.example/y"), &h);
        assert_eq!(same.len(), 4);
        let cross = headers_for_redirect(&a, &url("https://b.example/y"), &h);
        assert_eq!(cross.keys().collect::<Vec<_>>(), vec!["Accept-Language"]);
        let scheme_change = headers_for_redirect(&a, &url("http://a.example/y"), &h);
        assert!(!scheme_change.contains_key("Authorization"));
    }

    #[test]
    fn violations_map_to_error_codes() {
        assert_eq!(
            FcError::from(PolicyViolation::Userinfo).code,
            ErrorCode::InvalidUrl
        );
        let blocked = PolicyViolation::BlockedAddress("10.0.0.1".parse().unwrap(), "private");
        assert_eq!(FcError::from(blocked).code, ErrorCode::UrlBlocked);
    }

    proptest::proptest! {
        #[test]
        fn every_rfc1918_address_is_blocked(a in 0u8..=255, b in 0u8..=255, c in 0u8..=255) {
            let p = policy();
            proptest::prop_assert!(p.check_ip(IpAddr::V4(Ipv4Addr::new(10, a, b, c))).is_err());
            proptest::prop_assert!(p.check_ip(IpAddr::V4(Ipv4Addr::new(192, 168, b, c))).is_err());
            proptest::prop_assert!(p.check_ip(IpAddr::V4(Ipv4Addr::new(172, 16 + (a % 16), b, c))).is_err());
            // and its IPv4-mapped IPv6 form
            let mapped = Ipv4Addr::new(10, a, b, c).to_ipv6_mapped();
            proptest::prop_assert!(p.check_ip(IpAddr::V6(mapped)).is_err());
        }
    }
}
