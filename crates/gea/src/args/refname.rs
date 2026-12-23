//! A branch or tag name, as git would accept it.

use std::fmt;
use std::str::FromStr;

use super::Refusal;

/// A branch or tag name as `git check-ref-format --branch` accepts it, checked at the command
/// line so a name git would refuse never reaches the server as an opaque 422.
///
/// Refused: empty; a leading `-` (it would read as a flag) or `/`; a trailing `/`, `.` or
/// `.lock`; `..`, `//`, `@{`, a lone `@`; a component starting with `.`; an ASCII space or
/// control character, or any of `~ ^ : ? * [ \`. Anything else git accepts is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RefName(String);

impl RefName {
    /// The name as typed.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for RefName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for RefName {
    type Err = Refusal;

    fn from_str(raw: &str) -> Result<Self, Refusal> {
        if let Some(refused) = Refusal::unquotable(raw, "a branch or tag name") {
            return Err(refused);
        }
        // git's rules alone: they refuse `:`, so no address is a name. A refusal is masked.
        match why_not(raw) {
            None => Ok(Self(raw.to_owned())),
            Some(why) => {
                Err(Refusal::new(format!("{raw:?} is not a valid branch or tag name: {why}")))
            }
        }
    }
}

/// A branch for `--base`: a [`RefName`], kept as the text the request sends.
pub fn branch(raw: &str) -> Result<String, Refusal> {
    raw.parse::<RefName>().map(|name| name.0)
}

/// A branch for `--head`: BRANCH, or OWNER:BRANCH or OWNER/REPO:BRANCH for a fork's, kept as
/// the text the request sends.
///
/// Split as Gitea splits it (`parseHead`): at the first `:`, the part before it an owner or an
/// owner/repo, each a name as Gitea spells one (ASCII letters, digits, `-`, `_` and `.`), and the
/// branch after it held to git's rules ([`RefName`]). An scp address (`git@host:o/r`) has no
/// owner there. Refused besides: a value written as a URL, one that surely holds a password
/// ([`gitea_core::types::carries_credentials`]: `ada:s3cret@forge.test/o/r`), and, as
/// ambiguous, one that reads as credentials, a host and an owner/name path however the host or
/// password is written ([`gitea_core::types::credentials_before_a_repository`]:
/// `ada:s3cret@gitea/o/r`, `ada:pa/ss@forge.test/o/r`, `alice:deps@scope/pkg/v2`), unless
/// written OWNER/REPO:BRANCH, which no address is. A value that cannot be told from a branch
/// (`alice:deps@v2/bump`, `alice:update@package.json`) is taken as written, and shown as typed
/// ([`gitea_core::types::echoed`]).
pub fn head_branch(raw: &str) -> Result<String, Refusal> {
    // An address no reading can make safe is not quoted at all.
    if gitea_core::types::holds_unreadable_url(raw) {
        return Err(Refusal::withholding(
            "that value is not a branch: it holds an address with an '@', which may hide a \
             password; --head takes BRANCH, OWNER:BRANCH or OWNER/REPO:BRANCH",
        ));
    }
    if gitea_core::types::written_as_address(raw) {
        return Err(Refusal::new(format!(
            "{} is an address, not a branch; --head takes BRANCH, OWNER:BRANCH or \
             OWNER/REPO:BRANCH",
            gitea_core::types::masked(raw)
        )));
    }
    // `USER:PASS@HOST/OWNER/NAME` read broadly, before the strict test, so that its refusal
    // names the way out: it is ambiguous with a fork's
    // branch, so it is refused with the OWNER/REPO:BRANCH form, which no address has (a user
    // name holds no `/`) and which is therefore taken. Gitea's API takes that form for a pull
    // request's head: `CreatePullRequest` reads `base..head` through `parseCompareInfo`, whose
    // `parseHead` (routers/common/compare.go) splits `owner/repo:branch`, from Gitea 1.26 on
    // (1.25's API split `owner:branch` only, and looked `owner/repo` up as an owner). The advice
    // names that version, since gea cannot know the server's while it reads its arguments.
    let owner_repo = raw.split_once(':').is_some_and(|(owner, _)| owner.contains('/'));
    if !owner_repo && gitea_core::types::credentials_before_a_repository(raw) {
        return Err(Refusal::new(format!(
            "{} is ambiguous: it reads as an address with a password in it; if it is a fork's \
             branch, name its repository too, as OWNER/REPO:BRANCH (Gitea 1.26 or newer)",
            gitea_core::types::masked(raw)
        )));
    }
    // What surely holds a password is not sent. Display masking decides none of it.
    if gitea_core::types::carries_credentials(raw) {
        return Err(Refusal::new(format!(
            "{} looks like an address with a password in it, not a branch; --head takes BRANCH, \
             OWNER:BRANCH or OWNER/REPO:BRANCH",
            gitea_core::types::masked(raw)
        )));
    }
    let Some((owner, name)) = raw.split_once(':') else { return branch(raw) };
    let name_ok = |n: &str| {
        !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let owner_ok = match owner.split_once('/') {
        Some((who, repo)) => name_ok(who) && name_ok(repo),
        None => name_ok(owner),
    };
    if !owner_ok {
        return Err(Refusal::new(format!(
            "{raw:?} is not a branch: --head takes BRANCH, OWNER:BRANCH or OWNER/REPO:BRANCH, \
             and {owner:?} is no owner"
        )));
    }
    // The branch after an OWNER/REPO: is held to a plain head's checks: an address there is
    // refused, and named masked.
    if gitea_core::types::holds_unreadable_url(name) {
        return Err(Refusal::withholding(
            "that value is not a branch: what follows the first `:` holds an address with an \
             '@', which may hide a password; --head takes BRANCH, OWNER:BRANCH or \
             OWNER/REPO:BRANCH",
        ));
    }
    if gitea_core::types::written_as_address(name)
        || gitea_core::types::carries_credentials(gitea_core::types::unwrapped(name))
    {
        return Err(Refusal::new(format!(
            "{} is not a branch: what follows the first `:` is an address; --head takes BRANCH, \
             OWNER:BRANCH or OWNER/REPO:BRANCH",
            gitea_core::types::masked(raw)
        )));
    }
    match why_not(name) {
        None => Ok(raw.to_owned()),
        // Named as typed, so it can be fixed; masked when the branch part looks like an address
        // at all, broadly, as a refusal's address is.
        Some(why) => {
            let looks_like_an_address =
                name.contains("://") || gitea_core::types::masked(name) != name;
            let shown = if looks_like_an_address {
                gitea_core::types::masked(raw)
            } else {
                gitea_core::types::echoed(raw)
            };
            Err(Refusal::echoing(format!(
                "{shown} is not a branch: the part after the first `:` is not a valid branch \
                 name: {why}"
            )))
        }
    }
}

/// What `git check-ref-format` would object to in `name`, if anything.
fn why_not(name: &str) -> Option<&'static str> {
    gitea_core::context::git::refname::branch_name_problem(name)
}

