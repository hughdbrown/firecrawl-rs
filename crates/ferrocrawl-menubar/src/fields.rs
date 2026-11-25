//! The options the settings window offers.

use serde::Serialize;
use serde_json::Value;

/// How a value is edited and checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Kind {
    /// `host:port`.
    Socket,
    /// An `http://` or `https://` URL.
    Url,
    Text,
    Bool,
    /// Unset (the security profile decides), on or off.
    Tristate,
    Number {
        min: u64,
        max: u64,
    },
    Choice {
        options: &'static [&'static str],
    },
    /// IP addresses or networks.
    Networks,
    Ports,
    /// Never sent to the window; only whether it is set.
    Secret,
}

/// One option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Field {
    pub key: &'static str,
    pub kind: Kind,
    pub label: &'static str,
    pub help: &'static str,
}

/// A titled set of options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Group {
    pub title: &'static str,
    pub fields: &'static [Field],
}

const fn field(key: &'static str, kind: Kind, label: &'static str, help: &'static str) -> Field {
    Field {
        key,
        kind,
        label,
        help,
    }
}

const fn hours(key: &'static str, label: &'static str) -> Field {
    field(
        key,
        Kind::Number {
            min: 1,
            max: 87_600,
        },
        label,
        "Hours.",
    )
}

