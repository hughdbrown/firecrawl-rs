//! Legal citations: printed forms and citation IDs.
//!
//! IDs: `us:usc:42:1983`, `us:cfr:21:101.9`, `us:fr:90:12345`, `us:pl:117-2`, and for cases the
//! reporter: `us:us:5:137`, `us:f3d:12:345`.

use std::sync::OnceLock;

use fc_core::{FcError, FcResult};
use regex::Regex;

/// A parsed citation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Citation {
    pub id: String,
    /// The form to look for in text.
    pub printed: String,
}

/// Reporter ID and printed name.
const REPORTERS: &[(&str, &str)] = &[
    ("us", "U.S."),
    ("sct", "S. Ct."),
    ("led2d", "L. Ed. 2d"),
    ("f", "F."),
    ("f2d", "F.2d"),
    ("f3d", "F.3d"),
    ("f4th", "F.4th"),
    ("fsupp", "F. Supp."),
    ("fsupp2d", "F. Supp. 2d"),
    ("fsupp3d", "F. Supp. 3d"),
];

struct Patterns {
    usc: Regex,
    cfr: Regex,
    fr: Regex,
    pl: Regex,
    case: Regex,
}

#[expect(
    clippy::unwrap_used,
    reason = "fixed patterns, compiled by every test run"
)]
fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| Patterns {
        usc: Regex::new(
            r"(?i)\b(\d{1,2})\s+U\.?\s?S\.?\s?C\.?(?:\s?A\.?)?\s*(?:§+|sections?|sec\.?)?\s*(\d+[0-9a-z]*(?:-\d+[a-z]?)?)",
        )
        .unwrap(),
        cfr: Regex::new(
            r"(?i)\b(\d{1,2})\s+C\.?\s?F\.?\s?R\.?\s*(?:§+|parts?|sections?|sec\.?)?\s*(\d+(?:\.\d+[0-9a-z-]*)?)",
        )
        .unwrap(),
        fr: Regex::new(r"(?i)\b(\d{1,3})\s+(?:Fed\.?\s?Reg\.?|FR)\s+(\d[\d,]*)").unwrap(),
        pl: Regex::new(r"(?i)\bPub(?:lic|\.)?\s*L(?:aw|\.)?\s*(?:No\.?\s*)?(\d{1,3})[-–](\d+)").unwrap(),
        case: Regex::new(
            r"\b(\d{1,4})\s+(U\.\s?S\.|S\.\s?Ct\.|L\.\s?Ed\.\s?2d|F\.\s?Supp\.\s?[23]d|F\.\s?Supp\.|F\.\s?[23]d|F\.\s?4th|F\.)\s+(\d{1,5})\b",
        )
        .unwrap(),
    })
}

fn usc(title: &str, section: &str) -> Citation {
    let section = section.to_lowercase();
    Citation {
        id: format!("us:usc:{title}:{section}"),
        printed: format!("{title} U.S.C. § {section}"),
    }
}

fn cfr(title: &str, part: &str) -> Citation {
    let part = part.trim_end_matches('.').to_lowercase();
    Citation {
        id: format!("us:cfr:{title}:{part}"),
        printed: format!("{title} CFR {part}"),
    }
}

fn reporter(printed: &str) -> Option<&'static (&'static str, &'static str)> {
    let squash = |s: &str| s.replace([' ', '.'], "").to_lowercase();
    REPORTERS.iter().find(|(_, p)| squash(p) == squash(printed))
}

