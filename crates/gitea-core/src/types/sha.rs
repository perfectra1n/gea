//! A commit id.

use std::fmt;
use std::str::FromStr;

/// A commit id, full or abbreviated: 7 to 64 hex digits (a full id is 40 for SHA-1, 64 for
/// SHA-256). Stored lowercase.
///
/// An id rather than any revision. Gitea resolves what it is given in the repository
/// (`git.Repository.GetCommit`), so a branch name would be accepted too — and would name
/// wherever that branch points *now*, which is not a fact worth recording about a merge. An
/// abbreviated id is fine: the server expands it and stores the full one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommitSha(String);

impl CommitSha {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CommitSha {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<CommitSha> for String {
    fn from(sha: CommitSha) -> Self {
        sha.0
    }
}

/// Failed to parse a [`CommitSha`]. The message says how to get a full one, because the usual
/// cause is pasting the seven-character id `git log --oneline` shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseShaError {
    pub input: String,
}

impl fmt::Display for ParseShaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?} is not a commit id (7 to 64 hex digits); `git rev-parse <ref>` prints one",
            self.input
        )
    }
}

impl std::error::Error for ParseShaError {}

impl FromStr for CommitSha {
    type Err = ParseShaError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim();
        if (7..=64).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Self(t.to_ascii_lowercase()))
        } else {
            Err(ParseShaError { input: s.to_owned() })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_and_abbreviated_ids_parse_and_are_lowercased() {
        let sha1 = "ABCDEF0123456789abcdef0123456789ABCDEF01";
        assert_eq!(sha1.parse::<CommitSha>().map(String::from), Ok(sha1.to_ascii_lowercase()));
        let sha256 = "a".repeat(64);
        assert_eq!(sha256.parse::<CommitSha>().map(String::from), Ok(sha256));
        assert_eq!("ABC1234".parse::<CommitSha>().map(String::from), Ok("abc1234".to_owned()));
    }

    /// Bug this prevents: a branch name or a typo reaching the server as a "commit", where a
    /// branch name would silently record wherever that branch points now.
    #[test]
    fn branch_names_and_short_or_long_strings_are_refused_with_a_way_to_get_an_id() {
        for bad in ["main", "abc123", "", &"g".repeat(40), &"a".repeat(65)] {
            let err = bad.parse::<CommitSha>().expect_err(bad);
            assert!(err.to_string().contains("git rev-parse"), "{err}");
        }
    }
}
