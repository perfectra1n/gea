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

/// An issue's or pull request's due date: a calendar day, written as `YYYY-MM-DD` or as an RFC
/// 3339 timestamp whose date, as written, is the day (`2026-12-31T22:00:00-05:00` is the 31st,
/// though it is the 1st in UTC). Its time of day is not kept: Gitea shows a due date as a day.
///
/// Sent as 23:59:59 UTC on that day ([`DueDay::end_utc`]). Gitea moves an edited due date to the
/// end of its day but stores a created one as sent, so sending the end of the day from both makes
/// `create --deadline D` and `edit --deadline D` read back the same. Milestones keep the instant
/// itself ([`Deadline`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DueDay {
    day: jiff::civil::Date,
    /// The instant as given, sent should the end of `day` be past what a timestamp holds.
    at: Timestamp,
}

impl FromStr for DueDay {
    type Err = Refusal;

    fn from_str(text: &str) -> Result<Self, Refusal> {
        // The same forms, and the same refusal, as a deadline.
        let Deadline(at) = text.parse()?;
        let trimmed = text.trim();
        // A timestamp's date as written, in its own offset; a bare date is itself.
        let written = trimmed
            .parse::<jiff::civil::DateTime>()
            .map(|dt| dt.date())
            .or_else(|_| trimmed.parse::<jiff::civil::Date>());
        let day = written.unwrap_or_else(|_| at.as_jiff().to_zoned(TimeZone::UTC).date());
        Ok(Self { day, at })
    }
}

impl DueDay {
    /// 23:59:59 UTC on this day.
    pub fn end_utc(self) -> Timestamp {
        // Fails only on the last day a timestamp holds; the instant given is the fallback.
        self.day
            .at(23, 59, 59, 0)
            .to_zoned(TimeZone::UTC)
            .map_or(self.at, |end| Timestamp::from_jiff(end.timestamp()))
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

    /// Bug this prevents: `--deadline 2026-12-31T22:00:00-05:00` due on January 1, because the
    /// instant's UTC date was taken. The day is the one written; the time of day is dropped.
    #[test]
    fn a_due_day_is_the_date_as_written() {
        let end = |s: &str| s.parse::<DueDay>().unwrap().end_utc().as_jiff().to_string();
        assert_eq!(end("2026-12-31"), "2026-12-31T23:59:59Z");
        assert_eq!(end(" 2026-12-31 "), "2026-12-31T23:59:59Z");
        assert_eq!(end("2026-12-31T08:00:00Z"), "2026-12-31T23:59:59Z");
        assert_eq!(end("2026-12-31T22:00:00-05:00"), "2026-12-31T23:59:59Z");
        assert_eq!(end("2027-01-01T01:00:00+13:00"), "2027-01-01T23:59:59Z");
        let e = "31/12/2026".parse::<DueDay>().unwrap_err();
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

    #[test]
    fn a_bare_number_is_not_a_point_in_time() {
        let e = gitea_core::Error::from(bound("7").unwrap_err());
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("RFC 3339"), "{e}");
    }
}