/// Every citation in `text`, in order of kind.
#[must_use]
pub fn find_citations(text: &str) -> Vec<Citation> {
    let p = patterns();
    let mut out = Vec::new();
    for c in p.usc.captures_iter(text) {
        out.push(usc(&c[1], &c[2]));
    }
    for c in p.cfr.captures_iter(text) {
        out.push(cfr(&c[1], &c[2]));
    }
    for c in p.fr.captures_iter(text) {
        let page = c[2].replace(',', "");
        out.push(Citation {
            id: format!("us:fr:{}:{page}", &c[1]),
            printed: format!("{} FR {page}", &c[1]),
        });
    }
    for c in p.pl.captures_iter(text) {
        out.push(Citation {
            id: format!("us:pl:{}-{}", &c[1], &c[2]),
            printed: format!("Pub. L. {}-{}", &c[1], &c[2]),
        });
    }
    for c in p.case.captures_iter(text) {
        if let Some((id, name)) = reporter(&c[2]) {
            out.push(Citation {
                id: format!("us:{id}:{}:{}", &c[1], &c[3]),
                printed: format!("{} {name} {}", &c[1], &c[3]),
            });
        }
    }
    out
}

impl Citation {
    /// Parse one `cites` value: a citation ID or a printed citation.
    ///
    /// # Errors
    /// Not a citation.
    pub fn parse(raw: &str) -> FcResult<Self> {
        let raw = raw.trim();
        let bad = || {
            FcError::bad_request(format!(
                "cites: '{}' is not a citation: pass a printed citation such as 42 U.S.C. § 1983 \
                 or 5 U.S. 137, or a citation id such as us:usc:42:1983",
                crate::rank::prefix(raw, 80)
            ))
        };
        if let Some(rest) = raw.strip_prefix("us:") {
            let parts: Vec<&str> = rest.split(':').collect();
            let plain = |s: &str| {
                !s.is_empty()
                    && s.len() <= 20
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            };
            if !parts.iter().all(|p| plain(p)) {
                return Err(bad());
            }
            return match parts.as_slice() {
                ["usc", t, s] => Ok(usc(t, s)),
                ["cfr", t, s] => Ok(cfr(t, s)),
                ["fr", v, n] => Ok(Self {
                    id: raw.into(),
                    printed: format!("{v} FR {n}"),
                }),
                ["pl", n] => Ok(Self {
                    id: raw.into(),
                    printed: format!("Pub. L. {n}"),
                }),
                [r, v, n] => REPORTERS
                    .iter()
                    .find(|(id, _)| id == r)
                    .map(|(_, name)| Self {
                        id: raw.into(),
                        printed: format!("{v} {name} {n}"),
                    })
                    .ok_or_else(bad),
                _ => Err(bad()),
            };
        }
        find_citations(raw).into_iter().next().ok_or_else(bad)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_forms_and_ids_agree() {
        for (raw, id) in [
            ("42 U.S.C. § 1983", "us:usc:42:1983"),
            ("42 USC 1983", "us:usc:42:1983"),
            ("42 U. S. C. §§ 300gg-91", "us:usc:42:300gg-91"),
            ("5 U.S. 137", "us:us:5:137"),
            ("21 CFR Part 101", "us:cfr:21:101"),
            ("21 C.F.R. § 101.9", "us:cfr:21:101.9"),
            ("90 Fed. Reg. 12,345", "us:fr:90:12345"),
            ("Pub. L. 117-2", "us:pl:117-2"),
            ("123 F.3d 456", "us:f3d:123:456"),
            ("12 F. Supp. 2d 34", "us:fsupp2d:12:34"),
            ("us:usc:42:1983", "us:usc:42:1983"),
            ("us:us:5:137", "us:us:5:137"),
        ] {
            let c = Citation::parse(raw).unwrap();
            assert_eq!(c.id, id, "{raw}");
            assert_eq!(
                Citation::parse(&c.printed).unwrap().id,
                id,
                "{raw} round trip"
            );
        }
        for bad in [
            "",
            "hello",
            "us:",
            "us:nope:1:2",
            "us:usc:42",
            "us:usc:4\"2:1",
        ] {
            assert!(Citation::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_section_is_not_mistaken_for_a_case() {
        let ids: Vec<String> = find_citations("see 42 U.S.C. § 1983 and 410 U.S. 113 (1973)")
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, ["us:usc:42:1983", "us:us:410:113"]);
    }

    proptest::proptest! {
        #[test]
        fn parsing_never_panics(s in ".{0,80}") {
            let _ = Citation::parse(&s);
            let _ = find_citations(&s);
        }
    }
}
