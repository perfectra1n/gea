//! Points in time on the command line: deadlines and the bounds of a time window.
//!
//! The two read a bare date differently, on purpose. A [`Deadline`] is stored on the server and
//! shown to everybody, so a bare date is midnight UTC, which is what Gitea's own date picker
//! sends. A [`TimeBound`] narrows what *you* are shown, so a bare date is your own local midnight:
//! somebody in UTC+13 asking for "since 2026-09-01" means their first of September.

use std::fmt;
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

/// A calendar day, as the activity routes take it: `YYYY-MM-DD`, in the server's time zone.
///
/// A day and not an instant: the routes filter by calendar day, so a time of day or a relative
/// form (`7d`) would have to be thrown away, and a flag that silently dropped half of what was
/// typed is worse than one that refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarDay(jiff::civil::Date);

impl CalendarDay {
    /// The day as the query takes it, `2026-10-11`.
    pub fn as_query(self) -> String {
        self.0.to_string()
    }
}

impl FromStr for CalendarDay {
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

/// A due date: a calendar day, written as `YYYY-MM-DD` or as an RFC 3339 timestamp whose date,
/// as written, is the day (`2026-12-31T22:00:00-05:00` is the 31st, though it is the 1st in UTC).
/// Its time of day is not kept: Gitea shows a due date as a day.
///
/// Gitea keeps a due date at 23:59:59 of its day in the server's own time zone, which no client
/// can know, and only its deadline routes put it there: `POST /issues/{n}/deadline`, and a
/// milestone's `PATCH` (`ParseAPIDeadlineToEndOfDay`, `ApplyAPIDeadlineTimestamp`), each of which
/// takes the date of what it is sent. So an issue's or pull request's due date is set through
/// the deadline route, as Gitea's own page sets it, and a new milestone's is sent again in a
/// `PATCH` once the milestone exists, in [`DueDay::api_form`]. A create stores the instant it
/// is sent as it is, so `--deadline 2026-12-31` sent as one instant would be overdue hours early
/// or late depending on the server's zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DueDay {
    day: jiff::civil::Date,
    /// The instant as given, sent should the day's instant be past what a timestamp holds.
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
        if day > Self::LAST {
            return Err(Refusal::new(format!(
                "{day} is too far away for a due date; the last day is {}",
                Self::LAST
            )));
        }
        Ok(Self { day, at })
    }
}

impl DueDay {
    /// The last day whose end is an instant in every zone gea can read back: a timestamp ends at
    /// 22:00 UTC on 9999-12-30, so the 30th's 23:59:59 at UTC, where Gitea would keep it, is
    /// past it, and the due date would read back as none.
    const LAST: jiff::civil::Date = jiff::civil::date(9999, 12, 29);

    /// The offset [`DueDay::instant`] is written at: UTC+13, so it is on the day from New
    /// Zealand's summer and Tonga to UTC-10; only zones east of UTC+13 (UTC+13:45, UTC+14) see
    /// the next day.
    const AT: i8 = 13;

    /// An instant on this day almost everywhere, 23:59:59 at UTC+13 (10:59:59 UTC): what a
    /// milestone's create carries, which keeps the instant it is sent, until the `PATCH` after it
    /// moves it to the end of the day in the server's zone.
    pub fn instant(self) -> Timestamp {
        // Fails only at the ends of what a timestamp holds; the instant given is the fallback.
        self.day
            .at(23, 59, 59, 0)
            .to_zoned(TimeZone::fixed(jiff::tz::offset(Self::AT)))
            .map_or(self.at, |end| Timestamp::from_jiff(end.timestamp()))
    }

    /// The day as Gitea's deadline routes take it: midnight UTC of the day, an RFC 3339 instant
    /// every version reads, whose date (in the offset written, UTC) is the day. Gitea moves it to
    /// 23:59:59 of that date in its own zone.
    pub fn api_form(self) -> String {
        format!("{}T00:00:00Z", self.day)
    }

    /// [`DueDay::instant`] as a milestone's `PATCH` takes it, written at UTC+13: on this day
    /// whatever the server does with it. Gitea 1.25 and later take its date as written and move it
    /// to the end of that day in their zone; older ones store it as sent, an instant on the day
    /// almost everywhere, where midnight UTC would be overdue the whole day.
    pub fn on_the_day_form(self) -> String {
        format!("{}T23:59:59+{:02}:00", self.day, Self::AT)
    }

