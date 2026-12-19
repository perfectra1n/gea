//! `owner/name` repository slugs, and the optional `host/` prefix accepted by `-R`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::types::authority::{AMBIGUOUS_USERINFO, Authority, Form};

/// A repository reference: `owner/name`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RepoSlug {
    pub owner: String,
    pub name: String,
}

impl RepoSlug {
    pub fn new(owner: impl Into<String>, name: impl Into<String>) -> Self {
        Self { owner: owner.into(), name: name.into() }
    }

    /// Whether `other` names the same repository: Gitea compares owner and repository names
    /// ignoring case, so `Them/Proj` is `them/proj`.
    ///
    /// The derived `==` stays exact on purpose, since it is what map keys use; comparing two
    /// repositories as Gitea does is always this method.
    pub fn same_repo(&self, other: &RepoSlug) -> bool {
        same_name_ci(&self.owner, &other.owner) && same_name_ci(&self.name, &other.name)
    }

    /// Whether a server's `owner/name` `full_name` names this repository, compared as
    /// [`same_repo`](Self::same_repo) compares.
    pub fn is_full_name(&self, full_name: &str) -> bool {
        full_name.split_once('/').is_some_and(|(owner, name)| {
            same_name_ci(&self.owner, owner) && same_name_ci(&self.name, name)
        })
    }
}

/// Whether two names are one name, ignoring case: the one case rule `gea` compares every name
/// by (owners, repositories, logins, labels, milestones, teams, boards, jobs), as Gitea ignores
/// case in them.
///
/// Unicode-aware: both sides are lowercased with [`str::to_lowercase`], so `Ärger` is `ärger`.
/// Owner, repository and login names are ASCII on Gitea (letters, digits, `-`, `_`, `.`), where
/// this is plain ASCII case folding; a label or a board can be called anything, and a rule that
/// folded only ASCII would call `Ärger` and `ärger` two labels in one place and one in another.
/// `gea`'s name lookups (`support::resolve::pick`) apply exactly this rule.
pub fn same_name_ci(a: &str, b: &str) -> bool {
    a == b || a.to_lowercase() == b.to_lowercase()
}

impl fmt::Display for RepoSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseSlugError {
    pub input: String,
    pub reason: &'static str,
}

impl fmt::Display for ParseSlugError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not a repository: {}", self.input, self.reason)
    }
}

impl std::error::Error for ParseSlugError {}

impl FromStr for RepoSlug {
    type Err = ParseSlugError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim().trim_end_matches('/');
        let err = |reason| ParseSlugError { input: crate::http::redact::typed(s), reason };
        let (owner, name) = t.split_once('/').ok_or_else(|| err("expected owner/name"))?;
        if owner.is_empty() || name.is_empty() {
            return Err(err("owner and name must both be present"));
        }
        if name.contains('/') {
            return Err(err("expected exactly one '/'"));
        }
        Ok(Self::new(owner, name.trim_end_matches(".git")))
    }
}

/// What `-R/--repo` accepts: `owner/name`, `host/owner/name`, or a full URL.
///
/// Keeping the host optional here — rather than demanding it — is what lets `-R` work both
/// inside a clone (host comes from context) and outside one (host comes from config).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRef {
    pub host: Option<String>,
    pub slug: RepoSlug,
}

impl fmt::Display for RepoRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            Some(h) => write!(f, "{h}/{}", self.slug),
            None => fmt::Display::fmt(&self.slug, f),
        }
    }
}

impl FromStr for RepoRef {
    type Err = ParseSlugError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim();
        let err = |reason| ParseSlugError { input: crate::http::redact::typed(s), reason };

