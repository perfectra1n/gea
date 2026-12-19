//! How a pull request is named on the command line.

use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;

use gitea_core::types::ids::IssueIndex;
use gitea_core::types::{RepoSlug, WebPath};

/// A pull request as the user named it: a number, a URL, or a branch.
///
/// Every `gea pr` positional takes one, and `gea ci` takes one inside its own target. Parsing
/// never fails: a value that is neither a number nor a pull request URL is a branch name, and
/// whether that branch has a pull request is the server's question. The text is kept as typed,
/// because the commands that echo a selector back (a hint, a "these disagree" refusal) must echo
/// what the user wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrSelector {
    typed: String,
    named: PrRef,
}

/// What a [`PrSelector`] names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrRef {
    /// `42` or `#42`, in the repository the command resolves to.
    Number(IssueIndex),
    /// `https://host/owner/name/pulls/42`, in the repository the URL names.
    Url {
        /// The instance the URL names (`host[:port][/subpath]`), which must be the one the
        /// command talks to; `None` for a path without scheme and host.
        site: Option<String>,
        /// The repository the URL names.
        slug: RepoSlug,
        /// The pull request's number.
        index: IssueIndex,
    },
    /// The pull request whose head is this branch.
    Branch(String),
}

impl PrSelector {
    /// What the selector names.
    pub fn named(&self) -> &PrRef {
        &self.named
    }

    /// The selector exactly as it was typed.
    pub fn as_str(&self) -> &str {
        &self.typed
    }

    /// `https://host/owner/name/pulls/42`, in any of the shapes people paste: under a subpath
    /// install, with `/files` or `/commits` on the end, with a `?query` or a `#comment` anchor, or
    /// GitHub's `/pull/` out of habit.
    pub fn parse_url(raw: &str) -> Option<WebPath<IssueIndex>> {
        RepoSlug::from_web_path(raw, &["pulls", "pull"], |rest| {
            rest.split('/').next()?.parse().ok()
        })
    }
}

impl FromStr for PrSelector {
    type Err = Infallible;

    /// A URL first, then a number (`#` allowed), and anything else is a branch.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let named = if let Some(url) = Self::parse_url(s) {
            PrRef::Url { site: url.site, slug: url.slug, index: url.page }
        } else if let Ok(index) = s.parse::<IssueIndex>() {
            PrRef::Number(index)
        } else {
            PrRef::Branch(s.to_owned())
        };
        Ok(Self { typed: s.to_owned(), named })
    }
}

impl fmt::Display for PrSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.typed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(s: &str) -> PrRef {
        let Ok(sel) = s.parse::<PrSelector>();
        assert_eq!(sel.as_str(), s, "the selector keeps its text as typed");
        sel.named
    }

    #[test]
    fn each_shape_parses_to_what_it_names() {
        assert_eq!(named("12"), PrRef::Number(IssueIndex::new(12)));
        assert_eq!(named("#12"), PrRef::Number(IssueIndex::new(12)));
        let url = |site: Option<&str>| PrRef::Url {
            site: site.map(str::to_owned),
            slug: RepoSlug::new("o", "r"),
            index: IssueIndex::new(12),
        };
        assert_eq!(named("https://h/o/r/pulls/12?x#y"), url(Some("h")));
        assert_eq!(named("https://h:3000/sub/o/r/pulls/12"), url(Some("h:3000/sub")));
        assert_eq!(named("/o/r/pull/12"), url(None));
        assert_eq!(named("feature/x"), PrRef::Branch("feature/x".to_owned()));
        // A URL that names no pull request is somebody's branch name, not an error.
        assert_eq!(named("https://h/o/r"), PrRef::Branch("https://h/o/r".to_owned()));
    }

    #[test]
    fn pull_request_urls_are_parsed_in_the_shapes_people_paste() {
        let cases = [
            "https://git.example.org/them/proj/pulls/42",
            "https://git.example.org/them/proj/pulls/42/files",
            // A subpath install: the prefix is not part of the slug.
            "https://example.org/gitea/them/proj/pulls/42",
            // GitHub's spelling, because somebody will paste it out of habit.
            "https://git.example.org/them/proj/pull/42",
            // Bug this prevents: a link to a comment, or with a query, read as no pull request
            // at all and then looked up as a branch.
            "https://git.example.org/them/proj/pulls/42#issuecomment-7",
            "https://git.example.org/them/proj/pulls/42?style=split",
            "https://git.example.org/them/proj/pulls/42/files?style=split#diff-1",
        ];
        for raw in cases {
            let url =
                PrSelector::parse_url(raw).unwrap_or_else(|| panic!("{raw} is a pull request"));
            assert_eq!(url.slug.to_string(), "them/proj", "{raw}");
            assert_eq!(url.page.get(), 42, "{raw}");
        }
        // An owner `pull` with a repository `pulls`: the marker words are names here.
        let url = PrSelector::parse_url("https://h/pull/pulls/pulls/3").expect("pull request 3");
        assert_eq!((url.slug.to_string().as_str(), url.page.get()), ("pull/pulls", 3));
        assert_eq!(PrSelector::parse_url("them/proj"), None);
        assert_eq!(PrSelector::parse_url("https://git.example.org/them/proj"), None);
    }
}
