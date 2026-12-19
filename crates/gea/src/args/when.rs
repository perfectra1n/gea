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
        parse_bound(input, now, tz, Edge::Start).map(Self)
    }
}

impl FromStr for TimeBound {
    type Err = Refusal;

    /// Parse against the system's time zone and the current time.
    fn from_str(input: &str) -> Result<Self, Refusal> {
        Self::parse_at(input, jiff::Timestamp::now(), &TimeZone::system())
    }
}

/// The closing end of a time window (`--until`): as [`TimeBound`], except that a bare date means
/// the **last second** of that local day, so the day named is inside the window.
///
/// Read as midnight at its start, `--until 2026-01-31` would leave out the 31st, and
/// `--since D --until D` would match only what changed in the first second of `D`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndBound(pub Timestamp);

impl EndBound {
    /// Parse `input` as seen at `now` from the time zone `tz`.
    pub fn parse_at(input: &str, now: jiff::Timestamp, tz: &TimeZone) -> Result<Self, Refusal> {
        parse_bound(input, now, tz, Edge::End).map(Self)
    }
}

impl FromStr for EndBound {
    type Err = Refusal;

    /// Parse against the system's time zone and the current time.
    fn from_str(input: &str) -> Result<Self, Refusal> {
        Self::parse_at(input, jiff::Timestamp::now(), &TimeZone::system())
    }
}

/// Which end of its day a bare date stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edge {
    /// Local midnight at the start of the day.
    Start,
    /// The last whole second of the day (Gitea compares in whole seconds, inclusively).
    End,
}

fn parse_bound(
    input: &str,
    now: jiff::Timestamp,
    tz: &TimeZone,
    edge: Edge,
) -> Result<Timestamp, Refusal> {
    let text = input.trim();
    if let Ok(t) = text.parse::<jiff::Timestamp>() {
        return Ok(Timestamp::from_jiff(t));
    }
    if let Ok(date) = text.parse::<jiff::civil::Date>() {
        let unusable = |e: jiff::Error| Refusal::new(format!("{text:?} is not a usable date: {e}"));
        let at = match edge {
            Edge::Start => date.to_zoned(tz.clone()).map_err(unusable)?.timestamp(),
            Edge::End => date
                .tomorrow()
                .and_then(|next| next.to_zoned(tz.clone()))
                .and_then(|next| next.timestamp().checked_sub(jiff::SignedDuration::from_secs(1)))
                .map_err(unusable)?,
        };
        return Ok(Timestamp::from_jiff(at));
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
        return Ok(Timestamp::from_jiff(ago));
    }
    Err(Refusal::new(format!(
        "{input:?} is not a point in time; write a date (2026-09-01), an RFC 3339 instant \
         (2026-09-01T09:00:00Z), or a duration meaning \"ago\" (7d, 12h)"
    )))
}

/// Refuse a `--since` later than `--until` before any request: nothing could match, and an
/// empty answer would read as "nothing happened" rather than "the window is backwards".
///
/// Gitea compares both ends inclusively and in whole seconds (`updated_unix >= since` and
/// `<= before`, for issues and notifications alike), so equal bounds, or bounds within the same
/// second, still match what was updated in that second and are not refused.
pub fn check_window(since: Option<&TimeBound>, until: Option<&EndBound>) -> gitea_core::Result<()> {
    if let (Some(TimeBound(since)), Some(EndBound(until))) = (since, until)
        && since.as_jiff().as_second() > until.as_jiff().as_second()
    {
        return Err(gitea_core::error::usage(format!(
            "--since {since} is after --until {until}, so nothing could match; swap them"
        )));
    }
    Ok(())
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

    #[test]
    fn a_bare_number_is_not_a_point_in_time() {
        let e = gitea_core::Error::from(bound("7").unwrap_err());
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("RFC 3339"), "{e}");
    }

    #[test]
    fn a_backwards_window_is_refused() {
        let ts = |s: &str| Timestamp::from_jiff(s.parse().expect("an instant"));
        let (early, late) = (ts("2026-01-01T00:00:00Z"), ts("2026-02-01T00:00:00Z"));
        assert!(check_window(Some(&TimeBound(early)), Some(&EndBound(late))).is_ok());
        assert!(check_window(Some(&TimeBound(early)), None).is_ok());
        // Inclusive, in whole seconds: an instant window, or one inside a second, can match.
        assert!(check_window(Some(&TimeBound(early)), Some(&EndBound(early))).is_ok());
        let later_in_the_second = TimeBound(ts("2026-01-01T00:00:00.5Z"));
        assert!(check_window(Some(&later_in_the_second), Some(&EndBound(early))).is_ok());
        let e = check_window(Some(&TimeBound(late)), Some(&EndBound(early))).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--since"), "{e}");
    }

    /// Bug this prevents: `--until 2026-01-31` read as midnight at the start of the 31st, leaving
    /// out the day the user named, and `--since D --until D` matching one second.
    #[test]
    fn a_bare_until_date_is_the_last_second_of_that_local_day() {
        let now: jiff::Timestamp = "2026-09-10T12:00:00Z".parse().expect("an instant");
        let tz = TimeZone::fixed(jiff::tz::offset(13));
        let end =
            |s: &str| EndBound::parse_at(s, now, &tz).map(|EndBound(t)| t.as_jiff().to_string());
        // The end of 1 September in UTC+13 is 10:59:59 on 1 September, in UTC.
        assert_eq!(end("2026-09-01").unwrap(), "2026-09-01T10:59:59Z");
        // Every other form reads as it does for --since.
        assert_eq!(end("2026-09-01T09:00:00Z").unwrap(), "2026-09-01T09:00:00Z");
        assert_eq!(end("7d").unwrap(), "2026-09-03T12:00:00Z");
        assert!(end("soon").is_err());
        // A one-day window passes the check and spans the whole day.
        let since = TimeBound::parse_at("2026-09-01", now, &tz).unwrap();
        let until = EndBound::parse_at("2026-09-01", now, &tz).unwrap();
        assert!(check_window(Some(&since), Some(&until)).is_ok());
        assert_eq!(until.0.as_jiff().as_second() - since.0.as_jiff().as_second(), 86_399);
    }
}
