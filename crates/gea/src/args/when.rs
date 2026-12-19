//! Points in time on the command line: deadlines and the bounds of a time window.
//!
//! The two read a bare date differently, on purpose. A [`Deadline`] is stored on the server and
//! shown to everybody, so a bare date is midnight UTC, which is what Gitea's own date picker
//! sends. A [`TimeBound`] narrows what *you* are shown, so a bare date is your own local midnight:
//! somebody in UTC+13 asking for "since 2026-09-01" means their first of September.

use std::str::FromStr;

use gitea_core::types::Timestamp;
use jiff::tz::TimeZone;

use super::Refusal;
use super::duration;

/// A point in time as written: an RFC 3339 instant, or a bare `YYYY-MM-DD` date, which each type
/// here reads as its own midnight.
enum Written {
    Instant(jiff::Timestamp),
    Date(jiff::civil::Date),
}

impl Written {
    /// `None` for text shaped like neither, which the caller may read otherwise (a duration).
    ///
    /// Only a bare `YYYY-MM-DD` is a date: a `civil::Date` also reads a whole date and time,
    /// dropping the time. A time of day with no offset (`2026-12-31T13:45:00`) is refused
    /// rather than read in some zone: it could mean any of a day's worth of instants, and the
    /// fix is one character.
    fn read(text: &str) -> Result<Option<Self>, Refusal> {
        if let Ok(ts) = text.parse::<jiff::Timestamp>() {
            return Ok(Some(Self::Instant(ts)));
        }
        if is_bare_date(text) {
            return text
                .parse::<jiff::civil::Date>()
                .map(|d| Some(Self::Date(d)))
                .map_err(|e| Refusal::new(format!("{text:?} is not a date: {e}")));
        }
        let has_time = text.contains(['T', 't', ' ']);
        if has_time && text.parse::<jiff::civil::DateTime>().is_ok() {
            return Err(Refusal::new(format!(
                "{text:?} has a time of day but no UTC offset, so it could be any of a day's \
                 worth of instants; add Z for UTC (e.g. 2026-12-31T13:45:00Z) or an offset \
                 (e.g. 2026-12-31T13:45:00+02:00), or write the bare date"
            )));
        }
        Ok(None)
    }
}

/// `YYYY-MM-DD` and nothing else: four digits, a dash, two, a dash, two.
fn is_bare_date(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
}

/// A deadline: a full RFC 3339 timestamp, or a bare `YYYY-MM-DD` meaning midnight UTC.
///
/// A bare date is not valid RFC 3339, so without this the server answers `parsing time
/// "2026-12-31" as "2006-01-02T15:04:05Z07:00": cannot parse`, which tells a user nothing about
/// what to write instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline(pub Timestamp);

impl FromStr for Deadline {
    type Err = Refusal;

    fn from_str(text: &str) -> Result<Self, Refusal> {
        let trimmed = text.trim();
        match Written::read(trimmed)? {
            Some(Written::Instant(ts)) => return Ok(Self(Timestamp::from_jiff(ts))),
            Some(Written::Date(date)) => {
                let zoned = date.to_zoned(TimeZone::UTC).map_err(|e| {
                    Refusal::new(format!("{trimmed:?} is not a date gea can use: {e}"))
                })?;
                return Ok(Self(Timestamp::from_jiff(zoned.timestamp())));
            }
            None => {}
        }
        Err(Refusal::new(format!(
            "{trimmed:?} is not a date; write it as YYYY-MM-DD (e.g. 2026-12-31) or as a full RFC \
             3339 timestamp"
        )))
    }
}

/// One end of a time window: an RFC 3339 instant, a bare date meaning local midnight, or a
/// duration meaning that long ago (`7d`, `12h`).
///
/// The relative form is there because the question a window answers is almost always "since
/// when", and computing last Monday's date by hand to paste into a flag is exactly the friction a
/// porcelain command exists to remove. It uses [`duration`]'s grammar, so `1w` works and a bare
/// `7` is refused for the same reason `times add 90` is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeBound(pub Timestamp);

impl TimeBound {
    /// Parse `input` as seen at `now` from the time zone `tz`.
    pub fn parse_at(input: &str, now: jiff::Timestamp, tz: &TimeZone) -> Result<Self, Refusal> {
        let text = input.trim();
        match Written::read(text)? {
            Some(Written::Instant(t)) => return Ok(Self(Timestamp::from_jiff(t))),
            Some(Written::Date(date)) => {
                let zoned = date
                    .to_zoned(tz.clone())
                    .map_err(|e| Refusal::new(format!("{text:?} is not a usable date: {e}")))?;
                return Ok(Self(Timestamp::from_jiff(zoned.timestamp())));
            }
            None => {}
        }
        if let Ok(seconds) = duration::parse_seconds(text) {
            // Checked: `now - 999999999w` is before the earliest instant there is, and plain
            // subtraction panics there rather than refusing the value.
            let ago = now.checked_sub(jiff::SignedDuration::from_secs(seconds)).map_err(|_| {
                Refusal::new(format!(
                    "{input:?} is further back than a point in time can be; write a date \
                     (2026-09-01) instead"
                ))
            })?;
            return Ok(Self(Timestamp::from_jiff(ago)));
        }
        Err(Refusal::new(format!(
            "{input:?} is not a point in time; write a date (2026-09-01), an RFC 3339 instant \
             (2026-09-01T09:00:00Z), or a duration meaning \"ago\" (7d, 12h)"
        )))
    }
}

