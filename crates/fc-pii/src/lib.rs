//! Deterministic PII detection and redaction (`redactPII`).
//!
//! The pinned PII docs define three modes: `accurate` (model only), `aggressive` (model plus
//! heuristics) and `fast` ("skips the model call"). This crate implements the pattern-based path
//! used by `fast` and by the heuristic half of `aggressive`, covering the EMAIL, PHONE, FINANCIAL
//! and SECRET buckets. PERSON and LOCATION need a model (M11).
//!
//! Replacement styles: `tag` → `<EMAIL>`, `mask` → one `*` per character, `remove` → deleted.

use std::sync::OnceLock;

use fc_core::scrape::ReplaceStyle;
use regex::Regex;

/// Entity buckets (pinned `RedactPIIEntity` enum).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Entity {
    Person,
    Email,
    Phone,
    Location,
    Financial,
    Secret,
}

impl Entity {
    /// Every bucket, in wire order.
    pub const ALL: [Entity; 6] = [
        Entity::Person,
        Entity::Email,
        Entity::Phone,
        Entity::Location,
        Entity::Financial,
        Entity::Secret,
    ];

    /// Parse a wire name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "PERSON" => Self::Person,
            "EMAIL" => Self::Email,
            "PHONE" => Self::Phone,
            "LOCATION" => Self::Location,
            "FINANCIAL" => Self::Financial,
            "SECRET" => Self::Secret,
            _ => return None,
        })
    }

    /// The wire name, also used as the replacement tag.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Person => "PERSON",
            Self::Email => "EMAIL",
            Self::Phone => "PHONE",
            Self::Location => "LOCATION",
            Self::Financial => "FINANCIAL",
            Self::Secret => "SECRET",
        }
    }

    /// Whether the deterministic detectors cover this bucket.
    #[must_use]
    pub fn pattern_detectable(self) -> bool {
        !matches!(self, Self::Person | Self::Location)
    }
}

/// A detected span (byte offsets into the input).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub entity: Entity,
}

struct Detectors {
    secret: Vec<Regex>,
    email: Regex,
    card: Regex,
    iban: Regex,
    ssn: Regex,
    phone: Regex,
}

#[expect(
    clippy::expect_used,
    reason = "patterns are compile-time constants covered by tests"
)]
fn detectors() -> &'static Detectors {
    static D: OnceLock<Detectors> = OnceLock::new();
    D.get_or_init(|| {
        let re = |p: &str| Regex::new(p).expect("valid built-in PII pattern");
        Detectors {
            secret: [
                r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----",
                r"\bAKIA[0-9A-Z]{16}\b",
                r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{36}\b",
                r"\bgithub_pat_[A-Za-z0-9_]{60,}\b",
                r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_\-]{20,}\b",
                r"\b(?:sk|rk|pk)_(?:live|test)_[A-Za-z0-9]{16,}\b",
                r"\bxox[abposr]-[A-Za-z0-9\-]{10,}\b",
                r"\bAIza[0-9A-Za-z_\-]{35}\b",
                r"\beyJ[A-Za-z0-9_\-]{8,}\.eyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}\b",
                r"\bfc-[A-Za-z0-9]{24,}\b",
                r#"(?i)\b(?:api[_-]?key|secret|token|password|passwd)\b["']?\s*[:=]\s*["']?[A-Za-z0-9_\-\.\/+]{8,}"#,
            ]
            .iter()
            .map(|p| re(p))
            .collect(),
            email: re(r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,24}\b"),
            card: re(r"\b(?:\d[ \-]?){12,18}\d\b"),
            iban: re(r"\b[A-Z]{2}[0-9]{2}(?:[ ]?[A-Z0-9]{4}){2,7}(?:[ ]?[A-Z0-9]{1,4})?\b"),
            ssn: re(r"\b(?:00[1-9]|0[1-9]\d|[1-578]\d{2}|6[0-57-9]\d|66[0-57-9])-(?:0[1-9]|[1-9]\d)-(?:000[1-9]|00[1-9]\d|0[1-9]\d{2}|[1-9]\d{3})\b"),
            phone: re(r"(?:\+\d{1,3}[ .\-]?)?(?:\(\d{2,4}\)[ .\-]?|\b\d{2,4}[ .\-])\d{3,4}[ .\-]\d{3,4}\b"),
        }
    })
}

