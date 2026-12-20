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
/// the server as a confusing 404 or be read as a flag: an empty value, an ASCII space or control
/// character (the set git keeps out of a ref name), a leading `-`, a leading or trailing `.`, revision syntax Gitea does not resolve
/// (`~ ^ : ? * [ \`, `..`, `@{`), and `HEAD`/`@` (the server's HEAD is its default branch, not
/// the checkout's).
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

/// The characters of git's revision syntax, which no branch, tag or commit id holds.
const REV_SYNTAX: &[char] = &['~', '^', ':', '?', '*', '[', '\\'];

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
        // Gitea takes a branch, a tag or a commit id and nothing else: revision syntax
        // (`main~2`, `v1^`, `a..b`, `x@{1}`, `:path`) is answered "no valid ref or sha".
        if raw.contains("..") || raw.contains("@{") || raw.contains(REV_SYNTAX) {
            return Err(Refusal::new(format!(
                "{raw:?} is revision syntax, which Gitea does not resolve; pass a branch, a tag \
                 or a commit SHA"
            )));
        }
        // The server resolves `HEAD` in its bare repository, where it is the default branch, not
        // the commit checked out here: "here" is the REF left out.
        if raw == "HEAD" || raw == "@" {
            return Err(Refusal::new(format!(
                "{raw:?} would name the server's default branch, not your checkout; leave the \
                 REF out for the commit you are on, or pass its branch or SHA"
            )));
        }
        // Git refuses a ref that starts or ends with `.`, and a commit id holds none: such a
        // value is a range split in the wrong place (`a....b` read as `a...` and `.b`).
        if raw.starts_with('.') || raw.ends_with('.') {
            return Err(Refusal::new(format!(
                "{raw:?} starts or ends with '.', which no branch, tag or commit does"
            )));
        }
        // The characters git keeps out of a ref name, and no more: a ref `gea branch create`
        // can make must be one every command can name.
        if raw.chars().any(super::refname::not_in_a_ref) {
            return Err(Refusal::new(format!(
                "{raw:?} holds a space or a control character, which no branch, tag or \
                 commit does"
            )));
        }
        Ok(Self(raw.to_owned()))
    }
}

/// A revision for a filter or a guard that names one commit (`run list --commit`,
/// `run watch --expect-head`): in a checkout, anything `git rev-parse` resolves — `HEAD`,
/// `HEAD~2`, `main^` — and on the server a [`RevArg`].
///
/// Unlike a [`RevArg`], `HEAD` and revision syntax are accepted here, because the checkout
/// resolves them first; [`LocalRev::on_server`] refuses them when no checkout did. Refused at
/// once is what git would read as a flag or could never hold: an empty value, a leading `-`,
/// whitespace or a control character.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LocalRev(String);

impl LocalRev {
    /// The revision as typed.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// This revision as the server takes it, or why it cannot: `HEAD` and revision syntax mean
    /// something only in a checkout.
    pub fn on_server(&self) -> Result<RevArg, Refusal> {
        let raw = self.0.as_str();
        let checkout_only = raw == "HEAD"
            || raw == "@"
            || raw.contains("..")
            || raw.contains("@{")
            || raw.contains(REV_SYNTAX);
        match raw.parse::<RevArg>() {
            Err(_) if checkout_only => Err(Refusal::new(format!(
                "{raw:?} is git revision syntax, which only a checkout of this repository \
                 resolves, and none did; run this where the checkout has the commit, or pass a \
                 branch, a tag or a commit SHA"
            ))),
            other => other,
        }
    }
}

impl fmt::Display for LocalRev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for LocalRev {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        if raw.is_empty() {
            return Err(Refusal::new(
                "the revision is empty; pass a branch, a tag, a commit SHA or HEAD",
            ));
        }
        if raw.starts_with('-') {
            return Err(Refusal::new(format!("{raw:?} starts with '-', which no revision does")));
        }
        if raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(Refusal::new(format!(
                "{raw:?} holds whitespace or a control character, which no revision does"
            )));
        }
        Ok(Self(raw.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_rev_takes_git_syntax_and_refuses_it_for_the_server() {
        for ok in ["HEAD", "@", "HEAD~2", "main^", "f36d1a7", "main"] {
            assert!(ok.parse::<LocalRev>().is_ok(), "{ok}");
        }
        for bad in ["", "-x", "a b", "a\u{1b}b"] {
            assert!(bad.parse::<LocalRev>().is_err(), "{bad:?}");
        }
        let head: LocalRev = "HEAD~1".parse().unwrap();
        let err = gitea_core::Error::from(head.on_server().unwrap_err());
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("only a checkout"), "{err}");
        // A value no checkout could resolve either keeps the revision's own refusal.
        let dot: LocalRev = "v1.".parse().unwrap();
        let err = gitea_core::Error::from(dot.on_server().unwrap_err());
        assert!(!err.to_string().contains("checkout"), "{err}");
        let main: LocalRev = "main".parse().unwrap();
        assert_eq!(main.on_server().unwrap().as_str(), "main");
    }

    #[test]
    fn rev_arg_refuses_empty_whitespace_and_leading_dash() {
        for ok in ["main", "feat/x", "v1.2.0", "f36d1a7", "HEADS", "release@1"] {
            assert_eq!(ok.parse::<RevArg>().map(|r| r.to_string()).ok().as_deref(), Some(ok));
        }
        for bad in [
            "", " ", "a b", "-x", "--all", "a\tb", "a\u{1b}b", " main", ".b", "a.", ".", "HEAD",
            "@", "HEAD~2", "@^", "main~2", "v1^", "a..b", "x@{1}", ":src", "*",
        ] {
            let err = gitea_core::Error::from(bad.parse::<RevArg>().expect_err(bad));
            assert_eq!(err.exit_code(), 2, "{bad:?}");
        }
    }

    /// Bug this prevents: a branch `gea branch create` made (git accepts a no-break space and a
    /// C1 character in a ref name) that no other command could then name.
    #[test]
    fn rev_arg_accepts_every_ref_name_gea_can_create() {
        for name in ["a\u{a0}b", "a\u{85}b", "caf\u{e9}"] {
            assert!(name.parse::<crate::args::RefName>().is_ok(), "{name:?}");
            assert_eq!(name.parse::<RevArg>().map(|r| r.to_string()).ok().as_deref(), Some(name));
        }
    }
}
