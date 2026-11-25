//! `[indexes]` and `[tools]`: the specialized indexes (M15) and the tool registry (M16).
//!
//! Base URLs come only from here. They may point at private mirrors; callers can never
//! override them.

use serde::{Deserialize, Serialize};

/// Free public sources behind the research, developer and gov indexes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct IndexesConfig {
    /// Optional keys. Each only raises a limit or adds a source.
    pub github_token: String,
    pub api_data_gov_key: String,
    pub courtlistener_token: String,
    pub semantic_scholar_key: String,
    pub openalex_key: String,
    /// User agent for upstream APIs. Empty = `fetch.user_agent`.
    pub user_agent: String,
    /// Per-request timeout of one upstream call.
    pub timeout_secs: u64,
    /// Deadline of one whole index request; unfinished sources are reported as missing.
    pub deadline_secs: u64,
    /// Minimum delay between requests to one upstream, on top of its own documented minimum.
    pub min_interval_ms: u64,
    pub cache_ttl_secs: u64,
    pub cache_entries: u64,
    pub base_urls: IndexBaseUrls,
    pub local: LocalIndexConfig,
}

impl Default for IndexesConfig {
    fn default() -> Self {
        Self {
            github_token: String::new(),
            api_data_gov_key: String::new(),
            courtlistener_token: String::new(),
            semantic_scholar_key: String::new(),
            openalex_key: String::new(),
            user_agent: String::new(),
            timeout_secs: 15,
            deadline_secs: 30,
            min_interval_ms: 100,
            cache_ttl_secs: 3600,
            cache_entries: 2048,
            base_urls: IndexBaseUrls::default(),
            local: LocalIndexConfig::default(),
        }
    }
}

/// Upstream base URLs. An empty string turns that source off.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct IndexBaseUrls {
    pub openalex: String,
    pub arxiv: String,
    pub europepmc: String,
    pub semantic_scholar: String,
    pub uniprot: String,
    pub github: String,
    pub ecfr: String,
    pub federal_register: String,
    pub courtlistener: String,
    pub govinfo: String,
    /// Congress.gov; used with `api_data_gov_key`.
    pub congress: String,
}

impl Default for IndexBaseUrls {
    fn default() -> Self {
        Self {
            openalex: "https://api.openalex.org".into(),
            // The mirror arXiv sets aside for programmatic access.
            arxiv: "https://export.arxiv.org".into(),
            europepmc: "https://www.ebi.ac.uk/europepmc/webservices/rest".into(),
            semantic_scholar: "https://api.semanticscholar.org".into(),
            uniprot: "https://rest.uniprot.org".into(),
            github: "https://api.github.com".into(),
            ecfr: "https://www.ecfr.gov".into(),
            federal_register: "https://www.federalregister.gov".into(),
            courtlistener: "https://www.courtlistener.com".into(),
            govinfo: "https://api.govinfo.gov".into(),
            congress: "https://api.congress.gov".into(),
        }
    }
}

/// The local full-text index, filled from crawls of the hosts listed in `sources`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct LocalIndexConfig {
    /// Directory of the index. Empty = no local index.
    pub dir: String,
    pub retention_hours: u64,
    /// Bytes of one page that are indexed.
    pub max_page_bytes: usize,
    pub sources: Vec<LocalSourceConfig>,
}

impl Default for LocalIndexConfig {
    fn default() -> Self {
        Self {
            dir: String::new(),
            retention_hours: 30 * 24,
            max_page_bytes: 512 * 1024,
            sources: Vec::new(),
        }
    }
}

/// Which index a local source feeds.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LocalSourceKind {
    Developer,
    Gov,
}

/// One opted-in site.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LocalSourceConfig {
    /// The documentation source ID callers pass in developer `sources`.
    pub id: String,
    pub kind: LocalSourceKind,
    /// Exact hosts.
    pub hosts: Vec<String>,
    /// Path prefixes. Empty = the whole host.
    #[serde(default)]
    pub path_prefixes: Vec<String>,
    /// Gov only: `us` or `us-xx`.
    #[serde(default)]
    pub jurisdiction: String,
}

/// The Alexandria-compatible tool registry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ToolsConfig {
    /// Off: every Alexandria request is refused with 403.
    pub enabled: bool,
    /// Provider IDs this operator turned off.
    pub disabled_providers: Vec<String>,
    /// Skills one principal can save.
    pub max_skills: usize,
    /// Optional key that enables the FRED provider.
    pub fred_key: String,
    /// SEC EDGAR asks for a contact in the user agent. Empty = the index user agent.
    pub sec_user_agent: String,
    pub base_urls: ToolBaseUrls,
    /// Operator-declared HTTP providers, in the format of the bundled ones.
    pub providers: Vec<ProviderSpec>,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            disabled_providers: Vec::new(),
            max_skills: 200,
            fred_key: String::new(),
            sec_user_agent: String::new(),
            base_urls: ToolBaseUrls::default(),
            providers: Vec::new(),
        }
    }
}