    /// Whether `written`, a due date as Gitea writes it (RFC 3339, in the server's own zone), is
    /// already this day as Gitea keeps one: 23:59:59 on it, in the offset written. Read in that
    /// one zone, so one instant is one day; any other time (an instant a create stored as sent,
    /// such as the 23:59:59 at UTC+13 an older gea sent) is not, and is sent again, which is how
    /// an old early deadline gets repaired.
    ///
    /// A server that writes its times in one zone (`DEFAULT_UI_LOCATION`) but takes the end of
    /// a day in another (its process zone) stores a time that is never 23:59:59 as written: its
    /// due dates are sent again on every `--update-existing`, which Gitea answers with the same
    /// due date. That "Updated" is harmless, and the price of repairing the early ones.
    pub fn is_due_on(self, written: &str) -> bool {
        // The date and time as written, before the offset (`Z` included, which jiff will not
        // read as a civil time); the whole has to be an instant first.
        let written = written.trim();
        written.parse::<jiff::Timestamp>().is_ok()
            && written.get(..19).and_then(|t| t.parse::<jiff::civil::DateTime>().ok()).is_some_and(
                |local| {
                    local.date() == self.day && local.time() == jiff::civil::time(23, 59, 59, 0)
                },
            )
    }
}

impl serde::Serialize for DueDay {
    /// The day, `2026-12-31`, as `--deadline` takes it back.
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for DueDay {
    /// What `--deadline` reads: the day, or a timestamp whose date as written is the day (which
    /// is what a draft saved by an older gea holds).
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for DueDay {
    /// The day, as `--deadline` takes it back: `2026-12-31`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.day.fmt(f)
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
        point(input, now, tz, Day::Start).map(Self)
    }
}

/// The end of a time window (`--until`): a [`TimeBound`], except that a bare date is the *last*
/// second of that local day rather than its first, so `--until 2026-09-30` keeps the 30th.
///
/// The last second, inclusive, because that is how the API reads it: Gitea's `before` keeps
/// what was recorded at or before the given second, and records whole seconds. An instant or a
/// duration is the same point as it is for a [`TimeBound`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndBound(pub Timestamp);

impl EndBound {
    /// Parse `input` as seen at `now` from the time zone `tz`.
    pub fn parse_at(input: &str, now: jiff::Timestamp, tz: &TimeZone) -> Result<Self, Refusal> {
        point(input, now, tz, Day::End).map(Self)
    }
}

impl FromStr for EndBound {
    type Err = Refusal;