/// Every option, in display order.
pub const GROUPS: &[Group] = &[
    Group {
        title: "Server",
        fields: &[
            field(
                "server.bind",
                Kind::Socket,
                "API address",
                "Where the API listens. Anything but loopback (127.0.0.1 or ::1) exposes it to your network and requires the shared profile and an API key.",
            ),
            field(
                "server.admin_bind",
                Kind::Socket,
                "Metrics address",
                "Metrics have no authentication, so this must stay on loopback.",
            ),
            field(
                "server.public_base_url",
                Kind::Url,
                "Public URL",
                "The URL clients use. Follows the API address unless you changed it.",
            ),
            field(
                "server.rate_limit_per_minute",
                Kind::Number {
                    min: 0,
                    max: 1_000_000,
                },
                "Requests per minute",
                "Per API key. 0 means no limit.",
            ),
        ],
    },
    Group {
        title: "Security",
        fields: &[
            field(
                "security.profile",
                Kind::Choice {
                    options: &["local", "shared"],
                },
                "Profile",
                "local: one trusted user on this machine. shared: reachable from a network; weakening options are off unless you allow them.",
            ),
            field(
                "security.allow_ignore_robots",
                Kind::Tristate,
                "Requests may ignore robots.txt",
                "Profile default: allowed under local, refused under shared.",
            ),
            field(
                "security.allow_skip_tls_verification",
                Kind::Tristate,
                "Requests may skip TLS verification",
                "Profile default: allowed under local, refused under shared.",
            ),
            field(
                "security.allow_code_execution",
                Kind::Tristate,
                "Requests may run code in the browser sandbox",
                "Profile default: allowed under local, refused under shared.",
            ),
            field(
                "security.block_private_networks",
                Kind::Bool,
                "Block private networks",
                "Keeps scrapes away from this machine, your LAN and cloud metadata services.",
            ),
            field(
                "security.target_allowlist_cidrs",
                Kind::Networks,
                "Allowed private networks",
                "Exceptions to the block, one address or network per line, such as 192.168.1.20 or 10.0.0.0/24.",
            ),
        ],
    },
    Group {
        title: "Fetching",
        fields: &[
            field(
                "fetch.respect_robots_default",
                Kind::Bool,
                "Respect robots.txt",
                "Applies to every request that doesn't say otherwise.",
            ),
            field(
                "fetch.allowed_ports",
                Kind::Ports,
                "Allowed ports",
                "Ports that scrapes may connect to.",
            ),
            field(
                "fetch.per_host_concurrency",
                Kind::Number { min: 1, max: 100 },
                "Requests per host",
                "At the same time.",
            ),
        ],
    },
    Group {
        title: "Language model",
        fields: &[
            field(
                "llm.enabled",
                Kind::Bool,
                "Use a language model",
                "Needed for JSON, summary and question formats.",
            ),
            field(
                "llm.base_url",
                Kind::Url,
                "Endpoint",
                "An OpenAI-compatible URL. Ollama's is http://localhost:11434/v1.",
            ),
            field("llm.model", Kind::Text, "Model", "Required when enabled."),
            field(
                "llm.api_key",
                Kind::Secret,
                "API key",
                "Leave empty for a local endpoint.",
            ),
            field(
                "llm.zdr_safe",
                Kind::Bool,
                "Approved for zero data retention",
                "Only if this endpoint keeps nothing it is sent.",
            ),
        ],
    },
    Group {
        title: "Search",
        fields: &[
            field(
                "search.provider",
                Kind::Choice {
                    options: &["searxng", "duckduckgo", "none"],
                },
                "Provider",
                "searxng: your own SearXNG service. duckduckgo: needs nothing installed, but sends your queries to DuckDuckGo. none: search is off.",
            ),
            field(
                "search.searxng_url",
                Kind::Url,
                "SearXNG URL",
                "Where your SearXNG service answers (`just searxng-up` starts one).",
            ),
            field(
                "search.fallback",
                Kind::Choice {
                    options: &["none", "duckduckgo"],
                },
                "Fallback",
                "Used when the provider fails or finds nothing.",
            ),
        ],
    },
    Group {
        title: "Specialized indexes",
        fields: &[
            field(
                "indexes.github_token",
                Kind::Secret,
                "GitHub token",
                "Raises GitHub's limits and adds code and skill search.",
            ),
            field(
                "indexes.api_data_gov_key",
                Kind::Secret,
                "api.data.gov key",
                "Adds GovInfo and Congress.gov to gov search.",
            ),
            field(
                "indexes.courtlistener_token",
                Kind::Secret,
                "CourtListener token",
                "Raises CourtListener's limits.",
            ),
            field(
                "indexes.semantic_scholar_key",
                Kind::Secret,
                "Semantic Scholar key",
                "Adds Semantic Scholar to paper search.",
            ),
            field(
                "indexes.openalex_key",
                Kind::Secret,
                "OpenAlex key",
                "Raises OpenAlex's limits.",
            ),
            field(
                "indexes.deadline_secs",
                Kind::Number { min: 1, max: 300 },
                "Time limit",
                "Seconds for one index request.",
            ),
        ],
    },
    Group {
        title: "Tools",
        fields: &[
            field(
                "tools.enabled",
                Kind::Bool,
                "Tool registry",
                "Data providers and skills. Off: tool requests are refused.",
            ),
            field(
                "tools.max_skills",
                Kind::Number {
                    min: 0,
                    max: 10_000,
                },
                "Saved skills",
                "Per API key.",
            ),
            field(
                "tools.fred_key",
                Kind::Secret,
                "FRED key",
                "Adds the FRED provider.",
            ),
            field(
                "tools.sec_user_agent",
                Kind::Text,
                "SEC EDGAR user agent",
                "SEC asks for a contact address. Empty uses the index user agent.",
            ),
        ],
    },
    Group {
        title: "Browser sessions",
        fields: &[
            field(
                "interact.resume_ttl_secs",
                Kind::Number {
                    min: 0,
                    max: 86_400,
                },
                "Keep scraped pages open",
                "Seconds a page stays open for interact after a browser scrape. 0 closes it at once; its cookies are kept either way.",
            ),
            field(
                "interact.max_sessions",
                Kind::Number { min: 1, max: 100 },
                "Open sessions",
                "At the same time.",
            ),
            field(
                "interact.session_ttl_secs",
                Kind::Number {
                    min: 1,
                    max: 86_400,
                },
                "Session length",
                "Seconds, for sessions that continue a scrape.",
            ),
            field(
                "interact.activity_ttl_secs",
                Kind::Number {
                    min: 1,
                    max: 86_400,
                },
                "Idle limit",
                "Seconds without use before a session ends.",
            ),
            field(
                "interact.sandbox_memory",
                Kind::Text,
                "Sandbox memory",
                "For code a session runs, such as 512m or 2g.",
            ),
        ],
    },
    Group {
        title: "Storage",
        fields: &[
            hours("storage.job_retention_hours", "Keep job results"),
            hours("storage.artifact_retention_hours", "Keep artifacts"),
            hours("storage.past_url_retention_hours", "Keep URL history"),
        ],
    },
    Group {
        title: "Webhooks",
        fields: &[field(
            "storage.webhook_secret",
            Kind::Secret,
            "Signing secret",
            "Signs webhook deliveries. Without it they are unsigned.",
        )],
    },
    Group {
        title: "Logging",
        fields: &[
            field(
                "log.level",
                Kind::Choice {
                    options: &["error", "warn", "info", "debug", "trace"],
                },
                "Level",
                "info and more detailed levels may log URLs.",
            ),
            field(
                "log.max_files",
                Kind::Number { min: 0, max: 100 },
                "Old log files kept",
                "",
            ),
        ],
    },
];

/// The field with this key.
#[must_use]
pub fn find(key: &str) -> Option<&'static Field> {
    GROUPS.iter().flat_map(|g| g.fields).find(|f| f.key == key)
}

impl Field {
    /// Where the value sits in the serialized configuration.
    #[must_use]
    pub fn pointer(&self) -> String {
        format!("/{}", self.key.replace('.', "/"))
    }