/// Base URLs of the bundled providers. An empty string turns that provider off. The `github`
/// and `openalex` providers use `indexes.base_urls`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ToolBaseUrls {
    pub wikipedia: String,
    pub wikidata: String,
    pub crates_io: String,
    pub npm: String,
    pub pypi: String,
    pub sec_edgar: String,
    pub open_meteo: String,
    pub open_meteo_geocoding: String,
    pub fred: String,
    pub world_bank: String,
}

impl Default for ToolBaseUrls {
    fn default() -> Self {
        Self {
            wikipedia: "https://en.wikipedia.org".into(),
            wikidata: "https://www.wikidata.org".into(),
            crates_io: "https://crates.io".into(),
            npm: "https://registry.npmjs.org".into(),
            pypi: "https://pypi.org".into(),
            sec_edgar: "https://data.sec.gov".into(),
            open_meteo: "https://api.open-meteo.com".into(),
            open_meteo_geocoding: "https://geocoding-api.open-meteo.com".into(),
            fred: "https://api.stlouisfed.org".into(),
            world_bank: "https://api.worldbank.org".into(),
        }
    }
}

/// A provider: GET requests that return JSON. The bundled providers and the operator's own
/// (`[[tools.providers]]`) are declared the same way.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderSpec {
    pub id: String,
    pub name: String,
    pub description: String,
    pub category: String,
    /// Bundled providers take theirs from `base_urls`.
    #[serde(default)]
    pub base_url: String,
    /// Request header that carries `key`, such as `authorization`.
    #[serde(default)]
    pub key_header: String,
    /// Query parameter that carries `key`, for services that take it there.
    #[serde(default)]
    pub key_param: String,
    #[serde(default)]
    pub key: String,
    /// The provider is off without a key.
    #[serde(default)]
    pub key_required: bool,
    /// Websites this provider covers, for domain matching.
    #[serde(default)]
    pub domains: Vec<String>,
    pub capabilities: Vec<CapabilitySpec>,
}

/// One GET endpoint of a [`ProviderSpec`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CapabilitySpec {
    /// Provider-relative address, such as `series/observations`.
    pub id: String,
    pub name: String,
    pub description: String,
    /// Path under `base_url`, with an optional fixed query string; `{option}` path segments
    /// are filled from the call's options, and the other options become query parameters.
    pub path: String,
    #[serde(default)]
    pub options: Vec<OptionSpec>,
    /// Groups of option names; a call must set at least one option of each group.
    #[serde(default)]
    pub requires_one_of: Vec<Vec<String>>,
    /// The options that page through results, when the capability has pages.
    #[serde(default)]
    pub pagination: Option<PaginationSpec>,
    /// Key of the response that holds the records. Empty = the whole response.
    #[serde(default)]
    pub key: String,
    /// What a successful response holds.
    #[serde(default)]
    pub response: String,
}

/// One option of a [`CapabilitySpec`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OptionSpec {
    pub name: String,
    /// `string` (the default), `integer`, `number` or `boolean`.
    #[serde(default, rename = "type")]
    pub kind: String,
    /// Name of the query parameter, when it differs from `name`.
    #[serde(default)]
    pub param: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub description: String,
    /// A value for the contract's example call.
    #[serde(default)]
    pub example: String,
}

/// Which options page through a capability's results.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PaginationSpec {
    /// The page-size option.
    pub limit: String,
    /// The page-number or offset option.
    pub cursor: String,
    /// `page` or `offset`.
    pub style: String,
}

impl IndexesConfig {
    /// Problems as `(key, message)`.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let b = &self.base_urls;
        let mut out = bad_urls(
            "indexes.base_urls",
            &[
                ("openalex", &b.openalex),
                ("arxiv", &b.arxiv),
                ("europepmc", &b.europepmc),
                ("semantic_scholar", &b.semantic_scholar),
                ("uniprot", &b.uniprot),
                ("github", &b.github),
                ("ecfr", &b.ecfr),
                ("federal_register", &b.federal_register),
                ("courtlistener", &b.courtlistener),
                ("govinfo", &b.govinfo),
                ("congress", &b.congress),
            ],
        );
        let mut seen = std::collections::BTreeSet::new();
        for (i, s) in self.local.sources.iter().enumerate() {
            let key = format!("indexes.local.sources[{i}]");
            if s.id.trim().is_empty() || !seen.insert(&s.id) {
                out.push((format!("{key}.id"), "must be non-empty and unique".into()));
            }
            if s.hosts.is_empty() {
                out.push((format!("{key}.hosts"), "must list at least one host".into()));
            }
        }
        out
    }
}

