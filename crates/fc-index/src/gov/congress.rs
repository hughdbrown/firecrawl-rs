//! Congress.gov: the bills and resolutions a query names (`H.R. 1234`, `S. 5`,
//! `H.J.Res. 7 of the 117th Congress`).
//!
//! Its API has no word search (GovInfo covers bill text); it answers for one bill at a time.

use std::sync::LazyLock;

use fc_core::PrincipalId;
use fc_core::index::{GovQuery, GovResult};
use fc_net::UpstreamError;
use regex::Regex;
use serde_json::Value;

use super::{Batch, Gov, Outcome};
use crate::upstream::text;

/// Bills looked up for one query.
const MAX_BILLS: usize = 3;

/// A bill designation: the API's type code, the site's path name and the number.
type Named = (&'static str, &'static str, String);

/// The bills `query` names, and the Congress it names (`117th Congress`), if any.
fn named(query: &str) -> (Vec<Named>, Option<u32>) {
    static BILL: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(H\.?\s?J\.?\s?Res\.?|S\.?\s?J\.?\s?Res\.?|H\.?\s?Con\.?\s?Res\.?|S\.?\s?Con\.?\s?Res\.?|H\.?\s?Res\.?|S\.?\s?Res\.?|H\.?\s?R\.?|S\.)\s?(\d{1,5})\b",
        )
        .ok()
    });
    static CONGRESS: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)\b(\d{2,3})(?:st|nd|rd|th)\s+Congress\b").ok());
    let mut bills: Vec<Named> = Vec::new();
    for found in BILL.iter().flat_map(|re| re.captures_iter(query)) {
        let kind: String = found[1]
            .chars()
            .filter(char::is_ascii_alphabetic)
            .collect::<String>()
            .to_lowercase();
        let (code, site) = match kind.as_str() {
            "hr" => ("hr", "house-bill"),
            "s" => ("s", "senate-bill"),
            "hjres" => ("hjres", "house-joint-resolution"),
            "sjres" => ("sjres", "senate-joint-resolution"),
            "hconres" => ("hconres", "house-concurrent-resolution"),
            "sconres" => ("sconres", "senate-concurrent-resolution"),
            "hres" => ("hres", "house-resolution"),
            "sres" => ("sres", "senate-resolution"),
            _ => continue,
        };
        let bill = (code, site, found[2].to_string());
        if !bills.contains(&bill) && bills.len() < MAX_BILLS {
            bills.push(bill);
        }
    }
    let congress = CONGRESS
        .iter()
        .find_map(|re| re.captures(query)?[1].parse().ok());
    (bills, congress)
}

fn ordinal(n: u32) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

fn result(congress: u32, (_, site, number): &Named, body: &Value) -> Option<GovResult> {
    let bill = body.get("bill")?;
    let latest = bill.get("latestAction").and_then(|a| text(a, "text"));
    let description = [
        text(bill, "originChamber"),
        text(bill, "introducedDate").map(|d| format!("introduced {d}")),
        latest,
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    Some(GovResult {
        // The API names the page; older records do not.
        url: text(bill, "legislationUrl").unwrap_or_else(|| {
            format!(
                "https://www.congress.gov/bill/{}-congress/{site}/{number}",
                ordinal(congress)
            )
        }),
        title: text(bill, "title")?,
        description,
        jurisdiction: Some("us".into()),
        lang: Some("en".into()),
        ..GovResult::default()
    })
}

impl Gov {
    /// The bills the query names. `None` when it names none or the source is off.
    pub(super) async fn bills(&self, p: &PrincipalId, q: &GovQuery) -> Outcome {
        let client = self.congress.as_ref()?;
        let (bills, congress) = named(&q.query);
        if bills.is_empty() {
            return None;
        }
        // A Congress sits for two years, the first from 1789.
        let year = u32::try_from(self.clock.now_utc().year()).unwrap_or(1789);
        let congress = congress.unwrap_or((year.saturating_sub(1789)) / 2 + 1);
        let run = async {
            let mut results = Vec::new();
            for bill in &bills {
                let mut url =
                    client.url(&["v3", "bill", &congress.to_string(), bill.0, &bill.2])?;
                url.query_pairs_mut()
                    .append_pair("format", "json")
                    .append_pair("api_key", &self.api_data_gov_key);
                match client.get(p, url).await {
                    Ok(body) => results.extend(result(congress, bill, &body.json()?)),
                    // No such bill in that Congress is an answer, not an outage.
                    Err(UpstreamError::NotFound) => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(Batch {
                results,
                exact_cites: false,
            })
        };
        Some(run.await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bills_are_recognised_in_their_usual_spellings() {
        let of = |q: &str| {
            let (bills, congress) = named(q);
            let bills: Vec<String> = bills.iter().map(|b| format!("{}{}", b.0, b.2)).collect();
            (bills.join(","), congress)
        };
        assert_eq!(of("status of H.R. 1234"), ("hr1234".into(), None));
        assert_eq!(of("HR 1 and hr1 and S. 5"), ("hr1,s5".into(), None));
        assert_eq!(
            of("H.J.Res. 7 of the 117th Congress"),
            ("hjres7".into(), Some(117))
        );
        assert_eq!(
            of("S.Con.Res. 3, H. Res. 9, S.Res.2, S.J.Res. 1"),
            ("sconres3,hres9,sres2".into(), None)
        );
        // Words that only look like a designation are not one.
        assert_eq!(
            of("Wendy's 5 rules, chapter 12, others 3"),
            (String::new(), None)
        );
        assert_eq!(
            (
                ordinal(101),
                ordinal(111),
                ordinal(112),
                ordinal(122),
                ordinal(123),
                ordinal(119)
            ),
            (
                "101st".into(),
                "111th".into(),
                "112th".into(),
                "122nd".into(),
                "123rd".into(),
                "119th".into()
            )
        );
    }
}
