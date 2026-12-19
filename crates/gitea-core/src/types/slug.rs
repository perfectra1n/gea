//! `owner/name` repository slugs, and the optional `host/` prefix accepted by `-R`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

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
        same_name(&self.owner, &other.owner) && same_name(&self.name, &other.name)
    }

    /// Whether a server's `owner/name` `full_name` names this repository, compared as
    /// [`same_repo`](Self::same_repo) compares.
    pub fn is_full_name(&self, full_name: &str) -> bool {
        full_name.split_once('/').is_some_and(|(owner, name)| {
            same_name(&self.owner, owner) && same_name(&self.name, name)
        })
    }

    /// The instance and repository a web page belongs to, and what `read` makes of the path
    /// after the page's marker segment.
    ///
    /// `url` is `https://host[/subpath]/owner/name/<marker>/<rest>` (or scheme-relative,
    /// `//host/…`), or the same path without scheme and host (`/owner/name/<marker>/<rest>`, which is what Gitea puts in an Actions
    /// commit status's `target_url`). A `?query` and a `#fragment` are not part of the path and
    /// are dropped. Each of `markers` is one or more path segments (`"pulls"`, `"actions/runs"`),
    /// and the two segments in front of a marker are the slug. `rest`, handed to `read`, has no
    /// leading `/` and is empty when nothing follows the marker.
    ///
    /// A marker's text can also be an owner's or a repository's name (`/pull/pulls/pulls/3` is
    /// pull request 3 of `pull/pulls`), so every occurrence is tried, earliest first, and the
    /// first whose `rest` `read` accepts wins.
    ///
    /// Parsed here rather than through [`RepoRef`] because the slug sits in front of more
    /// segments, which `RepoRef` would read as the repository's name.
    pub fn from_web_path<'a, T>(
        url: &'a str,
        markers: &[&str],
        mut read: impl FnMut(&'a str) -> Option<T>,
    ) -> Option<WebPath<T>> {
        let url = url.trim();
        // After a scheme, or a leading `//` (a scheme-relative URL), comes an authority.
        let after_scheme = url.split_once("://").map(|(_scheme, rest)| rest);
        let (authority, path) = match after_scheme.or_else(|| url.strip_prefix("//")) {
            Some(rest) => {
                let (authority, path) = rest.split_once('/')?;
                // Userinfo ends at the authority's last `@`, and is never kept.
                (Some(authority.rsplit_once('@').map_or(authority, |(_creds, a)| a)), path)
            }
            None => (None, url.strip_prefix('/')?),
        };
        let path = path.split(['?', '#']).next().unwrap_or_default();

        // Each non-empty segment with the byte offset just past its end, so `rest` can be
        // handed back as a slice of `url` rather than rebuilt.
        let mut segments: Vec<(&str, usize)> = Vec::new();
        let mut start = 0;
        for seg in path.split('/') {
            if !seg.is_empty() {
                segments.push((seg, start + seg.len()));
            }
            start += seg.len() + 1;
        }

        let marker_len = |at: usize| {
            markers.iter().find_map(|marker| {
                let parts: Vec<&str> = marker.split('/').collect();
                let here = segments.get(at..at + parts.len())?;
                here.iter().map(|(seg, _)| *seg).eq(parts.iter().copied()).then_some(parts.len())
            })
        };
        // An owner and a name in front of the marker, so the earliest candidate is the third.
        (2..segments.len()).find_map(|at| {
            let len = marker_len(at)?;
            let (owner, _) = segments.get(at - 2)?;
            let (name, _) = segments.get(at - 1)?;
            let (_, end) = segments.get(at + len - 1)?;
            let rest = path.get(*end..)?.trim_start_matches('/');
            let page = read(rest)?;
            let site = authority.map(|authority| {
                let prefix = segments[..at - 2].iter().map(|(seg, _)| *seg);
                std::iter::once(authority).chain(prefix).collect::<Vec<_>>().join("/")
            });
            Some(WebPath { site, slug: RepoSlug::new(*owner, *name), page })
        })
    }
}

/// What [`RepoSlug::from_web_path`] reads out of a web page's URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebPath<T> {
    /// `host[:port][/subpath]`: the instance, with a subpath install's prefix and without the
    /// scheme or any credentials. `None` for a path without scheme and host.
    pub site: Option<String>,
    /// The repository the page belongs to.
    pub slug: RepoSlug,
    /// What the caller's reader made of the path after the marker.
    pub page: T,
}

