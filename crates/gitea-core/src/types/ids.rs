//! Newtyped identifiers.
//!
//! These exist to prevent one specific, expensive bug. Gitea objects carry *both* a global
//! database `id` and a per-repository `index`/`number`, and the API is inconsistent about
//! which one a path parameter wants:
//!
//! ```text
//! GET    /repos/{owner}/{repo}/issues/{index}            <- the number users see, e.g. #42
//! DELETE /repos/{owner}/{repo}/issues/comments/{id}      <- a global row id, e.g. 918273
//! ```
//!
//! Passing the wrong one either 404s or — far worse — silently operates on a *different,
//! real* issue. That is the most common class of Gitea/Gitea API bug, and here it is a
//! compile error.
//!
//! Note the deliberate absence of `Deref` and of `From<Id> for i64`: the friction is the
//! point. Use `.get()` when you genuinely need the integer.

use std::fmt;
use std::str::FromStr;

/// Failed to parse an identifier from a string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseIdError {
    pub input: String,
}

impl fmt::Display for ParseIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let input = &self.input;
        let trimmed = input.trim();
        if trimmed.starts_with("##") {
            return write!(f, "{input:?} is not a number: write it with at most one `#`");
        }
        let hashed = trimmed.strip_prefix('#');
        let digits = hashed.unwrap_or(trimmed);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return write!(f, "{input:?} is not a number");
        }
        if digits.bytes().all(|b| b == b'0') {
            return write!(f, "{input:?} is not an id: they are numbered from 1");
        }
        if digits.parse::<i64>().is_err() {
            return write!(f, "{input:?} is too large to be an id");
        }
        // Digits that parse: only a database id refuses them, for their `#`.
        write!(
            f,
            "{input:?} is not an id: `#` marks an issue or pull request number, so write the id \
             without it"
        )
    }
}

/// `s` as a strictly positive decimal number: ASCII digits and nothing else, no sign.
fn positive(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok().filter(|n| *n > 0)
}

impl std::error::Error for ParseIdError {}

/// `s` as an id, with one leading `#` taken off only when `hash` allows it: ASCII digits, at
/// least 1. `+3` and `-3` are what `i64` would take, and neither is anything a user means.
fn parse_id(s: &str, hash: bool) -> Result<i64, ParseIdError> {
    let t = s.trim();
    let t = if hash { t.strip_prefix('#').unwrap_or(t) } else { t };
    positive(t).ok_or_else(|| ParseIdError { input: crate::http::redact::typed(s) })
}