fn digits(s: &str) -> Vec<u32> {
    s.chars().filter_map(|c| c.to_digit(10)).collect()
}

/// Luhn checksum.
#[must_use]
pub fn luhn_valid(number: &str) -> bool {
    let d = digits(number);
    if !(13..=19).contains(&d.len()) {
        return false;
    }
    let sum: u32 = d
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &x)| {
            if i % 2 == 1 {
                if x * 2 > 9 { x * 2 - 9 } else { x * 2 }
            } else {
                x
            }
        })
        .sum();
    sum.is_multiple_of(10)
}

/// IBAN mod-97 checksum.
#[must_use]
pub fn iban_valid(iban: &str) -> bool {
    let compact: String = iban.chars().filter(|c| !c.is_whitespace()).collect();
    // Valid IBANs are uppercase letters and digits only. Reject anything else before the
    // slicing below: the IBAN regex's `\d` is Unicode-aware, so candidates can contain
    // non-ASCII digit lookalikes (e.g. Devanagari digits) whose multi-byte characters make
    // byte offset 4 an invalid slice boundary.
    if !compact
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return false;
    }
    if !(15..=34).contains(&compact.len()) {
        return false;
    }
    let rearranged = format!("{}{}", &compact[4..], &compact[..4]);
    let mut remainder: u64 = 0;
    for c in rearranged.chars() {
        let value = match c {
            '0'..='9' => u64::from(c as u8 - b'0'),
            'A'..='Z' => u64::from(c as u8 - b'A') + 10,
            _ => return false,
        };
        remainder = if value >= 10 {
            (remainder * 100 + value) % 97
        } else {
            (remainder * 10 + value) % 97
        };
    }
    remainder == 1
}

/// Detect spans of the requested pattern-detectable buckets. Spans never overlap; earlier,
/// more specific detectors (secrets, then email, then financial) win. Checksum-validated
/// financial regions (card, IBAN, SSN) claim their text even when FINANCIAL was not
/// requested, so a filtered request never reports a fragment of a more specific match
/// (e.g. a card number) as a less specific entity (e.g. PHONE). Secret and email matches
/// claim their regions only when their bucket was requested: an unrequested higher-priority
/// match must not suppress a requested entity's own full match (e.g. a card number after
/// "password:" stays FINANCIAL under a FINANCIAL-only request, while Entity::ALL lets the
/// secret win the region). Spans outside the request are dropped last.
#[must_use]
pub fn detect(text: &str, entities: &[Entity]) -> Vec<Span> {
    let d = detectors();
    let mut spans: Vec<Span> = Vec::new();
    let push = |start: usize, end: usize, entity: Entity, spans: &mut Vec<Span>| {
        if !spans.iter().any(|s| start < s.end && s.start < end) {
            spans.push(Span { start, end, entity });
        }
    };
    if entities.contains(&Entity::Secret) {
        for re in &d.secret {
            for m in re.find_iter(text) {
                push(m.start(), m.end(), Entity::Secret, &mut spans);
            }
        }
    }
    if entities.contains(&Entity::Email) {
        for m in d.email.find_iter(text) {
            push(m.start(), m.end(), Entity::Email, &mut spans);
        }
    }
    // Card, IBAN and SSN regions always claim their text, even under a request that
    // omits FINANCIAL: the spans below are what keep a filtered request (e.g. PHONE
    // only) from reporting a card-number fragment as a less specific entity. Unwanted
    // financial spans are dropped by the retain below.
    for m in d.card.find_iter(text) {
        if luhn_valid(m.as_str()) {
            push(m.start(), m.end(), Entity::Financial, &mut spans);
        }
    }
    for m in d.iban.find_iter(text) {
        if iban_valid(m.as_str()) {
            push(m.start(), m.end(), Entity::Financial, &mut spans);
        }
    }
    for m in d.ssn.find_iter(text) {
        push(m.start(), m.end(), Entity::Financial, &mut spans);
    }
    for m in d.phone.find_iter(text) {
        let n = digits(m.as_str()).len();
        if (9..=15).contains(&n) {
            push(m.start(), m.end(), Entity::Phone, &mut spans);
        }
    }
    spans.retain(|s| entities.contains(&s.entity));
    spans.sort_by_key(|s| s.start);
    spans
}