/// Whether two owner, repository or user names are the same name to Gitea, which ignores case.
pub fn same_name(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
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
        let err = |reason| ParseSlugError { input: s.to_owned(), reason };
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
        let err = |reason| ParseSlugError { input: s.to_owned(), reason };

        // A full URL: strip the scheme and any credentials, then treat the rest as
        // host/path. Credentials are dropped and never retained, so they cannot leak into
        // a log line or an error message.
        let rest = if let Some((_scheme, r)) = t.split_once("://") {
            r.split_once('@').map_or(r, |(_creds, after)| after)
        } else {
            t
        };

        let parts: Vec<&str> = rest.trim_end_matches('/').split('/').collect();
        match parts.as_slice() {
            [owner, name] => {
                Ok(Self { host: None, slug: RepoSlug::new(*owner, name.trim_end_matches(".git")) })
            }
            // 3+ segments: the first is the host, the last two are owner/name. Anything
            // between is a subpath install (Gitea's ROOT_URL may carry a path prefix)
            // and is not part of the slug.
            [host, .., owner, name] if !host.is_empty() => Ok(Self {
                host: Some((*host).to_owned()),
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

    #[test]
    fn same_repo_ignores_case_and_equality_does_not() {
        let a = RepoSlug::new("Them", "Proj");
        let b = RepoSlug::new("them", "proj");
        assert!(a.same_repo(&b));
        assert_ne!(a, b, "map keys stay exact");
        assert!(!b.same_repo(&RepoSlug::new("them", "proj2")));
        assert!(!b.same_repo(&RepoSlug::new("alice", "proj")));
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
    fn web_paths_name_their_repository_and_what_follows_the_marker() {
        let pulls = &["pulls", "pull"][..];
        let runs = &["actions/runs"][..];
        let parse = |url, markers| {
            RepoSlug::from_web_path(url, markers, Some).map(|w| (w.slug.to_string(), w.page))
        };
        let hit = |slug: &str, rest: &'static str| Some((slug.to_owned(), rest));
        assert_eq!(parse("https://h/o/r/pulls/42", pulls), hit("o/r", "42"));
        assert_eq!(parse("https://h/o/r/pull/42/files", pulls), hit("o/r", "42/files"));
        assert_eq!(parse("https://h/o/r/pulls/42?x=1#y", pulls), hit("o/r", "42"));
        assert_eq!(parse("https://h/o/r/pulls/42#issuecomment-9", pulls), hit("o/r", "42"));
        assert_eq!(parse("https://h/sub/o/r/pulls/42", pulls), hit("o/r", "42"));
        assert_eq!(parse("/o/r/actions/runs/6442/jobs/1", runs), hit("o/r", "6442/jobs/1"));
        assert_eq!(parse("https://h:3000/o/r/actions/runs/7/", runs), hit("o/r", "7/"));
        assert_eq!(parse("https://h/o/r/actions/runs", runs), hit("o/r", ""));
        assert_eq!(parse("https://h/o/r/actions/runs/7", pulls), None);
        // Path-only means a leading `/`; a bare `owner/name/…` is not a URL.
        assert_eq!(parse("o/r/actions/runs/7", runs), None);
        // The marker needs an owner and a name in front of it.
        assert_eq!(parse("https://h/r/pulls/42", pulls), None);
        assert_eq!(parse("https://h", pulls), None);
    }

    /// Bug this prevents: a marker word that is also an owner's or a repository's name read as
    /// the marker. `/pull/pulls/pulls/3` is pull request 3 of `pull/pulls`, and was no pull
    /// request at all; under a subpath, the first `pulls` after `/gitea/o` is the repository.
    #[test]
    fn a_marker_that_is_also_a_name_is_passed_over_for_a_later_one() {
        let pulls = &["pulls", "pull"][..];
        let number = |rest: &str| rest.split('/').next()?.parse::<u32>().ok();
        let parse =
            |url| RepoSlug::from_web_path(url, pulls, number).map(|w| (w.slug.to_string(), w.page));
        let hit = |slug: &str, n| Some((slug.to_owned(), n));
        assert_eq!(parse("https://h/pull/pulls/pulls/3"), hit("pull/pulls", 3));
        assert_eq!(parse("/pull/pulls/pulls/3"), hit("pull/pulls", 3));
        assert_eq!(parse("https://h/o/pulls/pulls/3/files"), hit("o/pulls", 3));
        assert_eq!(parse("https://h/gitea/o/pulls/pulls/3"), hit("o/pulls", 3));
        assert_eq!(parse("https://h/pulls/pull/pull/3"), hit("pulls/pull", 3));
        assert_eq!(parse("https://h/o/pulls/pulls"), None);
    }

    /// The instance a URL names is kept, subpath and port included, so a caller can tell a URL
    /// on another instance from one on its own.
    #[test]
    fn a_web_path_keeps_the_instance_it_names() {
        let site = |url| RepoSlug::from_web_path(url, &["pulls"], Some).and_then(|w| w.site);
        assert_eq!(site("https://h/o/r/pulls/1").as_deref(), Some("h"));
        assert_eq!(site("https://u:p@w@h:3000/sub/o/r/pulls/1").as_deref(), Some("h:3000/sub"));
        assert_eq!(site("/o/r/pulls/1"), None);
    }

    /// Bug this prevents: a scheme-relative URL (`//other/o/r/pulls/1`) read as a path whose
    /// first segment is ignored, so the instance it names went unseen and a command acted on the
    /// same-named repository of its own instance.
    #[test]
    fn a_scheme_relative_url_names_its_instance() {
        let web = |url| RepoSlug::from_web_path(url, &["pulls"], Some);
        let w = web("//other:3000/o/r/pulls/1").expect("a web path");
        assert_eq!(w.site.as_deref(), Some("other:3000"));
        assert_eq!((w.slug.to_string(), w.page), ("o/r".to_owned(), "1"));
        assert_eq!(web("//u@other/o/r/pulls/1").and_then(|w| w.site).as_deref(), Some("other"));
    }

    #[test]
    fn rejects_bare_name() {
        assert!("gea".parse::<RepoRef>().is_err());
        assert!("perf3ct/".parse::<RepoSlug>().is_err());
    }
}
