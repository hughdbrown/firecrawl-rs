//! The `tbs` grammar: comma-separated `qdr:{h|d|w|m|y}`, `cdr:1` with `cd_min:M/D/YYYY` and/or
//! `cd_max:M/D/YYYY`, and `sbd:1` (newest first).

use fc_core::search::{Past, TimeRange};
use fc_core::{FcError, FcResult};
use time::{Date, Duration, Month, OffsetDateTime};

/// A parsed `tbs` value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tbs {
    pub range: TimeRange,
    /// Sort by date, newest first.
    pub by_date: bool,
}

fn bad(part: &str, why: &str) -> FcError {
    FcError::bad_request(format!("tbs: `{part}` {why}"))
}

fn date(part: &str, value: &str) -> FcResult<Date> {
    let invalid = || bad(part, "is not a MM/DD/YYYY date");
    let fields: Vec<&str> = value.split('/').collect();
    let [month, day, year] = fields.as_slice() else {
        return Err(invalid());
    };
    if year.len() != 4 {
        return Err(invalid());
    }
    let number = |s: &str| s.parse::<u16>().map_err(|_| invalid());
    let month = u8::try_from(number(month)?).map_err(|_| invalid())?;
    let day = u8::try_from(number(day)?).map_err(|_| invalid())?;
    let month = Month::try_from(month).map_err(|_| invalid())?;
    Date::from_calendar_date(i32::from(number(year)?), month, day).map_err(|_| invalid())
}

impl Tbs {
    /// Parse a `tbs` value.
    ///
    /// # Errors
    /// `BAD_REQUEST` naming the component that is unknown, malformed, repeated or contradictory.
    pub fn parse(text: &str) -> FcResult<Self> {
        let (mut past, mut custom, mut from, mut to, mut by_date) = (None, None, None, None, None);
        for part in text.split(',').map(str::trim) {
            let Some((key, value)) = part.split_once(':') else {
                return Err(bad(part, "is not a `key:value` pair"));
            };
            let repeated = || bad(part, "repeats an earlier component");
            let flag = || match value {
                "1" => Ok(true),
                "0" => Ok(false),
                _ => Err(bad(part, "must be 0 or 1")),
            };
            match key {
                "qdr" => {
                    let range = match value {
                        "h" => Past::Hour,
                        "d" => Past::Day,
                        "w" => Past::Week,
                        "m" => Past::Month,
                        "y" => Past::Year,
                        _ => return Err(bad(part, "must be one of qdr:h, d, w, m, y")),
                    };
                    if past.replace(range).is_some() {
                        return Err(repeated());
                    }
                }
                "cdr" => {
                    if custom.replace(flag()?).is_some() {
                        return Err(repeated());
                    }
                }
                "cd_min" => {
                    if from.replace(date(part, value)?).is_some() {
                        return Err(repeated());
                    }
                }
                "cd_max" => {
                    if to.replace(date(part, value)?).is_some() {
                        return Err(repeated());
                    }
                }
                "sbd" => {
                    if by_date.replace(flag()?).is_some() {
                        return Err(repeated());
                    }
                }
                _ => return Err(bad(part, "is not supported")),
            }
        }
        let range = match (past, custom == Some(true), from, to) {
            (Some(_), true, _, _) => return Err(bad(text, "combines qdr with cdr")),
            (_, false, Some(_), _) | (_, false, _, Some(_)) => {
                return Err(bad(text, "sets cd_min/cd_max without cdr:1"));
            }
            (None, true, None, None) => return Err(bad(text, "sets cdr:1 without cd_min/cd_max")),
            (None, true, Some(from), Some(to)) if from > to => {
                return Err(bad(text, "has cd_min after cd_max"));
            }
            (None, true, from, to) => TimeRange::Between { from, to },
            (Some(past), false, None, None) => TimeRange::Past(past),
            (None, false, None, None) => TimeRange::Any,
        };
        Ok(Self {
            range,
            by_date: by_date == Some(true),
        })
    }
}

