//! A revision as a user types it: a branch, a tag, or a commit id, full or short.

use std::fmt;
use std::str::FromStr;

use super::Refusal;

/// A revision as typed — `main`, `v1.2.0`, `f36d1a7`, a whole id — for a route that resolves it
/// on the server (`/git/commits/{sha}`, `/commits?sha=`, a branch's `old_ref_name`).
///
/// Deliberately not classified locally: Gitea resolves branch, tag and commit alike, and a guess
/// here (is `defaced` a commit or a branch?) would only be a second answer that can disagree
/// with the server's. What is refused is what can never be a revision and would otherwise reach
/// the server as a confusing 404 or be read as a flag: an empty value, whitespace or a control
/// character, a leading `-`, and a leading or trailing `.`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RevArg(String);

impl RevArg {
    /// The revision as typed.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RevArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for RevArg {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        if raw.is_empty() {
            return Err(Refusal::new(
                "the revision is empty; pass a branch, a tag or a commit SHA",
            ));
        }
        if raw.starts_with('-') {
            return Err(Refusal::new(format!(
                "{raw:?} starts with '-', which no branch, tag or commit does"
            )));
        }
        // Git refuses a ref that starts or ends with `.`, and a commit id holds none: such a
        // value is a range split in the wrong place (`a....b` read as `a...` and `.b`).
        if raw.starts_with('.') || raw.ends_with('.') {
            return Err(Refusal::new(format!(
                "{raw:?} starts or ends with '.', which no branch, tag or commit does"
            )));
        }
        if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(Refusal::new(format!(
                "{raw:?} holds whitespace or a control character, which no branch, tag or \
                 commit does"
            )));
        }
        Ok(Self(raw.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rev_arg_refuses_empty_whitespace_and_leading_dash() {
        for ok in ["main", "feat/x", "v1.2.0", "f36d1a7", "HEAD~2", "a..b"] {
            assert_eq!(ok.parse::<RevArg>().map(|r| r.to_string()).ok().as_deref(), Some(ok));
        }
        for bad in ["", " ", "a b", "-x", "--all", "a\tb", "a\u{1b}b", " main", ".b", "a.", "."] {
            let err = gitea_core::Error::from(bad.parse::<RevArg>().expect_err(bad));
            assert_eq!(err.exit_code(), 2, "{bad:?}");
        }
    }
}
