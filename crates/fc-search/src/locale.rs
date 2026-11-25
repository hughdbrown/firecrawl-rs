//! ISO country → provider locale.

/// Country, SearXNG language, DuckDuckGo region.
const LOCALES: &[(&str, &str, &str)] = &[
    ("AR", "es-AR", "ar-es"),
    ("AT", "de-AT", "at-de"),
    ("AU", "en-AU", "au-en"),
    ("BE", "nl-BE", "be-nl"),
    ("BG", "bg-BG", "bg-bg"),
    ("BR", "pt-BR", "br-pt"),
    ("CA", "en-CA", "ca-en"),
    ("CH", "de-CH", "ch-de"),
    ("CL", "es-CL", "cl-es"),
    ("CN", "zh-CN", "cn-zh"),
    ("CO", "es-CO", "co-es"),
    ("CZ", "cs-CZ", "cz-cs"),
    ("DE", "de-DE", "de-de"),
    ("DK", "da-DK", "dk-da"),
    ("EE", "et-EE", "ee-et"),
    ("ES", "es-ES", "es-es"),
    ("FI", "fi-FI", "fi-fi"),
    ("FR", "fr-FR", "fr-fr"),
    ("GB", "en-GB", "uk-en"),
    ("GR", "el-GR", "gr-el"),
    ("HK", "zh-HK", "hk-tzh"),
    ("HR", "hr-HR", "hr-hr"),
    ("HU", "hu-HU", "hu-hu"),
    ("ID", "id-ID", "id-id"),
    ("IE", "en-IE", "ie-en"),
    ("IL", "he-IL", "il-he"),
    ("IN", "en-IN", "in-en"),
    ("IT", "it-IT", "it-it"),
    ("JP", "ja-JP", "jp-jp"),
    ("KR", "ko-KR", "kr-kr"),
    ("LT", "lt-LT", "lt-lt"),
    ("LV", "lv-LV", "lv-lv"),
    ("MX", "es-MX", "mx-es"),
    ("MY", "en-MY", "my-en"),
    ("NL", "nl-NL", "nl-nl"),
    ("NO", "nb-NO", "no-no"),
    ("NZ", "en-NZ", "nz-en"),
    ("PE", "es-PE", "pe-es"),
    ("PH", "en-PH", "ph-en"),
    ("PL", "pl-PL", "pl-pl"),
    ("PT", "pt-PT", "pt-pt"),
    ("RO", "ro-RO", "ro-ro"),
    ("RU", "ru-RU", "ru-ru"),
    ("SE", "sv-SE", "se-sv"),
    ("SG", "en-SG", "sg-en"),
    ("SK", "sk-SK", "sk-sk"),
    ("SI", "sl-SI", "sl-sl"),
    ("TH", "th-TH", "th-th"),
    ("TR", "tr-TR", "tr-tr"),
    ("TW", "zh-TW", "tw-tzh"),
    ("UA", "uk-UA", "ua-uk"),
    ("US", "en-US", "us-en"),
    ("VN", "vi-VN", "vn-vi"),
    ("ZA", "en-ZA", "za-en"),
];

fn row(country: &str) -> Option<&'static (&'static str, &'static str, &'static str)> {
    LOCALES.iter().find(|(c, _, _)| *c == country)
}

/// Whether results can be targeted at `country`.
pub(crate) fn known(country: &str) -> bool {
    row(country).is_some()
}

/// The SearXNG `language`, `all` for an unmapped country.
pub(crate) fn searxng(country: &str) -> &'static str {
    row(country).map_or("all", |(_, language, _)| language)
}

/// The DuckDuckGo `kl` region, `wt-wt` (none) for an unmapped country.
pub(crate) fn duckduckgo(country: &str) -> &'static str {
    row(country).map_or("wt-wt", |(_, _, region)| region)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn countries_map_to_provider_locales() {
        assert_eq!((searxng("US"), duckduckgo("US")), ("en-US", "us-en"));
        assert_eq!((searxng("GB"), duckduckgo("GB")), ("en-GB", "uk-en"));
        assert_eq!((searxng("XX"), duckduckgo("XX")), ("all", "wt-wt"));
        assert!(known("DE") && !known("XX"));
    }
}