pub(super) use gitea_core::context::git::refname::not_in_a_ref;

#[cfg(test)]
mod tests {
    use super::*;

    /// The branch after OWNER/REPO: quoted in the punctuation a URL was pasted with is an
    /// address with an `@`, refused unquoted.
    #[test]
    fn a_wrapped_url_after_the_repository_is_refused_masked() {
        for raw in ["o/r:<https://a:s3cret@h.example/x>", "o/r:(//a:s3cret@h/x)"] {
            let e = head_branch(raw).unwrap_err().to_string();
            assert!(e.contains("holds an address") && !e.contains("s3cret"), "{raw}: {e}");
        }
    }

    /// `localhost` is a sure host: `--head ada:pw@localhost` is refused, naming the
    /// OWNER/REPO:BRANCH form, in which a fork's branch named `x@localhost` is taken.
    #[test]
    fn a_head_at_localhost_is_refused_with_the_form_that_names_such_a_branch() {
        let e = head_branch("ada:pw@localhost").unwrap_err().to_string();
        assert!(e.contains("OWNER/REPO:BRANCH") && !e.contains(":pw@"), "{e}");
        assert_eq!(head_branch("ada/fork:x@localhost").unwrap(), "ada/fork:x@localhost");
    }

    /// A `--head` that holds an address no reading can make safe is refused without quoting it.
    #[test]
    fn an_unreadable_head_is_refused_unquoted() {
        for raw in ["https://ada:my s3cret@forge.test/o/r", "https://ada:pa/ss@forge.test/o/r"] {
            let e = head_branch(raw).unwrap_err().to_string();
            assert!(e.starts_with("that value is not a branch: it holds an address"), "{e}");
            assert!(!e.contains("forge.test") && !e.contains("s3cret"), "{e}");
        }
    }

