//! Country → timezone, locale and a representative coordinate, for `location` emulation.

/// Emulation values for one country.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    pub timezone: &'static str,
    pub locale: &'static str,
    pub latitude: f64,
    pub longitude: f64,
}

const PLACES: &[(&str, Place)] = &[
    (
        "US",
        Place {
            timezone: "America/New_York",
            locale: "en-US",
            latitude: 38.9072,
            longitude: -77.0369,
        },
    ),
    (
        "CA",
        Place {
            timezone: "America/Toronto",
            locale: "en-CA",
            latitude: 45.4215,
            longitude: -75.6972,
        },
    ),
    (
        "MX",
        Place {
            timezone: "America/Mexico_City",
            locale: "es-MX",
            latitude: 19.4326,
            longitude: -99.1332,
        },
    ),
    (
        "BR",
        Place {
            timezone: "America/Sao_Paulo",
            locale: "pt-BR",
            latitude: -15.7939,
            longitude: -47.8828,
        },
    ),
    (
        "AR",
        Place {
            timezone: "America/Argentina/Buenos_Aires",
            locale: "es-AR",
            latitude: -34.6037,
            longitude: -58.3816,
        },
    ),
    (
        "CL",
        Place {
            timezone: "America/Santiago",
            locale: "es-CL",
            latitude: -33.4489,
            longitude: -70.6693,
        },
    ),
    (
        "CO",
        Place {
            timezone: "America/Bogota",
            locale: "es-CO",
            latitude: 4.711,
            longitude: -74.0721,
        },
    ),
    (
        "GB",
        Place {
            timezone: "Europe/London",
            locale: "en-GB",
            latitude: 51.5074,
            longitude: -0.1278,
        },
    ),
    (
        "IE",
        Place {
            timezone: "Europe/Dublin",
            locale: "en-IE",
            latitude: 53.3498,
            longitude: -6.2603,
        },
    ),
    (
        "FR",
        Place {
            timezone: "Europe/Paris",
            locale: "fr-FR",
            latitude: 48.8566,
            longitude: 2.3522,
        },
    ),
    (
        "DE",
        Place {
            timezone: "Europe/Berlin",
            locale: "de-DE",
            latitude: 52.52,
            longitude: 13.405,
        },
    ),
    (
        "ES",
        Place {
            timezone: "Europe/Madrid",
            locale: "es-ES",
            latitude: 40.4168,
            longitude: -3.7038,
        },
    ),
    (
        "PT",
        Place {
            timezone: "Europe/Lisbon",
            locale: "pt-PT",
            latitude: 38.7223,
            longitude: -9.1393,
        },
    ),
    (
        "IT",
        Place {
            timezone: "Europe/Rome",
            locale: "it-IT",
            latitude: 41.9028,
            longitude: 12.4964,
        },
    ),
    (
        "NL",
        Place {
            timezone: "Europe/Amsterdam",
            locale: "nl-NL",
            latitude: 52.3676,
            longitude: 4.9041,
        },
    ),
    (
        "BE",
        Place {
            timezone: "Europe/Brussels",
            locale: "nl-BE",
            latitude: 50.8503,
            longitude: 4.3517,
        },
    ),
    (
        "CH",
        Place {
            timezone: "Europe/Zurich",
            locale: "de-CH",
            latitude: 46.948,
            longitude: 7.4474,
        },
    ),
    (
        "AT",
        Place {
            timezone: "Europe/Vienna",
            locale: "de-AT",
            latitude: 48.2082,
            longitude: 16.3738,
        },
    ),
    (
        "SE",
        Place {
            timezone: "Europe/Stockholm",
            locale: "sv-SE",
            latitude: 59.3293,
            longitude: 18.0686,
        },
    ),
    (
        "NO",
        Place {
            timezone: "Europe/Oslo",
            locale: "nb-NO",
            latitude: 59.9139,
            longitude: 10.7522,
        },
    ),
    (
        "DK",
        Place {
            timezone: "Europe/Copenhagen",
            locale: "da-DK",
            latitude: 55.6761,
            longitude: 12.5683,
        },
    ),
    (
        "FI",
        Place {
            timezone: "Europe/Helsinki",
            locale: "fi-FI",
            latitude: 60.1699,
            longitude: 24.9384,
        },
    ),
    (
        "PL",
        Place {
            timezone: "Europe/Warsaw",
            locale: "pl-PL",
            latitude: 52.2297,
            longitude: 21.0122,
        },
    ),
    (
        "CZ",
        Place {
            timezone: "Europe/Prague",
            locale: "cs-CZ",
            latitude: 50.0755,
            longitude: 14.4378,
        },
    ),
    (
        "GR",
        Place {
            timezone: "Europe/Athens",
            locale: "el-GR",
            latitude: 37.9838,
            longitude: 23.7275,
        },
    ),
    (
        "TR",
        Place {
            timezone: "Europe/Istanbul",
            locale: "tr-TR",
            latitude: 39.9334,
            longitude: 32.8597,
        },
    ),
    (
        "UA",
        Place {
            timezone: "Europe/Kyiv",
            locale: "uk-UA",
            latitude: 50.4501,
            longitude: 30.5234,
        },
    ),
    (
        "RO",
        Place {
            timezone: "Europe/Bucharest",
            locale: "ro-RO",
            latitude: 44.4268,
            longitude: 26.1025,
        },
    ),
    (
        "HU",
        Place {
            timezone: "Europe/Budapest",
            locale: "hu-HU",
            latitude: 47.4979,
            longitude: 19.0402,
        },
    ),
    (
        "IL",
        Place {
            timezone: "Asia/Jerusalem",
            locale: "he-IL",
            latitude: 31.7683,
            longitude: 35.2137,
        },
    ),
    (
        "AE",
        Place {
            timezone: "Asia/Dubai",
            locale: "ar-AE",
            latitude: 24.4539,
            longitude: 54.3773,
        },
    ),
    (
        "SA",
        Place {
            timezone: "Asia/Riyadh",
            locale: "ar-SA",
            latitude: 24.7136,
            longitude: 46.6753,
        },
    ),
    (
        "EG",
        Place {
            timezone: "Africa/Cairo",
            locale: "ar-EG",
            latitude: 30.0444,
            longitude: 31.2357,
        },
    ),
    (
        "ZA",
        Place {
            timezone: "Africa/Johannesburg",
            locale: "en-ZA",
            latitude: -25.7479,
            longitude: 28.2293,
        },
    ),
    (
        "NG",
        Place {
            timezone: "Africa/Lagos",
            locale: "en-NG",
            latitude: 9.0765,
            longitude: 7.3986,
        },
    ),
    (
        "KE",
        Place {
            timezone: "Africa/Nairobi",
            locale: "en-KE",
            latitude: -1.2921,
            longitude: 36.8219,
        },
    ),
    (
        "IN",
        Place {
            timezone: "Asia/Kolkata",
            locale: "en-IN",
            latitude: 28.6139,
            longitude: 77.209,
        },
    ),
    (
        "PK",
        Place {
            timezone: "Asia/Karachi",
            locale: "en-PK",
            latitude: 33.6844,
            longitude: 73.0479,
        },
    ),
    (
        "CN",
        Place {
            timezone: "Asia/Shanghai",
            locale: "zh-CN",
            latitude: 39.9042,
            longitude: 116.4074,
        },
    ),
    (
        "HK",
        Place {
            timezone: "Asia/Hong_Kong",
            locale: "zh-HK",
            latitude: 22.3193,
            longitude: 114.1694,
        },
    ),
    (
        "TW",
        Place {
            timezone: "Asia/Taipei",
            locale: "zh-TW",
            latitude: 25.033,
            longitude: 121.5654,
        },
    ),
    (
        "JP",
        Place {
            timezone: "Asia/Tokyo",
            locale: "ja-JP",
            latitude: 35.6762,
            longitude: 139.6503,
        },
    ),
    (
        "KR",
        Place {
            timezone: "Asia/Seoul",
            locale: "ko-KR",
            latitude: 37.5665,
            longitude: 126.978,
        },
    ),
    (
        "SG",
        Place {
            timezone: "Asia/Singapore",
            locale: "en-SG",
            latitude: 1.3521,
            longitude: 103.8198,
        },
    ),
    (
        "MY",
        Place {
            timezone: "Asia/Kuala_Lumpur",
            locale: "ms-MY",
            latitude: 3.139,
            longitude: 101.6869,
        },
    ),
    (
        "TH",
        Place {
            timezone: "Asia/Bangkok",
            locale: "th-TH",
            latitude: 13.7563,
            longitude: 100.5018,
        },
    ),
    (
        "VN",
        Place {
            timezone: "Asia/Ho_Chi_Minh",
            locale: "vi-VN",
            latitude: 21.0278,
            longitude: 105.8342,
        },
    ),
    (
        "ID",
        Place {
            timezone: "Asia/Jakarta",
            locale: "id-ID",
            latitude: -6.2088,
            longitude: 106.8456,
        },
    ),
    (
        "PH",
        Place {
            timezone: "Asia/Manila",
            locale: "en-PH",
            latitude: 14.5995,
            longitude: 120.9842,
        },
    ),
    (
        "AU",
        Place {
            timezone: "Australia/Sydney",
            locale: "en-AU",
            latitude: -35.2809,
            longitude: 149.13,
        },
    ),
    (
        "NZ",
        Place {
            timezone: "Pacific/Auckland",
            locale: "en-NZ",
            latitude: -41.2866,
            longitude: 174.7756,
        },
    ),
    (
        "RU",
        Place {
            timezone: "Europe/Moscow",
            locale: "ru-RU",
            latitude: 55.7558,
            longitude: 37.6173,
        },
    ),
];

/// Emulation values for an ISO 3166-1 alpha-2 country code, if known.
#[must_use]
pub fn lookup(country: &str) -> Option<Place> {
    let code = country.trim().to_ascii_uppercase();
    PLACES.iter().find(|(c, _)| *c == code).map(|(_, p)| *p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_is_case_insensitive_and_unknown_is_none() {
        assert_eq!(lookup("de").map(|p| p.timezone), Some("Europe/Berlin"));
        assert_eq!(lookup("US").map(|p| p.locale), Some("en-US"));
        assert!(lookup("ZZ").is_none());
    }
}
