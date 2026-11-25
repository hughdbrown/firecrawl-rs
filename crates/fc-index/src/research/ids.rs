//! Paper identifiers.

use fc_core::index::Paper;

use super::Found;

/// A parsed paper reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaperRef {
    OpenAlex(String),
    Arxiv(String),
    Pmid(String),
    Pmcid(String),
    Doi(String),
}

impl PaperRef {
    /// Parse a canonical ID (digits: an OpenAlex work) or a source ID such as `arxiv:…`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.is_empty() || raw.len() > 512 || raw.chars().any(char::is_control) {
            return None;
        }
        if all_digits(raw) {
            return Some(Self::OpenAlex(raw.into()));
        }
        let (ns, id) = raw.split_once(':')?;
        let id = id.trim();
        match ns.to_ascii_lowercase().as_str() {
            "openalex" => {
                let n = id.trim_start_matches(['W', 'w']);
                all_digits(n).then(|| Self::OpenAlex(n.into()))
            }
            "arxiv" => arxiv_id(id).map(Self::Arxiv),
            "pmid" => all_digits(id).then(|| Self::Pmid(id.into())),
            "pmcid" => {
                let n = id
                    .strip_prefix("PMC")
                    .or_else(|| id.strip_prefix("pmc"))
                    .unwrap_or(id);
                all_digits(n).then(|| Self::Pmcid(format!("PMC{n}")))
            }
            "doi" => doi(id).map(|d| match d.strip_prefix("10.48550/arxiv.") {
                Some(a) if arxiv_id(a).is_some() => Self::Arxiv(a.into()),
                _ => Self::Doi(d),
            }),
            _ => None,
        }
    }
}

pub(super) fn all_digits(s: &str) -> bool {
    !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit())
}

/// An arXiv ID without its version: `2105.05233` or `math/0309136`.
pub(super) fn arxiv_id(s: &str) -> Option<String> {
    let s = s
        .trim()
        .trim_start_matches("http://arxiv.org/abs/")
        .trim_start_matches("https://arxiv.org/abs/");
    let base = match s.rfind('v') {
        Some(i) if i > 0 && all_digits(&s[i + 1..]) => &s[..i],
        _ => s,
    };
    let ok = !base.is_empty()
        && base.len() <= 32
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'/' | b'-'))
        && base.bytes().any(|b| b.is_ascii_digit())
        && !base.contains("..");
    ok.then(|| base.to_string())
}

/// A lowercase DOI without a resolver prefix.
pub(super) fn doi(s: &str) -> Option<String> {
    let s = s.trim().to_lowercase();
    let s = s
        .trim_start_matches("https://doi.org/")
        .trim_start_matches("http://doi.org/")
        .trim_start_matches("doi:");
    (s.starts_with("10.") && s.contains('/') && !s.contains(char::is_whitespace))
        .then(|| s.to_string())
}

/// Add an identifier, normalized.
pub(super) fn add(paper: &mut Paper, ns: &str, value: &str) {
    let value = match ns {
        "doi" => doi(value),
        "arxiv" => arxiv_id(value),
        _ => Some(value.trim().to_string()).filter(|v| !v.is_empty()),
    };
    if let Some(v) = value {
        let list = paper.ids.entry(ns.into()).or_default();
        if !list.contains(&v) {
            list.push(v);
        }
    }
}

/// Derive the arXiv ID hidden in an arXiv DOI, then the canonical and preferred IDs.
pub(super) fn assign(found: &mut Found) {
    let paper = &mut found.paper;
    let hidden: Vec<String> = paper
        .ids
        .get("doi")
        .into_iter()
        .flatten()
        .filter_map(|d| {
            let lower = d.to_lowercase();
            lower.strip_prefix("10.48550/arxiv.").and_then(arxiv_id)
        })
        .collect();
    for id in hidden {
        add(paper, "arxiv", &id);
    }
    let first = |ns: &str| {
        paper
            .ids
            .get(ns)
            .and_then(|v| v.first())
            .map(|v| format!("{ns}:{v}"))
    };
    let primary = ["arxiv", "pmid", "pmcid", "doi"]
        .iter()
        .find_map(|ns| first(ns));
    let openalex = found.openalex.clone();
    paper.primary_id = primary
        .or_else(|| openalex.as_ref().map(|n| format!("openalex:W{n}")))
        .unwrap_or_default();
    paper.paper_id = openalex.unwrap_or_else(|| paper.primary_id.clone());
}

/// Keys under which two sources' records are the same paper.
pub(super) fn keys(paper: &Paper) -> Vec<String> {
    let mut out: Vec<String> = paper
        .ids
        .iter()
        .flat_map(|(ns, ids)| {
            ids.iter()
                .map(move |v| format!("{ns}:{}", v.to_lowercase()))
        })
        .collect();
    if out.is_empty() {
        out.push(format!("title:{}", paper.title.to_lowercase()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_parse_and_normalize() {
        let ok = |s: &str| PaperRef::parse(s).unwrap();
        assert_eq!(ok("3162926177"), PaperRef::OpenAlex("3162926177".into()));
        assert_eq!(ok("openalex:W31"), PaperRef::OpenAlex("31".into()));
        assert_eq!(
            ok("arxiv:2105.05233v4"),
            PaperRef::Arxiv("2105.05233".into())
        );
        assert_eq!(
            ok("arxiv:math/0309136"),
            PaperRef::Arxiv("math/0309136".into())
        );
        assert_eq!(ok("PMID:27974379"), PaperRef::Pmid("27974379".into()));
        assert_eq!(ok("pmcid:5260009"), PaperRef::Pmcid("PMC5260009".into()));
        assert_eq!(ok("doi:10.1016/J.x"), PaperRef::Doi("10.1016/j.x".into()));
        assert_eq!(
            ok("doi:10.48550/arXiv.2105.05233"),
            PaperRef::Arxiv("2105.05233".into())
        );
        for bad in [
            "",
            "nope",
            "arxiv:",
            "arxiv:../../etc",
            "pmid:1x",
            "web:https://x",
            "doi:x",
        ] {
            assert_eq!(PaperRef::parse(bad), None, "{bad}");
        }
    }

    proptest::proptest! {
        #[test]
        fn parsing_never_panics(s in ".{0,80}") {
            let _ = PaperRef::parse(&s);
            let _ = PaperRef::parse(&format!("arxiv:{s}"));
            let _ = PaperRef::parse(&format!("doi:{s}"));
        }
    }
}