    /// `--base` is a ref name as git checks one, and git refuses `:`, so a `user:pass@…` value is
    /// no branch for that reason. `--head` is BRANCH, or OWNER:BRANCH or OWNER/REPO:BRANCH split
    /// at the first `:` as Gitea splits it, the branch held to the same rules; but a value that
    /// reads as an address with a password (`ada:s3cret@forge.test/o/r`) is refused, named
    /// masked, and one only as ambiguous as `alice:deps@scope/pkg/v2` is refused with the
    /// OWNER/REPO:BRANCH form that says it is a branch.
    #[test]
    fn ref_names_follow_git_and_head_splits_as_gitea_does() {
        let e = branch("ada:s3cret@forge.test/o/r").unwrap_err().to_string();
        assert!(e.contains("not a valid branch or tag name") && !e.contains("s3cret"), "{e}");
        assert_eq!(branch("fix@v2").unwrap(), "fix@v2");
        for ok in [
            "ada:bump-node@v20.x",
            "ada/widget-fork:feature",
            "a:b",
            "x@y",
            "feature/x",
            "alice:deps@v2/bump",
            "alice:deps/@types/node/v20",
            "alice:bump@1.2.3.4",
            "alice:update@package.json",
            "notify:team@example.com",
        ] {
            assert_eq!(head_branch(ok).unwrap(), ok);
        }
        // A value that surely holds a password is not sent, and never shown.
        // Ambiguous between a fork's branch and an address: the refusal names the form that is
        // not, and that form is taken.
        // OWNER/REPO: does not wave the branch through: an address after it is refused, and named
        // masked.
        for raw in ["o/r:https://ada:s3cret@forge.test/x", "o/r:ada:s3cret@forge.test/x/y~"] {
            let e = head_branch(raw).expect_err(raw).to_string();
            assert!(!e.contains("s3cret"), "{raw}: {e}");
        }
        // A fork's head that is no valid ref is named as typed, so it can be fixed.
        let e = head_branch("alice:deps@v2/bump~").unwrap_err().to_string();
        assert!(e.contains("alice:deps@v2/bump~"), "{e}");
        let e = head_branch("alice:deps@scope/pkg/v2").unwrap_err().to_string();
        assert!(e.contains("OWNER/REPO:BRANCH") && e.contains("ambiguous"), "{e}");
        // The way out names the Gitea that takes it: before 1.26 the API split OWNER:BRANCH only.
        assert!(e.contains("Gitea 1.26 or newer"), "{e}");
        assert_eq!(
            head_branch("alice/widgets:deps@scope/pkg/v2").unwrap(),
            "alice/widgets:deps@scope/pkg/v2"
        );
        for credential in [
            "ada:s3cret@forge.test/o/r",
            "ada:s3cret@forge.test:3000/o/r",
            "ada:s3cret@10.0.0.1/o/r",
            ":t0ken@forge.test/o/r",
            // A password holding `/`, and a one-word host before an owner/name path.
            "ada:pa/ss@forge.test/o/r",
            "ada:s3cret@gitea/o/r",
        ] {
            let e = head_branch(credential).expect_err(credential).to_string();
            let leaked = ["s3cret", "t0ken", "pa/ss"].iter().any(|p| e.contains(p));
            assert!(!leaked, "{credential}: {e}");
        }
        for bad in [
            "https://ada:s3cret@forge.test/o/r",
            "//ada:s3cret@forge.test/o/r",
            "git@forge.test:o/r.git",
            "a/b/c:x",
            "a/:x",
            ":x",
            "a:",
            "a:b:c",
            "a b:x",
        ] {
            let e = head_branch(bad).expect_err(bad).to_string();
            assert!(!e.contains("s3cret"), "{bad}: {e}");
        }
    }

    #[test]
    fn refname_follows_check_ref_format() {
        // A no-break space and a C1 character are bytes git accepts; only ASCII ones are refused.
        let ok = [
            "main",
            "feat/x",
            "release/1.2",
            "v1.2.0",
            "a-b_c",
            "ünïcode",
            "x.y",
            "a\u{a0}b",
            "a\u{85}b",
        ];
        for name in ok {
            assert_eq!(name.parse::<RefName>().map(|r| r.to_string()).ok().as_deref(), Some(name));
        }
        let bad = [
            "",
            "-x",
            "a..b",
            "a b",
            "x.lock",
            "x/",
            "/x",
            "@{u}",
            "@",
            "HEAD",
            "x.",
            "a//b",
            ".hidden",
            "a/.b",
            "a~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "feat[1]",
            "a\\b",
            "tab\tx",
            "a/b.lock/c",
            "del\u{7f}",
        ];
        for name in bad {
            let err = gitea_core::Error::from(name.parse::<RefName>().expect_err(name));
            assert_eq!(err.exit_code(), 2, "{name:?}");
        }
    }
}