/// Whether `published` lies in `range` as seen at `now`.
#[must_use]
pub fn contains(range: TimeRange, published: OffsetDateTime, now: OffsetDateTime) -> bool {
    match range {
        TimeRange::Any => true,
        TimeRange::Past(past) => {
            let span = match past {
                Past::Hour => Duration::HOUR,
                Past::Day => Duration::DAY,
                Past::Week => Duration::WEEK,
                Past::Month => Duration::days(31),
                Past::Year => Duration::days(366),
            };
            published >= now.saturating_sub(span)
        }
        TimeRange::Between { from, to } => {
            let day = published.date();
            from.is_none_or(|f| day >= f) && to.is_none_or(|t| day <= t)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::{date, datetime};

    #[test]
    fn documented_forms_parse() {
        for (text, past) in [
            ("qdr:h", Past::Hour),
            ("qdr:d", Past::Day),
            ("qdr:w", Past::Week),
            ("qdr:m", Past::Month),
            ("qdr:y", Past::Year),
        ] {
            let tbs = Tbs::parse(text).unwrap();
            assert_eq!((tbs.range, tbs.by_date), (TimeRange::Past(past), false));
        }
        assert_eq!(
            Tbs::parse("sbd:1").unwrap(),
            Tbs {
                range: TimeRange::Any,
                by_date: true
            }
        );
        assert_eq!(
            Tbs::parse("sbd:1,qdr:w").unwrap(),
            Tbs {
                range: TimeRange::Past(Past::Week),
                by_date: true
            }
        );
        let december = TimeRange::Between {
            from: Some(date!(2024 - 12 - 01)),
            to: Some(date!(2024 - 12 - 31)),
        };
        assert_eq!(
            Tbs::parse("sbd:1,cdr:1,cd_min:12/1/2024,cd_max:12/31/2024").unwrap(),
            Tbs {
                range: december,
                by_date: true
            }
        );
        assert_eq!(
            Tbs::parse("cdr:1, cd_max:12/31/2024").unwrap().range,
            TimeRange::Between {
                from: None,
                to: Some(date!(2024 - 12 - 31))
            }
        );
    }

    #[test]
    fn everything_else_is_rejected_by_name() {
        for text in [
            "",
            "qdr",
            "qdr:x",
            "qdr:h2",
            "qdr:d,qdr:w",
            "sbd:2",
            "li:1",
            "cdr:1",
            "cd_min:1/1/2024",
            "cdr:0,cd_max:1/1/2024",
            "cdr:1,cd_min:13/1/2024",
            "cdr:1,cd_min:2/30/2024",
            "cdr:1,cd_min:2024-01-01",
            "cdr:1,cd_min:1/1/24",
            "cdr:1,cd_min:1/2/2024,cd_max:1/1/2024",
            "qdr:d,cdr:1,cd_min:1/1/2024",
            "qdr:d,",
        ] {
            let err = Tbs::parse(text).unwrap_err();
            assert_eq!(err.code, fc_core::ErrorCode::BadRequest, "{text}");
            assert!(err.message.starts_with("tbs:"), "{text}: {}", err.message);
        }
    }

    #[test]
    fn ranges_are_inclusive_and_bounded() {
        let now = datetime!(2025-03-10 12:00 UTC);
        let hour = TimeRange::Past(Past::Hour);
        assert!(contains(hour, datetime!(2025-03-10 11:00 UTC), now));
        assert!(!contains(hour, datetime!(2025-03-10 10:59 UTC), now));
        let range = TimeRange::Between {
            from: Some(date!(2025 - 03 - 01)),
            to: Some(date!(2025 - 03 - 02)),
        };
        assert!(contains(range, datetime!(2025-03-01 00:00 UTC), now));
        assert!(contains(range, datetime!(2025-03-02 23:59 UTC), now));
        assert!(!contains(range, datetime!(2025-03-03 00:00 UTC), now));
        assert!(!contains(range, datetime!(2025-02-28 23:59 UTC), now));
    }
}
