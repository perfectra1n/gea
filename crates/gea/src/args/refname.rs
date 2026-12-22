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
        // An address is no name, and sent as one it carries whatever password it holds to the
        // server. Named masked, as every address gea shows is.
        if is_address(raw) {
            return Err(Refusal::new(format!(
                "{} is an address, not a branch or tag name; give the name itself",
                gitea_core::types::masked(raw)
            )));
        }
        match why_not(raw) {
            None => Ok(Self(raw.to_owned())),
            Some(why) => {
                Err(Refusal::new(format!("{raw:?} is not a valid branch or tag name: {why}")))
            }
        }
    }
}

/// Whether `raw` is an address of any shape gea knows: with a scheme, scheme-relative, or
/// `USER:PASS@HOST/…`.
pub fn is_address(raw: &str) -> bool {
    gitea_core::types::written_as_url(raw) || gitea_core::types::written_with_credentials(raw)
}

/// A branch for `--base`: a [`RefName`], kept as the text the request sends.
pub fn branch(raw: &str) -> Result<String, Refusal> {
    raw.parse::<RefName>().map(|name| name.0)
}

/// A branch for `--head`: a [`RefName`], or `owner:branch` for a fork's, kept as the text the
/// request sends.
///
/// The owner is a user or organization name, as Gitea spells one (ASCII letters, digits, `-`,
/// `_` and `.`): `git@host:owner/name`, an scp address, has an `@` there and is refused, named
/// masked, rather than sent with whatever it carries.
pub fn head_branch(raw: &str) -> Result<String, Refusal> {
    let Some((owner, name)) = raw.split_once(':') else { return branch(raw) };
    if is_address(raw) {
        return branch(raw);
    }
    let named = !owner.is_empty()
        && owner.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !named {
        return Err(Refusal::new(format!(
            "{} is not a branch: --head takes BRANCH, or OWNER:BRANCH for a fork's, and {:?} is \
             no owner",
            gitea_core::types::masked(raw),
            gitea_core::types::masked(owner)
        )));
    }
    name.parse::<RefName>().map(|_| raw.to_owned())
}

/// What `git check-ref-format` would object to in `name`, if anything.
fn why_not(name: &str) -> Option<&'static str> {
    const FORBIDDEN: &[char] = &['~', '^', ':', '?', '*', '[', '\\'];
    if name.is_empty() {
        return Some("it is empty");
    }
    if name == "@" {
        return Some("a lone '@' means HEAD");
    }
    if name == "HEAD" {
        return Some("HEAD names the checked-out commit, so a ref called HEAD is ambiguous");
    }
    if name.starts_with('-') {
        return Some("it starts with '-'");
    }
    if name.starts_with('/') || name.ends_with('/') {
        return Some("it starts or ends with '/'");
    }
    if name.ends_with('.') || name.ends_with(".lock") {
        return Some("it ends with '.' or '.lock'");
    }
    if name.contains("..") || name.contains("//") || name.contains("@{") {
        return Some("it contains '..', '//' or '@{'");
    }
    if name.split('/').any(|part| part.starts_with('.') || part.ends_with(".lock")) {
        return Some("a component starts with '.' or ends with '.lock'");
    }
    if name.chars().any(|c| not_in_a_ref(c) || FORBIDDEN.contains(&c)) {
        return Some("it contains a space, a control character, or one of ~ ^ : ? * [ \\");
    }
    None
}

/// Whether git refuses `c` anywhere in a ref name for being a space or a control character:
/// exactly git's set, ASCII space and ASCII control (DEL included). Other Unicode spaces and the
/// C1 range are bytes git accepts, so a ref holding them can exist and must stay nameable.
pub(super) fn not_in_a_ref(c: char) -> bool {
    c == ' ' || c.is_ascii_control()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `USER:PASS@HOST/…` with no scheme taken for a branch (by `--base`,
    /// or as `--head`'s OWNER:BRANCH) and sent, password and all.
    #[test]
    fn a_credentialed_address_is_no_branch() {
        for raw in ["ada:s3cret@forge.test/o/r", "ada:p@ss@forge.test/o/r", "u:s3cret@h.io:22/x"] {
            for refused in [branch(raw), head_branch(raw)] {
                let e = refused.expect_err(raw).to_string();
                assert!(!e.contains("s3cret") && !e.contains("p@ss"), "{e}");
            }
        }
        assert_eq!(branch("fix@v2").unwrap(), "fix@v2");
        assert_eq!(head_branch("ada:fix@v2").unwrap(), "ada:fix@v2");
        assert_eq!(head_branch("a:b").unwrap(), "a:b");
        assert_eq!(head_branch("x@y").unwrap(), "x@y");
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