impl ToolsConfig {
    /// Problems as `(key, message)`.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let b = &self.base_urls;
        let mut out = bad_urls(
            "tools.base_urls",
            &[
                ("wikipedia", &b.wikipedia),
                ("wikidata", &b.wikidata),
                ("crates_io", &b.crates_io),
                ("npm", &b.npm),
                ("pypi", &b.pypi),
                ("sec_edgar", &b.sec_edgar),
                ("open_meteo", &b.open_meteo),
                ("open_meteo_geocoding", &b.open_meteo_geocoding),
                ("fred", &b.fred),
                ("world_bank", &b.world_bank),
            ],
        );
        for (i, p) in self.providers.iter().enumerate() {
            let key = format!("tools.providers[{i}]");
            out.extend(
                p.problems()
                    .into_iter()
                    .map(|(k, m)| (format!("{key}.{k}"), m)),
            );
            if p.base_url.is_empty() {
                out.push((format!("{key}.base_url"), "is required".into()));
            }
        }
        out
    }
}

impl ProviderSpec {
    /// Problems as `(key, message)`, keys relative to the provider.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, String)> {
        let slug = |s: &str, slash: bool| {
            !s.is_empty()
                && s.bytes().all(|c| {
                    c.is_ascii_lowercase()
                        || c.is_ascii_digit()
                        || matches!(c, b'-' | b'_')
                        || (slash && c == b'/')
                })
                && !s.starts_with('/')
                && !s.ends_with('/')
                && !s.contains("//")
        };
        let mut out = Vec::new();
        if !slug(&self.id, false) || self.id == "firecrawl" {
            out.push((
                "id".into(),
                "must be a lowercase slug other than `firecrawl`".into(),
            ));
        }
        if !slug(&self.category, false) || self.category == "skills" {
            out.push((
                "category".into(),
                "must be a lowercase slug other than `skills`".into(),
            ));
        }
        out.extend(
            bad_urls("", &[("base_url", &self.base_url)])
                .into_iter()
                .map(|(k, m)| (k.trim_start_matches('.').to_string(), m)),
        );
        for (j, c) in self.capabilities.iter().enumerate() {
            let key = format!("capabilities[{j}]");
            if !slug(&c.id, true) {
                out.push((
                    format!("{key}.id"),
                    "must be lowercase slugs joined by `/`".into(),
                ));
            }
            let known = |name: &String| c.options.iter().any(|o| &o.name == name);
            if !c.requires_one_of.iter().flatten().all(known) {
                out.push((
                    format!("{key}.requires_one_of"),
                    "names an option the capability does not have".into(),
                ));
            }
            if let Some(p) = &c.pagination
                && !(known(&p.limit)
                    && known(&p.cursor)
                    && matches!(p.style.as_str(), "page" | "offset"))
            {
                out.push((
                    format!("{key}.pagination"),
                    "must name two options and the style `page` or `offset`".into(),
                ));
            }
            for (k, o) in c.options.iter().enumerate() {
                if !matches!(
                    o.kind.as_str(),
                    "" | "string" | "integer" | "number" | "boolean"
                ) {
                    out.push((
                        format!("{key}.options[{k}].type"),
                        "must be `string`, `integer`, `number` or `boolean`".into(),
                    ));
                }
            }
        }
        out
    }
}

fn bad_urls(prefix: &str, urls: &[(&str, &String)]) -> Vec<(String, String)> {
    urls.iter()
        .filter(|(_, u)| {
            !u.is_empty()
                && !url::Url::parse(u)
                    .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
        })
        .map(|(name, _)| {
            (
                format!("{prefix}.{name}"),
                "must be an http(s) URL, or empty to turn the source off".into(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_every_key_is_optional() {
        assert!(IndexesConfig::default().problems().is_empty());
        assert!(ToolsConfig::default().problems().is_empty());
        let parsed: IndexesConfig = toml::from_str("github_token = \"x\"").unwrap();
        assert_eq!(parsed.base_urls, IndexBaseUrls::default());
    }

    #[test]
    fn bad_keys_are_named() {
        let mut c = IndexesConfig::default();
        c.base_urls.github = "file:///etc".into();
        c.local.sources.push(LocalSourceConfig {
            id: String::new(),
            kind: LocalSourceKind::Developer,
            hosts: vec![],
            path_prefixes: vec![],
            jurisdiction: String::new(),
        });
        let keys: Vec<String> = c.problems().into_iter().map(|p| p.0).collect();
        assert!(
            keys.contains(&"indexes.base_urls.github".to_string()),
            "{keys:?}"
        );
        assert!(keys.contains(&"indexes.local.sources[0].id".to_string()));
        assert!(keys.contains(&"indexes.local.sources[0].hosts".to_string()));
        let t: ToolsConfig = toml::from_str(
            "[[providers]]\nid='firecrawl'\nname='x'\ndescription='x'\ncategory='x'\n\
             base_url='ftp://x'\n[[providers.capabilities]]\nid='A/'\nname='x'\n\
             description='x'\npath='x'\nrequires_one_of=[['nope']]\n",
        )
        .unwrap();
        assert_eq!(t.problems().len(), 4, "{:?}", t.problems());
    }
}
