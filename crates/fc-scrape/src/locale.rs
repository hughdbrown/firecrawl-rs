//! `location` → `Accept-Language`.

use fc_core::scrape::Location;

/// Primary language for common ISO 3166-1 alpha-2 countries.
fn country_language(country: &str) -> &'static str {
    match country {
        "DE" | "AT" | "CH" => "de",
        "FR" | "BE" | "LU" => "fr",
        "ES" | "MX" | "AR" | "CO" | "CL" | "PE" => "es",
        "IT" => "it",
        "PT" | "BR" => "pt",
        "NL" => "nl",
        "SE" => "sv",
        "NO" => "nb",
        "DK" => "da",
        "FI" => "fi",
        "PL" => "pl",
        "CZ" => "cs",
        "RU" | "BY" => "ru",
        "UA" => "uk",
        "TR" => "tr",
        "GR" => "el",
        "IL" => "he",
        "SA" | "AE" | "EG" => "ar",
        "IN" => "hi",
        "JP" => "ja",
        "KR" => "ko",
        "CN" | "TW" | "HK" => "zh",
        "TH" => "th",
        "VN" => "vi",
        "ID" => "id",
        _ => "en",
    }
}

/// The `Accept-Language` value for a `location`: explicit languages win, in order, with
/// decreasing quality; otherwise the country's primary language.
#[must_use]
pub fn accept_language(location: &Location) -> String {
    if !location.languages.is_empty() {
        return location
            .languages
            .iter()
            .enumerate()
            .map(|(i, lang)| {
                if i == 0 {
                    lang.clone()
                } else {
                    let q = (10u32.saturating_sub(u32::try_from(i).unwrap_or(9))).max(1);
                    format!("{lang};q=0.{q}")
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
    }
    let lang = country_language(&location.country);
    format!("{lang}-{},{lang};q=0.9", location.country)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_and_country_fallback() {
        let loc = Location {
            country: "DE".into(),
            languages: vec![],
        };
        assert_eq!(accept_language(&loc), "de-DE,de;q=0.9");
        let loc = Location {
            country: "US".into(),
            languages: vec!["fr-CA".into(), "en".into()],
        };
        assert_eq!(accept_language(&loc), "fr-CA, en;q=0.9");
    }
}