        // A full URL, or `host/owner/name`: the host is read past any credentials, which are
        // dropped and never retained, so they cannot leak into a log line or an error message.
        // Where the credentials end is the one reading every parser and redactor shares.
        let url = Authority::parse(t, Form::Url);
        let parts: Vec<&str> = t.trim_end_matches('/').split('/').collect();
        if url.is_none()
            && let [owner, name] = parts.as_slice()
        {
            return Ok(Self {
                host: None,
                slug: RepoSlug::new(*owner, name.trim_end_matches(".git")),
            });
        }
        let at = url.unwrap_or_else(|| Authority::any(t));
        if at.ambiguous {
            return Err(err(AMBIGUOUS_USERINFO));
        }
        let path: Vec<&str> = at.path().trim_end_matches('/').split('/').skip(1).collect();
        match path.as_slice() {
            // The last two segments are owner/name. Anything between the host and them is a
            // subpath install (Gitea's ROOT_URL may carry a path prefix) and is not part of the
            // slug.
            [.., owner, name] if !at.host.is_empty() && !owner.is_empty() => Ok(Self {
                host: Some(at.host.to_owned()),
                slug: RepoSlug::new(*owner, name.trim_end_matches(".git")),
            }),
            _ => Err(err("expected owner/name or host/owner/name")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_slug() {
        let r: RepoRef = "perf3ct/gea".parse().unwrap();
        assert_eq!(r.host, None);
        assert_eq!(r.slug.to_string(), "perf3ct/gea");
    }

    #[test]
    fn host_prefixed() {
        let r: RepoRef = "git.example.org/perf3ct/gea".parse().unwrap();
        assert_eq!(r.host.as_deref(), Some("git.example.org"));
        assert_eq!(r.slug.to_string(), "perf3ct/gea");
    }

    #[test]
    fn full_url_with_git_suffix() {
        let r: RepoRef = "https://git.example.org/perf3ct/gea.git".parse().unwrap();
        assert_eq!(r.host.as_deref(), Some("git.example.org"));
        assert_eq!(r.slug.name, "gea");
    }

    #[test]
    fn subpath_install() {
        // Gitea may be mounted under a path prefix; the prefix is not part of the slug.
        let r: RepoRef = "https://example.org/gitea/perf3ct/gea".parse().unwrap();
        assert_eq!(r.host.as_deref(), Some("example.org"));
        assert_eq!(r.slug.to_string(), "perf3ct/gea");
    }

    #[test]
    fn credentials_are_dropped() {
        let r: RepoRef = "https://user:secret@git.example.org/o/r".parse().unwrap();
        assert_eq!(r.host.as_deref(), Some("git.example.org"));
        assert!(!r.to_string().contains("secret"));
    }

    /// Bug this prevents: the userinfo of a URL read as ending at its first `@`, and that of a
    /// value written without a scheme not read at all, so `u:pass@h/o/r` kept `u:pass@h` for its
    /// host and printed it. Every shape drops the whole userinfo, and one whose userinfo cannot
    /// be told from its path is refused, masked.
    #[test]
    fn a_password_with_any_special_character_is_never_kept() {
        for typed in [
            "https://u:P@ssW0rdQ@git.example.org/o/r",
            "https://u:S3cr?tZq@git.example.org/o/r",
            "//u:Kx3v:Lm8Ty@git.example.org/o/r",
            "u:P@ssW0rdQ@git.example.org/o/r",
            "TOKEN@git.example.org/sub/o/r.git",
        ] {
            let r: RepoRef = typed.parse().unwrap_or_else(|e| panic!("{typed}: {e}"));
            assert_eq!(r.host.as_deref(), Some("git.example.org"), "{typed}");
            assert_eq!(r.slug.to_string(), "o/r", "{typed}");
        }
        for typed in ["https://u:Ab7k/Cd9Xy@git.example.org/o/r", "u:Ab7k/Cd9Xy@h/o/r"] {
            let e = typed.parse::<RepoRef>().expect_err(typed).to_string();
            assert!(!e.contains("Ab7k") && !e.contains("Cd9Xy"), "{e}");
            assert!(e.contains("%2F"), "{e}");
        }
    }

    #[test]
    fn same_repo_ignores_case_and_equality_does_not() {
        let a = RepoSlug::new("Them", "Proj");
        let b = RepoSlug::new("them", "proj");
        assert!(a.same_repo(&b));
        assert_ne!(a, b, "map keys stay exact");
        assert!(!b.same_repo(&RepoSlug::new("them", "proj2")));
        assert!(!b.same_repo(&RepoSlug::new("alice", "proj")));
    }

    /// Bug this prevents: two rules for "ignoring case", one ASCII-only, so a name with a
    /// non-ASCII capital matched in one command and not in another.
    #[test]
    fn names_compare_ignoring_case_beyond_ascii() {
        assert!(same_name_ci("Ärger", "ärger"));
        assert!(same_name_ci("ÄRGER", "ärger"));
        assert!(same_name_ci("Bug", "bug"));
        assert!(!same_name_ci("Ärger", "arger"));
        assert!(!same_name_ci("bug", "bugs"));
        assert!(RepoSlug::new("Them", "Proj").same_repo(&RepoSlug::new("them", "proj")));
    }

    #[test]
    fn full_names_compare_ignoring_case() {
        let slug = RepoSlug::new("them", "proj");
        assert!(slug.is_full_name("Them/Proj"));
        assert!(!slug.is_full_name("them/proj2"));
        assert!(!slug.is_full_name("them"));
        assert!(!slug.is_full_name(""));
    }

    #[test]
    fn rejects_bare_name() {
        assert!("gea".parse::<RepoRef>().is_err());
        assert!("perf3ct/".parse::<RepoSlug>().is_err());
    }
}