impl FromStr for TimeBound {
    type Err = Refusal;

    /// Parse against the system's time zone and the current time.
    fn from_str(input: &str) -> Result<Self, Refusal> {
        Self::parse_at(input, jiff::Timestamp::now(), &TimeZone::system())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_deadline_is_midnight_utc() {
        // Bug this prevents: passing `2026-12-31` straight to the API, which answers with a Go
        // time-parsing error naming a layout string no user has ever seen.
        let Deadline(ts) = "2026-12-31".parse().unwrap();
        assert_eq!(ts.as_jiff().to_string(), "2026-12-31T00:00:00Z");
        // A full timestamp still works, and keeps its time of day.
        let Deadline(ts) = "2026-12-31T13:45:00Z".parse().unwrap();
        assert_eq!(ts.as_jiff().to_string(), "2026-12-31T13:45:00Z");

        let e = gitea_core::Error::from("next tuesday".parse::<Deadline>().unwrap_err());
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("YYYY-MM-DD"), "{e}");
    }

    fn bound(input: &str) -> Result<String, Refusal> {
        let now: jiff::Timestamp = "2026-09-10T12:00:00Z".parse().expect("an instant");
        let tz = TimeZone::fixed(jiff::tz::offset(13));
        TimeBound::parse_at(input, now, &tz).map(|TimeBound(ts)| ts.as_jiff().to_string())
    }

    #[test]
    fn a_bare_bound_is_local_midnight_and_a_duration_is_that_long_ago() {
        // Midnight in UTC+13 is 11:00 the day before, in UTC.
        assert_eq!(bound("2026-09-01").unwrap(), "2026-08-31T11:00:00Z");
        assert_eq!(bound("2026-09-01T09:00:00Z").unwrap(), "2026-09-01T09:00:00Z");
        assert_eq!(bound("7d").unwrap(), "2026-09-03T12:00:00Z");
        assert_eq!(bound(" 12h ").unwrap(), "2026-09-10T00:00:00Z");
    }

    /// Bug this prevents: a duration reaching back past the earliest instant there is panicking
    /// in the subtraction instead of being refused.
    #[test]
    fn a_duration_too_long_ago_is_refused_not_a_panic() {
        for input in ["999999999w", "9223372036854775807s", &format!("{}w", "9".repeat(400))] {
            let e = gitea_core::Error::from(bound(input).unwrap_err());
            assert_eq!(e.exit_code(), 2, "{input}: {e}");
        }
        // The largest that fits still parses.
        assert!(bound("1000w").is_ok());
    }

    /// Bug this prevents: `2026-12-31T13:45:00`, with no offset, read as the bare date
    /// `2026-12-31` with its time of day silently dropped. A time of day with no offset could
    /// mean any of twenty-odd instants, so it is refused, naming the two ways to say which.
    #[test]
    fn a_time_of_day_without_an_offset_is_refused() {
        for input in ["2026-12-31T13:45:00", "2026-12-31T13:45", "2026-12-31 13:45:00"] {
            let e = gitea_core::Error::from(input.parse::<Deadline>().unwrap_err());
            assert_eq!(e.exit_code(), 2, "{input}: {e}");
            assert!(e.to_string().contains("offset"), "{input}: {e}");
            let e = gitea_core::Error::from(bound(input).unwrap_err());
            assert_eq!(e.exit_code(), 2, "{input}: {e}");
            assert!(e.to_string().contains("offset"), "{input}: {e}");
        }
        // With an offset, the time of day is kept.
        let Deadline(ts) = "2026-12-31T13:45:00+02:00".parse().unwrap();
        assert_eq!(ts.as_jiff().to_string(), "2026-12-31T11:45:00Z");
        assert_eq!(bound("2026-09-01T09:00:00+02:00").unwrap(), "2026-09-01T07:00:00Z");
        // Only a bare YYYY-MM-DD is a date; nothing else shaped like one is.
        for input in ["garbage", "2026-13-01", "2026-02-30", "20261231"] {
            let e = gitea_core::Error::from(input.parse::<Deadline>().unwrap_err());
            assert_eq!(e.exit_code(), 2, "{input}: {e}");
            assert!(bound(input).is_err(), "{input}");
        }
    }

    #[test]
    fn a_bare_number_is_not_a_point_in_time() {
        let e = gitea_core::Error::from(bound("7").unwrap_err());
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("RFC 3339"), "{e}");
    }
}
