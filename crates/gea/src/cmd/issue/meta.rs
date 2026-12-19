//! The fields `issue create`/`edit` and `pr create`/`edit` share, defined once: the due date,
//! the branch or tag an issue refers to, project boards, and dependencies.
//!
//! A pull request is an issue to Gitea for every one of these, so `gea pr` flattens the same
//! structs and sends the same bodies. Only `--ref` is issue-only: a pull request's ref is its
//! head branch.

use std::fmt;
use std::str::FromStr;

use clap::Args as ClapArgs;
use gitea_core::types::Timestamp;
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

use crate::args::{Deadline, Refusal};

// ------------------------------------------------------------------------------- due date

/// A due-date change: a date, or a clear. Never both: Gitea reads `unset_due_date` first, so a
/// body carrying both would clear a date the user asked to set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueDate {
    Set(Timestamp),
    Clear,
}

impl Serialize for DueDate {
    /// `{"due_date": ".."}` or `{"unset_due_date": true}`, to be flattened into a patch body.
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(1))?;
        match self {
            Self::Set(at) => map.serialize_entry("due_date", at)?,
            Self::Clear => map.serialize_entry("unset_due_date", &true)?,
        }
        map.end()
    }
}

/// `--deadline` on `create`.
#[derive(Debug, Default, ClapArgs)]
pub struct DeadlineArg {
    /// Due date: YYYY-MM-DD (the end of that day, UTC) or an RFC 3339 timestamp
    #[arg(long, value_name = "DATE")]
    pub deadline: Option<Deadline>,
}

impl DeadlineArg {
    /// The due date to send: the end of the deadline's UTC day.
    pub fn due(&self) -> Option<Timestamp> {
        self.deadline.map(Deadline::day_end_utc)
    }
}

/// `--deadline` and `--remove-deadline` on `edit`.
#[derive(Debug, Default, ClapArgs)]
pub struct DeadlineEdit {
    /// Set the due date: YYYY-MM-DD (the end of that day, UTC) or an RFC 3339 timestamp
    #[arg(long, value_name = "DATE")]
    pub deadline: Option<Deadline>,

    /// Clear the due date
    #[arg(long, conflicts_with = "deadline")]
    pub remove_deadline: bool,
}

impl DeadlineEdit {
    /// The change these flags ask for, if any.
    pub fn change(&self) -> Option<DueDate> {
        match (self.deadline, self.remove_deadline) {
            (Some(deadline), _) => Some(DueDate::Set(deadline.day_end_utc())),
            (None, true) => Some(DueDate::Clear),
            (None, false) => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.change().is_none()
    }
}

// ------------------------------------------------------------------------------------ ref

/// A branch or tag an issue refers to, as Gitea shows it on the issue. Never empty: an empty
/// `ref` is how the API clears one, which `--remove-ref` says out loud.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct IssueRef(String);

impl IssueRef {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for IssueRef {
    type Err = Refusal;

    fn from_str(s: &str) -> Result<Self, Refusal> {
        let s = s.trim();
        if s.is_empty() {
            return Err(Refusal::new("--ref needs a branch or tag; --remove-ref clears it"));
        }
        Ok(Self(s.to_owned()))
    }
}

impl fmt::Display for IssueRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `--ref` and `--remove-ref` on `issue edit`.
#[derive(Debug, Default, ClapArgs)]
pub struct RefEdit {
    /// The branch or tag the issue refers to
    #[arg(long = "ref", value_name = "REF")]
    pub set: Option<IssueRef>,

    /// Clear the issue's branch or tag
    #[arg(long, conflicts_with = "set")]
    pub remove_ref: bool,
}

impl RefEdit {
    /// The `ref` to send: the new one, or `""` to clear it.
    pub fn change(&self) -> Option<String> {
        match (&self.set, self.remove_ref) {
            (Some(r), _) => Some(r.as_str().to_owned()),
            (None, true) => Some(String::new()),
            (None, false) => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.change().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a body with both fields, which Gitea reads as a clear.
    #[test]
    fn due_date_and_unset_are_never_sent_together() {
        let at = "2026-12-31".parse::<Deadline>().unwrap().day_end_utc();
        assert_eq!(
            serde_json::to_value(DueDate::Set(at)).unwrap(),
            serde_json::json!({"due_date": "2026-12-31T23:59:59Z"})
        );
        assert_eq!(
            serde_json::to_value(DueDate::Clear).unwrap(),
            serde_json::json!({"unset_due_date": true})
        );
    }

    #[test]
    fn an_empty_ref_is_refused() {
        assert!("  ".parse::<IssueRef>().is_err());
        assert_eq!("main".parse::<IssueRef>().unwrap().as_str(), "main");
        let clear = RefEdit { set: None, remove_ref: true };
        assert_eq!(clear.change().as_deref(), Some(""));
    }
}