    /// Parse against the system's time zone and the current time.
    fn from_str(input: &str) -> Result<Self, Refusal> {
        Self::parse_at(input, jiff::Timestamp::now(), &TimeZone::system())
    }
}

/// Which instant of a bare date's local day a bound means.
#[derive(Clone, Copy)]
enum Day {
    /// Its first: where a window starts.
    Start,
    /// Its last whole second: where a window ends, inclusively.
    End,
}

/// One end of a window, read as [`TimeBound`] documents, with a bare date read as `day` says.
fn point(input: &str, now: jiff::Timestamp, tz: &TimeZone, day: Day) -> Result<Timestamp, Refusal> {
    let text = input.trim();
    let unusable = |e: jiff::Error| Refusal::new(format!("{text:?} is not a usable date: {e}"));
    match Written::read(text)? {
        Some(Written::Instant(t)) => return Ok(Timestamp::from_jiff(t)),
        Some(Written::Date(date)) => {
            let at = match day {
                Day::Start => date.to_zoned(tz.clone()).map_err(unusable)?.timestamp(),
                Day::End => date
                    .tomorrow()
                    .and_then(|next| next.to_zoned(tz.clone()))
                    .and_then(|next| {
                        next.timestamp().checked_sub(jiff::SignedDuration::from_secs(1))
                    })
                    .map_err(unusable)?,
            };
            return Ok(Timestamp::from_jiff(at));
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
        return Ok(Timestamp::from_jiff(ago));
    }
    Err(Refusal::new(format!(
        "{input:?} is not a point in time; write a date (2026-09-01), an RFC 3339 instant \
         (2026-09-01T09:00:00Z), or a duration meaning \"ago\" (7d, 12h)"
    )))
}

impl FromStr for TimeBound {
    type Err = Refusal;

    /// Parse against the system's time zone and the current time.
    fn from_str(input: &str) -> Result<Self, Refusal> {
        Self::parse_at(input, jiff::Timestamp::now(), &TimeZone::system())
    }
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
    fn day_refuses_anything_but_a_date() {
        assert_eq!("2026-10-11".parse::<CalendarDay>().unwrap().as_query(), "2026-10-11");
        for bad in ["2026-13-01", "2026-10-11T12:00", "7d", "yesterday", "", "2026-1-1"] {
            let refusal = bad.parse::<CalendarDay>().expect_err(bad);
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

    /// Bug this prevents: `--deadline 2026-12-31T22:00:00-05:00` due on January 1, because the
    /// instant's UTC date was taken. The day is the one written; the time of day is dropped.
    #[test]
    fn a_due_day_is_the_date_as_written() {
        let day = |s: &str| s.parse::<DueDay>().unwrap().to_string();
        assert_eq!(day("2026-12-31"), "2026-12-31");
        assert_eq!(day(" 2026-12-31 "), "2026-12-31");
        assert_eq!(day("2026-12-31T08:00:00Z"), "2026-12-31");
        assert_eq!(day("2026-12-31T22:00:00-05:00"), "2026-12-31");
        assert_eq!(day("2027-01-01T01:00:00+13:00"), "2027-01-01");
        let e = "31/12/2026".parse::<DueDay>().unwrap_err();
        assert!(e.to_string().contains("YYYY-MM-DD"), "{e}");
    }

    /// Bug this prevents: `--deadline 2026-12-31` sent as 23:59:59 UTC, which a server in any
    /// zone east of UTC shows as January 1. The instant sent is on the 31st wherever the server
    /// is, from UTC-10 to UTC+13 (New Zealand's summer, Tonga); and the edit form, which Gitea
    /// moves to 23:59:59 of the day in the offset it was written in, lands on that same instant,
    /// so create and edit agree. Zones east of UTC+13 (UTC+13:45, UTC+14) and UTC-11/-12 are the
    /// documented limit.
    #[test]
    fn a_due_day_stays_on_its_day_in_every_zone() {
        let due = "2026-12-31".parse::<DueDay>().unwrap();
        let at = due.instant().as_jiff();
        assert_eq!(at.to_string(), "2026-12-31T10:59:59Z");
        let day_in =
            |hours: i8| at.to_zoned(TimeZone::fixed(jiff::tz::offset(hours))).date().to_string();
        for hours in [-10, -5, 0, 1, 5, 9, 12, 13] {
            assert_eq!(day_in(hours), "2026-12-31", "UTC{hours:+}");
        }
        // The limit: the next day east of UTC+13 (UTC+13:45, UTC+14), the day before at UTC-11.
        assert_eq!(day_in(14), "2027-01-01");
        let chatham_summer = jiff::tz::Offset::from_seconds(13 * 3600 + 45 * 60).unwrap();
        assert_eq!(at.to_zoned(TimeZone::fixed(chatham_summer)).date().to_string(), "2027-01-01");
        assert_eq!(day_in(-11), "2026-12-30");
    }

    /// Bug this prevents: a due date sent as 23:59:59 at UTC+13, which a server at UTC stores
    /// as 10:59:59 and shows as overdue thirteen hours before the day ends. The deadline routes
    /// are sent midnight UTC of the day, whose date Gitea moves to the end of in its own zone; a
    /// stored due date is on the day when it is that day's end in some zone.
    #[test]
    fn a_due_day_goes_to_the_deadline_routes_as_its_date() {
        let due = "2026-12-31T22:00:00-05:00".parse::<DueDay>().unwrap();
        assert_eq!(due.api_form(), "2026-12-31T00:00:00Z");
        assert!(due.is_due_on("2026-12-31T23:59:59Z"));
        assert!(due.is_due_on("2026-12-31T23:59:59-05:00"), "the end of the 31st at UTC-5");
        assert!(due.is_due_on("2026-12-31T23:59:59+09:00"), "the end of the 31st at UTC+9");
        // Any other time is repaired: a create's instant, an older gea's 23:59:59 at UTC+13 on a
        // server at UTC, midnight UTC written west of UTC.
        assert!(!due.is_due_on("2026-12-31T10:59:59Z"));
        assert!(!due.is_due_on("2026-12-31T00:00:00Z"));
        assert!(!due.is_due_on("2026-12-30T19:00:00-05:00"));
        // ... unless the server's own zone is UTC+13, where it is the day's end.
        assert!(due.is_due_on("2026-12-31T23:59:59+13:00"));
        // One instant, one day: the end of the 30th, in the zone it was written in.
        assert!(!due.is_due_on("2026-12-30T23:59:59Z"));
        assert!(!due.is_due_on("2026-12-30T23:59:59-11:00"));
        let json = serde_json::to_string(&due).unwrap();
        assert_eq!(json, r#""2026-12-31""#);
        let back: DueDay = serde_json::from_str(r#""2026-12-31T10:59:59Z""#).unwrap();
        assert_eq!(back.to_string(), "2026-12-31", "a draft an older gea saved");
    }

    /// Bug this prevents: `--deadline 9999-12-31` sent, stored by Gitea at 23:59:59 of it in its
    /// zone, and read back as no due date, an instant past the last one there is. The last day
    /// whose end is an instant everywhere is the last day taken.
    #[test]
    fn a_due_day_that_no_timestamp_holds_is_refused() {
        for text in ["9999-12-30", "9999-12-30T00:00:00Z"] {
            let e = text.parse::<DueDay>().unwrap_err().to_string();
            assert!(e.contains("the last day is 9999-12-29"), "{text}: {e}");
        }
        // The 31st is no instant at all, and refused as a date gea cannot use.
        assert!("9999-12-31".parse::<DueDay>().is_err());
        let last = "9999-12-29".parse::<DueDay>().unwrap();
        let end = last.day.at(23, 59, 59, 0).to_zoned(TimeZone::fixed(jiff::tz::offset(-12)));
        assert!(end.is_ok(), "the end of the last day at UTC-12 is an instant");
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

    fn end(input: &str) -> Result<String, Refusal> {
        let now: jiff::Timestamp = "2026-09-10T12:00:00Z".parse().expect("an instant");
        let tz = TimeZone::fixed(jiff::tz::offset(13));
        EndBound::parse_at(input, now, &tz).map(|EndBound(ts)| ts.as_jiff().to_string())
    }

    /// Bug this prevents: `times list --until 2026-09-30` dropping the whole of the 30th, because
    /// the bare date was read as that day's first instant. As the end of a window a bare date is
    /// its last second (local), which the API's inclusive, whole-second `before` keeps; an
    /// instant or a duration is the same point either way, and the offset rule is the same.
    #[test]
    fn a_bare_end_is_the_last_second_of_that_local_day() {
        // The 30th ends at midnight of the 1st in UTC+13, which is 11:00 on the 30th in UTC.
        assert_eq!(end("2026-09-30").unwrap(), "2026-09-30T10:59:59Z");
        assert_eq!(end("2026-09-01T09:00:00Z").unwrap(), "2026-09-01T09:00:00Z");
        assert_eq!(end("7d").unwrap(), bound("7d").unwrap());
        for input in ["2026-09-30T13:45:00", "garbage", "7"] {
            let e = gitea_core::Error::from(end(input).unwrap_err());
            assert_eq!(e.exit_code(), 2, "{input}: {e}");
        }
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
        // A one-day window (the same bare date at both ends) passes and spans the whole day.
        let now: jiff::Timestamp = "2026-09-10T12:00:00Z".parse().expect("an instant");
        let tz = TimeZone::fixed(jiff::tz::offset(13));
        let since = TimeBound::parse_at("2026-09-01", now, &tz).unwrap();
        let until = EndBound::parse_at("2026-09-01", now, &tz).unwrap();
        assert!(check_window(Some(&since), Some(&until)).is_ok());
        assert_eq!(until.0.as_jiff().as_second() - since.0.as_jiff().as_second(), 86_399);
    }
}