    /// Check a value from the window and bring it into the configuration's form.
    ///
    /// # Errors
    /// What is wrong with it, for the user.
    pub fn check(&self, value: &Value) -> Result<Value, String> {
        match self.kind {
            Kind::Socket => {
                let text = string(value)?;
                let addr: std::net::SocketAddr = text.parse().map_err(|_| {
                    "must be an address and port, such as 127.0.0.1:3002".to_string()
                })?;
                if addr.port() == 0 {
                    return Err("must have a port other than 0".into());
                }
                Ok(addr.to_string().into())
            }
            Kind::Url => {
                let text = string(value)?;
                let url = url::Url::parse(text).map_err(|e| format!("is not a URL: {e}"))?;
                if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                    return Err("must start with http:// or https:// and name a host".into());
                }
                Ok(text.into())
            }
            Kind::Text => {
                let text = string(value)?;
                if text.chars().any(char::is_control) {
                    return Err("must not contain control characters".into());
                }
                Ok(text.into())
            }
            Kind::Bool => value
                .is_boolean()
                .then(|| value.clone())
                .ok_or_else(|| "must be on or off".into()),
            Kind::Tristate => (value.is_boolean() || value.is_null())
                .then(|| value.clone())
                .ok_or_else(|| "must be on, off or the profile default".into()),
            Kind::Number { min, max } => value
                .as_u64()
                .filter(|n| (min..=max).contains(n))
                .map(Value::from)
                .ok_or_else(|| format!("must be a whole number from {min} to {max}")),
            Kind::Choice { options } => value
                .as_str()
                .filter(|v| options.contains(v))
                .map(Value::from)
                .ok_or_else(|| format!("must be one of {}", options.join(", "))),
            Kind::Networks => list(value, |item| {
                let text = string(item)?;
                let known = text.parse::<ipnet::IpNet>().is_ok()
                    || text.parse::<std::net::IpAddr>().is_ok();
                known
                    .then(|| Value::from(text))
                    .ok_or_else(|| format!("`{text}` is not an IP address or network"))
            }),
            Kind::Ports => list(value, |item| {
                item.as_u64()
                    .filter(|p| (1..=65_535).contains(p))
                    .map(Value::from)
                    .ok_or_else(|| format!("{item} is not a port"))
            }),
            Kind::Secret => Err("must be changed as a secret".into()),
        }
    }
}

fn string(value: &Value) -> Result<&str, String> {
    value
        .as_str()
        .map(str::trim)
        .ok_or_else(|| "must be text".into())
}

fn list(value: &Value, check: impl Fn(&Value) -> Result<Value, String>) -> Result<Value, String> {
    let items = value.as_array().ok_or("must be a list")?;
    let mut out: Vec<Value> = Vec::new();
    for item in items {
        let item = check(item)?;
        if !out.contains(&item) {
            out.push(item);
        }
    }
    Ok(out.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::config::Config;
    use serde_json::json;

    #[test]
    fn every_field_names_a_real_configuration_key() {
        let config = serde_json::to_value(Config::default()).unwrap();
        for field in GROUPS.iter().flat_map(|g| g.fields) {
            let value = config.pointer(&field.pointer());
            assert!(value.is_some(), "{}", field.key);
            // Defaults pass their own check (secrets are handled separately).
            if field.kind != Kind::Secret {
                assert_eq!(
                    field.check(value.unwrap()).as_ref(),
                    Ok(value.unwrap()),
                    "{}",
                    field.key
                );
            }
        }
    }

    #[test]
    fn keys_are_unique() {
        let mut keys: Vec<_> = GROUPS
            .iter()
            .flat_map(|g| g.fields)
            .map(|f| f.key)
            .collect();
        let n = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), n);
    }

    #[test]
    fn bad_values_are_rejected() {
        let cases = [
            ("server.bind", json!("localhost")),
            ("server.bind", json!("127.0.0.1:0")),
            ("server.bind", json!(3002)),
            ("server.public_base_url", json!("ftp://x")),
            ("llm.base_url", json!("file:///etc/passwd")),
            ("server.rate_limit_per_minute", json!(-1)),
            ("server.rate_limit_per_minute", json!(1.5)),
            ("security.profile", json!("open")),
            ("security.allow_ignore_robots", json!("yes")),
            ("security.target_allowlist_cidrs", json!(["10.0.0.0/33"])),
            ("security.target_allowlist_cidrs", json!("10.0.0.0/8")),
            ("fetch.allowed_ports", json!([0])),
            ("fetch.allowed_ports", json!([65_536])),
            ("llm.model", json!("a\nb")),
            ("search.provider", json!("google")),
            ("search.fallback", json!("searxng")),
            ("storage.job_retention_hours", json!(0)),
            ("llm.api_key", json!("x")),
        ];
        for (key, value) in cases {
            assert!(find(key).unwrap().check(&value).is_err(), "{key} = {value}");
        }
        // Where the data is kept is not offered: the window would show a default that the
        // service doesn't use, and changing it moves nothing.
        assert!(find("storage.database_url").is_none() && find("storage.blob_dir").is_none());
    }

    #[test]
    fn values_are_normalized() {
        let check = |key: &str, v: Value| find(key).unwrap().check(&v).unwrap();
        assert_eq!(check("server.bind", json!(" [::1]:80 ")), json!("[::1]:80"));
        assert_eq!(
            check("fetch.allowed_ports", json!([80, 80, 443])),
            json!([80, 443])
        );
        assert_eq!(
            check(
                "security.target_allowlist_cidrs",
                json!([" 10.0.0.1 ", "fd00::/8"])
            ),
            json!(["10.0.0.1", "fd00::/8"])
        );
    }
}