/// A per-repository number, the `#42` users see: parses with or without one leading `#`.
macro_rules! number_id {
    ($(#[$m:meta])* $name:ident) => {
        int_id!(@base $(#[$m])* $name);

        impl FromStr for $name {
            type Err = ParseIdError;

            /// Accepts one leading `#`, so `gea issue view '#42'` works as users expect.
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                parse_id(s, true).map(Self)
            }
        }
    };
}

/// A global database id. Never written with `#`, which is how a *number* is written: reading
/// `#3` as id 3 would act on whatever row has that id.
macro_rules! int_id {
    ($(#[$m:meta])* $name:ident) => {
        int_id!(@base $(#[$m])* $name);

        impl FromStr for $name {
            type Err = ParseIdError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                parse_id(s, false).map(Self)
            }
        }
    };
    (@base $(#[$m:meta])* $name:ident) => {
        $(#[$m])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default,
            serde::Serialize, serde::Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(i64);

        impl $name {
            pub const fn new(v: i64) -> Self {
                Self(v)
            }

            pub const fn get(self) -> i64 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl From<i64> for $name {
            fn from(v: i64) -> Self {
                Self(v)
            }
        }

    };
}

int_id!(
    /// Global database id of an issue. **Not** the number users see — that is [`IssueIndex`].
    IssueId
);
number_id!(
    /// Per-repository issue or pull-request number. This is what `#42` means, and what
    /// `/issues/{index}` and `/pulls/{index}` want.
    IssueIndex
);
int_id!(
    /// Global database id of a pull request. Differs from the pull request's [`IssueIndex`].
    PullRequestId
);
int_id!(/// Global database id of a repository.
    RepoId);
int_id!(/// Global database id of a user.
    UserId);
int_id!(/// Global database id of an organization.
    OrgId);
int_id!(/// Global database id of a team.
    TeamId);
int_id!(/// Global database id of a comment.
    CommentId);
int_id!(/// Global database id of a label.
    LabelId);
int_id!(/// Global database id of a milestone.
    MilestoneId);
int_id!(/// Global database id of a release.
    ReleaseId);
int_id!(/// Global database id of an attachment.
    AttachmentId);
int_id!(/// Global database id of an Actions run.
    RunId);
int_id!(/// Global database id of an Actions job.
    JobId);
int_id!(/// Global database id of an Actions artifact.
    ArtifactId);
int_id!(/// Global database id of a webhook.
    HookId);
int_id!(/// Global database id of an SSH or deploy key.
    KeyId);
int_id!(/// Global database id of a tracked-time entry.
    TrackedTimeId);
int_id!(/// Global database id of a pull-request review.
    ReviewId);
int_id!(/// Global database id of a project board.
    ProjectId);
int_id!(/// Global database id of a column on a project board.
    ColumnId);
int_id!(/// Global database id of a notification thread.
    NotificationId);
int_id!(
    /// Global database id of a tag protection rule. Users name a rule by its pattern; this is
    /// what the routes take once `gea` has found it.
    TagProtectionId
);

impl TryFrom<TagProtectionId> for i32 {
    type Error = crate::Error;

    /// The generated tag-protection routes take an `i32`. An id past its range is a usage error
    /// naming the id, rather than a truncated id addressing some other rule.
    fn try_from(id: TagProtectionId) -> Result<Self, Self::Error> {
        i32::try_from(id.get()).map_err(|_| {
            crate::error::usage(format!(
                "tag protection rule id {id} is out of range for this server's API"
            ))
        })
    }
}

number_id!(
    /// Per-repository Actions run number, the `#3623` the web UI shows. **Not** the id the
    /// run routes take; that is [`RunId`].
    RunNumber
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_protection_id_out_of_i32_range_is_a_usage_error() {
        assert_eq!(i32::try_from(TagProtectionId::new(7)).ok(), Some(7));
        let err =
            i32::try_from(TagProtectionId::new(i64::from(i32::MAX) + 1)).expect_err("too big");
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("2147483648"), "{err}");
    }

    #[test]
    fn parses_plain_and_hashed() {
        assert_eq!("42".parse::<IssueIndex>().unwrap(), IssueIndex::new(42));
        assert_eq!("#42".parse::<IssueIndex>().unwrap(), IssueIndex::new(42));
        assert_eq!(" #42 ".parse::<IssueIndex>().unwrap(), IssueIndex::new(42));
    }

    #[test]
    fn project_notification_and_run_number_ids_parse_and_serialize_bare() {
        assert_eq!("#3623".parse::<RunNumber>().unwrap(), RunNumber::new(3623));
        assert_eq!(RunNumber::new(3623).to_string(), "3623");
        assert_eq!("12".parse::<ProjectId>().unwrap().get(), 12);
        assert_eq!(serde_json::to_string(&ColumnId::new(4)).unwrap(), "4");
        assert_eq!(serde_json::from_str::<NotificationId>("9").unwrap(), NotificationId::new(9));
    }

    /// Bug this prevents: `#3` read as database id 3. `#` is how an issue or pull request
    /// *number* is written, so `gea notification read '#3'` reading thread 3 acts on a thread
    /// the user never named. Only the numbers take `#`, and only once.
    #[test]
    fn only_a_number_takes_a_hash_and_only_one() {
        assert_eq!("#42".parse::<IssueIndex>().unwrap(), IssueIndex::new(42));
        assert!("##42".parse::<IssueIndex>().is_err());
        assert!("##3623".parse::<RunNumber>().is_err());
        let e = "#3".parse::<NotificationId>().unwrap_err();
        assert!(e.to_string().contains("write the id without it"), "{e}");
        assert!("#3".parse::<CommentId>().is_err());
        assert!("#3".parse::<ProjectId>().is_err());
        assert!("#3".parse::<RunId>().is_err());
        assert_eq!("3".parse::<NotificationId>().unwrap(), NotificationId::new(3));
    }

    /// Bug this prevents: `+3`, `-3`, `0` or `#-3` read as ids, so a sign typed by accident
    /// addressed a row nobody named (or a route Gitea answers oddly for). Digits only, after
    /// the one `#` a number may have, and at least 1.
    #[test]
    fn an_id_is_ascii_digits_and_positive() {
        for bad in ["+3", "-3", "0", "00", "#-3", "#+3", "#0", "٣", " 3 4", "3_0"] {
            assert!(bad.parse::<IssueIndex>().is_err(), "{bad:?}");
            assert!(bad.parse::<CommentId>().is_err(), "{bad:?}");
        }
        assert_eq!("007".parse::<CommentId>().unwrap(), CommentId::new(7));
        // Each refusal says what is wrong with it.
        let said = |s: &str| s.parse::<IssueIndex>().unwrap_err().to_string();
        assert!(said("0").contains("numbered from 1"), "{}", said("0"));
        assert!(said("#00").contains("numbered from 1"), "{}", said("#00"));
        assert!(
            said("99999999999999999999").contains("too large"),
            "{}",
            said("99999999999999999999")
        );
        for not_zero in ["##3", "##0", "-3", "abc", "99999999999999999999"] {
            assert!(!said(not_zero).contains("numbered from 1"), "{not_zero}: {}", said(not_zero));
        }
        assert!(said("##3").contains("one `#`"), "{}", said("##3"));
        assert_eq!(" 3 ".parse::<CommentId>().unwrap(), CommentId::new(3));
    }

    #[test]
    fn rejects_nonsense() {
        assert!("abc".parse::<IssueIndex>().is_err());
        assert!("".parse::<IssueIndex>().is_err());
    }

    #[test]
    fn serializes_transparently() {
        // The wire format must be a bare integer, not {"0": 42}.
        assert_eq!(serde_json::to_string(&RepoId::new(7)).unwrap(), "7");
        assert_eq!(serde_json::from_str::<RepoId>("7").unwrap(), RepoId::new(7));
    }
}
