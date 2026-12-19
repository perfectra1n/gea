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
        if let Ok(ts) = trimmed.parse::<jiff::Timestamp>() {
            return Ok(Self(Timestamp::from_jiff(ts)));
        }
        if let Ok(date) = trimmed.parse::<jiff::civil::Date>() {
            let zoned = date
                .to_zoned(TimeZone::UTC)
                .map_err(|e| Refusal::new(format!("{trimmed:?} is not a date gea can use: {e}")))?;
            return Ok(Self(Timestamp::from_jiff(zoned.timestamp())));
        }
        Err(Refusal::new(format!(
            "{trimmed:?} is not a date; write it as YYYY-MM-DD (e.g. 2026-12-31) or as a full RFC \
             3339 timestamp"
        )))
    }
}

/// A calendar day, as the activity routes take it: `YYYY-MM-DD`, in the server's time zone.
///
/// A day and not an instant: the routes filter by calendar day, so a time of day or a relative
/// form (`7d`) would have to be thrown away, and a flag that silently dropped half of what was
/// typed is worse than one that refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Day(jiff::civil::Date);

impl Day {
    /// The day as the query takes it, `2026-10-11`.
    pub fn as_query(self) -> String {
        self.0.to_string()
    }
}

impl FromStr for Day {
    type Err = Refusal;

    fn from_str(text: &str) -> Result<Self, Refusal> {
        let trimmed = text.trim();
        // jiff also reads `2026-10-11T12:00`, which is an instant, not a day.
        if trimmed.len() == "YYYY-MM-DD".len()
            && let Ok(date) = trimmed.parse::<jiff::civil::Date>()
        {
            return Ok(Self(date));
        }
        Err(Refusal::new(format!("--date wants a day as YYYY-MM-DD, not {trimmed:?}")))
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
        if let Ok(t) = text.parse::<jiff::Timestamp>() {
            return Ok(Self(Timestamp::from_jiff(t)));
        }
        if let Ok(date) = text.parse::<jiff::civil::Date>() {
            let zoned = date
                .to_zoned(tz.clone())
                .map_err(|e| Refusal::new(format!("{text:?} is not a usable date: {e}")))?;
            return Ok(Self(Timestamp::from_jiff(zoned.timestamp())));
        }
        if let Ok(seconds) = duration::parse_seconds(text) {
            return Ok(Self(Timestamp::from_jiff(now - jiff::SignedDuration::from_secs(seconds))));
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
    fn day_refuses_anything_but_a_date() {
        assert_eq!("2026-10-11".parse::<Day>().unwrap().as_query(), "2026-10-11");
        for bad in ["2026-13-01", "2026-10-11T12:00", "7d", "yesterday", "", "2026-1-1"] {
            let refusal = bad.parse::<Day>().expect_err(bad);
            assert!(refusal.to_string().contains("YYYY-MM-DD"), "{bad}: {refusal}");
        }
    }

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

    #[test]
    fn a_bare_number_is_not_a_point_in_time() {
        let e = gitea_core::Error::from(bound("7").unwrap_err());
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("RFC 3339"), "{e}");
    }
}
