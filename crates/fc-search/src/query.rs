//! Query text: operators the engine adds, and operators it interprets itself.

use fc_core::{FcError, FcResult};
use url::{Host, Url};

/// The academic sites behind the `research` category (the pinned docs name the first three
/// "and similar").
pub(crate) const RESEARCH_SITES: &[&str] = &[
    "arxiv.org",
    "nature.com",
    "pubmed.ncbi.nlm.nih.gov",
    "pmc.ncbi.nlm.nih.gov",
    "biorxiv.org",
    "medrxiv.org",
    "science.org",
    "sciencedirect.com",
    "springer.com",
    "ieee.org",
    "acm.org",
    "plos.org",
    "semanticscholar.org",
    "scholar.google.com",
    "openreview.net",
    "aclanthology.org",
    "jstor.org",
    "wiley.com",
    "researchgate.net",
    "ssrn.com",
];

/// How many research sites are spelled out in the query; engines reject very long queries. The
/// rest still pass the result filter.
const RESEARCH_SITES_IN_QUERY: usize = 8;

const MAX_DOMAINS: usize = 100;

/// Check `includeDomains` / `excludeDomains`: bare hostnames only, so no entry can smuggle a
/// search operator into the query. Returns them lowercased.
///
/// # Errors
/// `BAD_REQUEST` naming the first bad entry.
pub fn check_domains(field: &str, domains: &[String]) -> FcResult<Vec<String>> {
    if domains.len() > MAX_DOMAINS {
        return Err(FcError::bad_request(format!(
            "{field} may hold at most {MAX_DOMAINS} domains"
        )));
    }
    domains
        .iter()
        .map(|raw| {
            let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
            let label = |l: &str| {
                (1..=63).contains(&l.len())
                    && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                    && !l.starts_with('-')
                    && !l.ends_with('-')
            };
            let ascii = match Host::parse(&host) {
                Ok(Host::Domain(d)) => Some(d),
                _ => None,
            };
            ascii
                .filter(|d| d.len() <= 253 && d.contains('.') && d.split('.').all(label))
                .ok_or_else(|| {
                    FcError::bad_request(format!(
                        "{field}: `{raw}` is not a hostname (use `example.com`, without protocol or path)"
                    ))
                })
        })
        .collect()
}

/// Whether `host` is `domain` or one of its subdomains.
pub(crate) fn within(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// A `site:` group for `domains`.
pub(crate) fn sites(domains: &[impl AsRef<str>]) -> String {
    let list: Vec<String> = domains
        .iter()
        .map(|d| format!("site:{}", d.as_ref()))
        .collect();
    match list.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        _ => format!("({})", list.join(" OR ")),
    }
}

/// The `site:` group of the `research` category.
pub(crate) fn research_sites() -> String {
    sites(
        RESEARCH_SITES
            .get(..RESEARCH_SITES_IN_QUERY)
            .unwrap_or(RESEARCH_SITES),
    )
}

pub(crate) fn is_research(url: &Url) -> bool {
    url.host_str()
        .is_some_and(|host| RESEARCH_SITES.iter().any(|site| within(host, site)))
}

pub(crate) fn is_pdf(url: &Url) -> bool {
    let path = url.path().to_ascii_lowercase();
    path.ends_with(".pdf") || path.contains("/pdf/")
}

/// The documented image-size operators.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ImageSize {
    /// `imagesize:WxH`.
    pub exact: Option<(u32, u32)>,
    /// `larger:WxH`.
    pub at_least: Option<(u32, u32)>,
}

impl ImageSize {
    pub(crate) fn is_set(self) -> bool {
        self != Self::default()
    }

    /// An image of unknown size never satisfies an operator.
    pub(crate) fn allows(self, size: Option<(u32, u32)>) -> bool {
        let exact = self.exact.is_none_or(|want| size == Some(want));
        let at_least = self
            .at_least
            .is_none_or(|(w, h)| size.is_some_and(|(x, y)| x >= w && y >= h));
        exact && at_least
    }
}

fn dimensions(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once(['x', 'X'])?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// Take `imagesize:` and `larger:` out of an image query. Engines disagree on these operators,
/// so the result filter applies them instead.
pub(crate) fn take_image_size(query: &str) -> (String, ImageSize) {
    let mut size = ImageSize::default();
    let words: Vec<&str> = query
        .split_whitespace()
        .filter(|word| {
            let slot = match word.split_once(':') {
                Some(("imagesize", v)) => dimensions(v).map(|d| (d, true)),
                Some(("larger", v)) => dimensions(v).map(|d| (d, false)),
                _ => None,
            };
            match slot {
                Some((d, true)) => size.exact = Some(d),
                Some((d, false)) => size.at_least = Some(d),
                None => return true,
            }
            false
        })
        .collect();
    (words.join(" "), size)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn only_bare_hostnames_are_domains() {
        assert_eq!(
            check_domains(
                "includeDomains",
                &strings(&["Docs.Example.com", "bücher.de"])
            )
            .unwrap(),
            ["docs.example.com", "xn--bcher-kva.de"]
        );
        for bad in [
            "https://example.com",
            "example.com/path",
            "example.com:80",
            "a.com) OR (site:b.com",
            "a.com site:b.com",
            "localhost",
            "10.0.0.1",
            "",
            "-a.com",
        ] {
            let err = check_domains("includeDomains", &strings(&[bad])).unwrap_err();
            assert!(err.message.contains("includeDomains"), "{bad}: {err}");
        }
        let many = vec!["a.com".to_string(); MAX_DOMAINS + 1];
        assert!(check_domains("excludeDomains", &many).is_err());
    }

    #[test]
    fn domains_match_whole_labels() {
        assert!(within("example.com", "example.com"));
        assert!(within("docs.example.com", "example.com"));
        assert!(!within("notexample.com", "example.com"));
        assert!(!within("example.com.evil.net", "example.com"));
    }

    #[test]
    fn image_size_operators_become_filters() {
        let (text, size) = take_image_size("sunset imagesize:1920x1080");
        assert_eq!(text, "sunset");
        assert!(size.allows(Some((1920, 1080))));
        assert!(!size.allows(Some((1921, 1080))) && !size.allows(None));
        let (_, size) = take_image_size("mountain wallpaper larger:2560x1440");
        assert!(size.allows(Some((2560, 1440))) && size.allows(Some((4000, 3000))));
        assert!(!size.allows(Some((2560, 1000))) && !size.allows(None));
        let (text, size) = take_image_size("larger:than life");
        assert_eq!(text, "larger:than life");
        assert!(!size.is_set() && size.allows(None));
    }

    #[test]
    fn categories_recognize_their_urls() {
        let url = |s: &str| Url::parse(s).unwrap();
        assert!(is_research(&url("https://www.nature.com/articles/x")));
        assert!(!is_research(&url("https://nature.com.evil.net/")));
        assert!(is_pdf(&url("https://a.com/x.PDF?dl=1")));
        assert!(is_pdf(&url("https://arxiv.org/pdf/2401.00001")));
        assert!(!is_pdf(&url("https://a.com/pdf-tools")));
    }
}
