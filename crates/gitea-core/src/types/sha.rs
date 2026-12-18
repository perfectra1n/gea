//! A full commit id.

use std::fmt;
use std::str::FromStr;

/// A full commit id: 40 hex digits for a SHA-1 repository, 64 for SHA-256. Stored lowercase.
///
/// Full length on purpose. The places that take one — recording a pull request as merged by
/// hand, for example — compare it against the server's own object ids, and Gitea refuses an
/// abbreviated id there with an unhelpful message. Refusing it at the command line means the
/// user is told how to get the full one before a request is sent.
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
            "{:?} is not a full commit id (40 or 64 hex digits); `git rev-parse <ref>` prints one",
            self.input
        )
    }
}

impl std::error::Error for ParseShaError {}

impl FromStr for CommitSha {
    type Err = ParseShaError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim();
        if matches!(t.len(), 40 | 64) && t.bytes().all(|b| b.is_ascii_hexdigit()) {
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
    fn full_sha1_and_sha256_ids_parse_and_are_lowercased() {
        let sha1 = "ABCDEF0123456789abcdef0123456789ABCDEF01";
        assert_eq!(sha1.parse::<CommitSha>().map(String::from), Ok(sha1.to_ascii_lowercase()));
        let sha256 = "a".repeat(64);
        assert_eq!(sha256.parse::<CommitSha>().map(String::from), Ok(sha256));
    }

    /// Bug this prevents: an abbreviated id reaching the server, which refuses it without
    /// saying that the length was the problem.
    #[test]
    fn abbreviated_and_non_hex_ids_are_refused_with_a_way_to_get_a_full_one() {
        for bad in ["abc1234", "", &"g".repeat(40), &"a".repeat(41)] {
            let err = bad.parse::<CommitSha>().expect_err(bad);
            assert!(err.to_string().contains("git rev-parse"), "{err}");
        }
    }
}