/// Redact the pattern-detectable buckets in `entities` (empty = all) using `style`.
#[must_use]
pub fn redact(text: &str, entities: &[Entity], style: ReplaceStyle) -> String {
    let entities: Vec<Entity> = if entities.is_empty() {
        Entity::ALL.to_vec()
    } else {
        entities.to_vec()
    };
    let spans = detect(text, &entities);
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for span in spans {
        out.push_str(&text[last..span.start]);
        match style {
            ReplaceStyle::Tag => {
                out.push('<');
                out.push_str(span.entity.name());
                out.push('>');
            }
            ReplaceStyle::Mask => out.extend(text[span.start..span.end].chars().map(|_| '*')),
            ReplaceStyle::Remove => {}
        }
        last = span.end;
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_documented_example() {
        let out = redact(
            "Contact us at help@example.com or +1 415-555-0132.",
            &[],
            ReplaceStyle::Tag,
        );
        assert_eq!(out, "Contact us at <EMAIL> or <PHONE>.");
    }

    #[test]
    fn financial_requires_valid_checksums() {
        let text = "Card 4111 1111 1111 1111, fake 4111 1111 1111 1112, IBAN GB82 WEST 1234 5698 7654 32, SSN 123-45-6789.";
        let out = redact(text, &[Entity::Financial], ReplaceStyle::Tag);
        assert_eq!(
            out,
            "Card <FINANCIAL>, fake 4111 1111 1111 1112, IBAN <FINANCIAL>, SSN <FINANCIAL>."
        );
        assert!(luhn_valid("4111111111111111") && !luhn_valid("4111111111111112"));
        assert!(
            iban_valid("DE89 3704 0044 0532 0130 00") && !iban_valid("DE89 3704 0044 0532 0130 01")
        );
    }

    #[test]
    fn iban_validator_rejects_non_ascii_candidates_without_panicking() {
        // The IBAN regex's `\d` is Unicode-aware, so non-ASCII digit lookalikes can reach
        // `iban_valid` (and its slicing) through `detect`; multi-byte characters used to
        // panic at the non-char boundary at byte 4.
        assert!(!iban_valid("GB०१ABCD1234"));
        assert!(!iban_valid("日本語日本語日本"));
        assert!(!iban_valid("gb82 west 1234 5698 7654 32"));
        assert!(!iban_valid("GB82-1234-5698-7654-32!"));
        // Valid IBANs are uppercase letters and digits only, so they still pass.
        assert!(iban_valid("GB82 WEST 1234 5698 7654 32"));
        // Detection and redaction stay panic-free and leave the lookalike text untouched.
        let text = "Pay GB०१ABCD1234 or 日本語日本語日本 now";
        assert!(detect(text, &Entity::ALL).is_empty());
        assert_eq!(redact(text, &[Entity::Financial], ReplaceStyle::Tag), text);
        assert_eq!(redact(text, &[], ReplaceStyle::Mask), text);
    }

    #[test]
    fn secrets_are_detected_first() {
        let text = "key AKIAIOSFODNN7EXAMPLE and token ghp_abcdefghijklmnopqrstuvwxyz0123456789 and api_key=abcd1234efgh";
        let out = redact(text, &[Entity::Secret], ReplaceStyle::Tag);
        assert_eq!(out, "key <SECRET> and token <SECRET> and <SECRET>");
    }

    #[test]
    fn mask_and_remove_styles_preserve_or_delete_text() {
        assert_eq!(
            redact("mail a@b.io now", &[Entity::Email], ReplaceStyle::Mask),
            "mail ****** now"
        );
        assert_eq!(
            redact("mail a@b.io now", &[Entity::Email], ReplaceStyle::Remove),
            "mail  now"
        );
    }

    #[test]
    fn entity_filter_limits_buckets_and_ignores_years_and_versions() {
        let text = "Email x@y.com, call 020 7946 0958, in 2024 version 1.2.3.";
        assert_eq!(
            redact(text, &[Entity::Phone], ReplaceStyle::Tag),
            "Email x@y.com, call <PHONE>, in 2024 version 1.2.3."
        );
        assert!(detect("Released 2024-05-01, build 20240501.", &Entity::ALL).is_empty());
    }

    #[test]
    fn entity_filters_do_not_fragment_more_specific_matches() {
        // The first 12 digits of this card number pass the PHONE detector's 9..=15 digit
        // filter. Requesting only PHONE must not tag that fragment (with trailing digits
        // left behind) as a PHONE: overlap resolution runs over every bucket first, then
        // the request filter is applied.
        let text = "Card 4111 1111 1111 1111";
        assert_eq!(
            redact(text, &[Entity::Phone], ReplaceStyle::Tag),
            "Card 4111 1111 1111 1111"
        );
        assert_eq!(detect(text, &[Entity::Phone]), []);
        assert_eq!(
            redact(text, &[Entity::Financial], ReplaceStyle::Tag),
            "Card <FINANCIAL>"
        );
        assert_eq!(
            detect(text, &Entity::ALL),
            vec![Span {
                start: 5,
                end: 24,
                entity: Entity::Financial
            }]
        );
    }

    #[test]
    fn unrequested_higher_priority_matches_do_not_suppress_requested_entities() {
        // The secret-keyword pattern claims "password: <digits>" whenever SECRET is in
        // scope, but a FINANCIAL-only request must still redact the card number itself:
        // a match from an unrequested bucket never suppresses a requested entity's own
        // full match (restores the pre-fragment-fix behavior).
        let text = "password: 4111111111111111";
        assert_eq!(
            redact(text, &[Entity::Financial], ReplaceStyle::Tag),
            "password: <FINANCIAL>"
        );
        assert_eq!(
            detect(text, &[Entity::Financial]),
            vec![Span {
                start: 10,
                end: 26,
                entity: Entity::Financial
            }]
        );
        // Same for a card number inside a PEM private-key block.
        let pem =
            "-----BEGIN RSA PRIVATE KEY-----\n4111 1111 1111 1111\n-----END RSA PRIVATE KEY-----";
        assert_eq!(
            redact(pem, &[Entity::Financial], ReplaceStyle::Tag),
            "-----BEGIN RSA PRIVATE KEY-----\n<FINANCIAL>\n-----END RSA PRIVATE KEY-----"
        );
        // Under all entities the secret still wins the region.
        assert_eq!(redact(text, &[], ReplaceStyle::Tag), "<SECRET>");
        assert_eq!(redact(pem, &[], ReplaceStyle::Tag), "<SECRET>");
    }

    #[test]
    fn entity_names_round_trip() {
        for e in Entity::ALL {
            assert_eq!(Entity::parse(e.name()), Some(e));
        }
        assert!(!Entity::Person.pattern_detectable() && Entity::Secret.pattern_detectable());
    }

    proptest::proptest! {
        #[test]
        fn redaction_never_panics_and_is_idempotent_for_tags(s in "\\PC{0,400}") {
            let once = redact(&s, &[], ReplaceStyle::Tag);
            let twice = redact(&once, &[], ReplaceStyle::Tag);
            proptest::prop_assert_eq!(once, twice);
        }
    }
}
