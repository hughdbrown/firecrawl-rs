//! Who may call a listener, by the names a request carries.
//!
//! A listener on loopback can be reached by every page in the user's browser. Two headers that a
//! page can't choose tell such requests apart: `Host` is not one of ours when a page's own name was
//! made to resolve to this machine (DNS rebinding), and `Origin` names the page that sent the
//! request. Programs send no `Origin`. The REST API and the MCP server both use this.

use std::net::IpAddr;

/// The names a listener answers to and the pages that may use it.
#[derive(Debug, Clone, Default)]
pub struct Callers {
    /// Host names and addresses: lowercase, without port or brackets.
    hosts: Vec<String>,
    /// Any address is one of ours, since the listener is on all of them. A page can't make its own
    /// name an address.
    any_address: bool,
    /// Origins, lowercase, without a trailing slash.
    origins: Vec<String>,
    /// Pages that the listener itself serves may use it.
    own_pages: bool,
}

/// Why a request is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    Host,
    Origin,
}

/// The host without its port, lowercase and without IPv6 brackets.
fn bare(authority: &str) -> String {
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or_default(),
        None => authority.split(':').next().unwrap_or_default(),
    };
    host.to_ascii_lowercase()
}

fn origin(url: &str) -> String {
    url.trim_end_matches('/').to_ascii_lowercase()
}

impl Callers {
    /// For a listener bound to `ip`. The port plays no part, so that a forwarded one works.
    #[must_use]
    pub fn of(ip: IpAddr) -> Self {
        let mut hosts = ["127.0.0.1", "localhost", "::1"].map(String::from).to_vec();
        hosts.push(ip.to_string());
        Self {
            hosts,
            any_address: ip.is_unspecified(),
            ..Self::default()
        }
    }

    /// Also answer to these names.
    #[must_use]
    pub fn and_hosts(mut self, names: &[String]) -> Self {
        self.hosts
            .extend(names.iter().map(|name| match name.parse() {
                Ok(IpAddr::V6(ip)) => ip.to_string(),
                _ => bare(name),
            }));
        self
    }

    /// Also answer to the host of `url`. An empty or unusable URL adds nothing.
    #[must_use]
    pub fn and_host_of(mut self, url: &str) -> Self {
        if let Ok(url) = url::Url::parse(url) {
            self.hosts.extend(url.host_str().map(bare));
        }
        self
    }

    /// Also let pages of these origins in, such as `https://app.example`.
    #[must_use]
    pub fn and_origins(mut self, origins: &[String]) -> Self {
        self.origins.extend(origins.iter().map(|o| origin(o)));
        self
    }

    /// Also let pages at the origin of `url` in.
    #[must_use]
    pub fn and_origin_of(mut self, url: &str) -> Self {
        if let Ok(url) = url::Url::parse(url) {
            self.origins.push(url.origin().ascii_serialization());
        }
        self
    }

    /// Also let the pages in that the listener itself serves.
    #[must_use]
    pub fn and_own_pages(mut self) -> Self {
        self.own_pages = true;
        self
    }

    fn answers_to(&self, authority: &str) -> bool {
        let host = bare(authority);
        self.hosts.contains(&host) || (self.any_address && host.parse::<IpAddr>().is_ok())
    }

    /// Whether a request may go further.
    ///
    /// `authorities` is every value that names the host: the `Host` headers and the target's
    /// authority. A request without any is refused. `from` is its `Origin`.
    ///
    /// # Errors
    /// What is unknown about it.
    pub fn admit(&self, authorities: &[&str], from: Option<&str>) -> Result<(), Refused> {
        if authorities.is_empty() || !authorities.iter().all(|a| self.answers_to(a)) {
            return Err(Refused::Host);
        }
        let Some(from) = from.map(str::to_ascii_lowercase) else {
            return Ok(());
        };
        let own = || {
            ["http://", "https://"].iter().any(|scheme| {
                from.strip_prefix(scheme)
                    .is_some_and(|page| authorities.iter().all(|a| a.eq_ignore_ascii_case(page)))
            })
        };
        if self.origins.contains(&from) || (self.own_pages && own()) {
            return Ok(());
        }
        Err(Refused::Origin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ip: &str) -> Callers {
        Callers::of(ip.parse().unwrap())
    }

    fn host(callers: &Callers, host: &str) -> bool {
        callers.admit(&[host], None).is_ok()
    }

    #[test]
    fn only_our_names_are_answered_to() {
        let callers = at("127.0.0.1")
            .and_hosts(&["MCP.example:443".into(), "fe80::1".into()])
            .and_host_of("https://Scrape.example/base")
            .and_host_of("")
            .and_host_of("nonsense");
        for ok in [
            "127.0.0.1:3002",
            "localhost",
            "LOCALHOST:1",
            "[::1]:3002",
            "mcp.example",
            "[fe80::1]:80",
            "scrape.example:8443",
        ] {
            assert!(host(&callers, ok), "{ok}");
        }
        for bad in [
            "",
            "rebind.evil.example:3002",
            "127.0.0.1.evil.example",
            "localhost.evil.example",
            "evil.example#localhost",
            "192.168.1.5:3002",
            "0.0.0.0:3002",
            "::1",
        ] {
            assert!(!host(&callers, bad), "{bad}");
        }
        assert_eq!(callers.admit(&[], None), Err(Refused::Host));
        // Every name has to be ours.
        let two = ["localhost", "evil.example"];
        assert_eq!(callers.admit(&two, None), Err(Refused::Host));
    }

    #[test]
    fn a_listener_on_every_address_answers_to_addresses_but_not_to_names() {
        let callers = at("0.0.0.0");
        for ok in [
            "192.168.1.5:3002",
            "10.0.0.1",
            "[fd00::2]:3002",
            "localhost",
        ] {
            assert!(host(&callers, ok), "{ok}");
        }
        assert!(!host(&callers, "box.local"));
        let one = at("192.168.1.5");
        assert!(host(&one, "192.168.1.5:3002") && host(&one, "127.0.0.1"));
        assert!(!host(&one, "192.168.1.6"));
    }

    #[test]
    fn pages_need_a_known_origin() {
        let plain = at("127.0.0.1");
        let listed = plain
            .clone()
            .and_origins(&["https://App.example/".into()])
            .and_origin_of("https://scrape.example:8443/base");
        let own = plain.clone().and_own_pages();
        let host = ["localhost:3002"];
        for (callers, origin, ok) in [
            (&plain, "http://localhost:3002", false),
            (&own, "http://localhost:3002", true),
            (&own, "https://LOCALHOST:3002", true),
            (&own, "http://localhost:9999", false),
            (&own, "http://127.0.0.1:3002", false),
            (&own, "http://localhost", false),
            (&own, "null", false),
            (&own, "", false),
            (&own, "file://", false),
            (&own, "ftp://localhost:3002", false),
            (&listed, "https://app.example", true),
            (&listed, "http://app.example", false),
            (&listed, "https://app.example.evil", false),
            (&listed, "https://scrape.example:8443", true),
            (&listed, "https://scrape.example", false),
        ] {
            assert_eq!(callers.admit(&host, Some(origin)).is_ok(), ok, "{origin}");
        }
    }
}
