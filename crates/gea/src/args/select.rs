//! How a pull request is named on the command line.

use std::fmt;
use std::str::FromStr;

use gitea_core::types::InstanceUrl;
use gitea_core::types::ids::IssueIndex;

/// A pull request as the user named it: a number, a URL, or a branch.
///
/// Every `gea pr` positional takes one, and `gea ci` takes one inside its own target. A value
/// that is neither a number nor a pull request URL is a branch name, and whether that branch has
/// a pull request is the server's question. Parsing refuses two things: a value written as a
/// number that is none (`0`, `-3`, too large), and an address that names no pull request or
/// surely carries credentials (an issue's URL, `USER:PASS@HOST/…`). The text echoed back (a
/// hint, a "these disagree" refusal) is the value as typed, a URL's credentials masked
/// ([`gitea_core::types::echoed`]), so it can be pasted back; a branch is looked up as typed.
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
    /// `https://host/owner/name/pulls/42`, in the repository the URL names, on the instance it
    /// names, which [`InstanceUrl::on`] checks before the number can be read.
    Url(InstanceUrl<IssueIndex>),
    /// The pull request whose head is this branch.
    Branch(String),
}

impl PrSelector {
    /// What the selector names.
    pub fn named(&self) -> &PrRef {
        &self.named
    }

    /// The selector as it was typed, with the credentials of a URL masked.
    pub fn as_str(&self) -> &str {
        &self.typed
    }

    /// `https://host/owner/name/pulls/42`, in any of the shapes people paste: under a subpath
    /// install, with `/files` or `/commits` on the end, with a `?query` or a `#comment` anchor, or
    /// GitHub's `/pull/` out of habit.
    pub fn parse_url(raw: &str) -> Option<InstanceUrl<IssueIndex>> {
        InstanceUrl::parse(raw, &["pulls", "pull"], |rest| rest.split('/').next()?.parse().ok())
    }
}

impl FromStr for PrSelector {
    type Err = super::Refusal;

    /// A pull request URL first, then a number (`#` allowed), and anything else is a branch.
    /// Two things are refused rather than looked up as a branch: a value written as a number
    /// that is not one (`0`, `-3`, too large), with the number's own reason; and an address that
    /// names no pull request (an issue's URL, a repository's, `USER:PASS@HOST/…`), named masked.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // An address with an `@` after its `://`, a pull request URL's userinfo included, is
        // refused unquoted: what it hides cannot be told.
        if gitea_core::types::holds_unreadable_url(s) {
            return Err(super::Refusal::withholding(
                "that value is not a pull request: it holds an address with an '@', which may \
                 hide a password; pass its https://HOST/OWNER/NAME/pulls/N URL without one, its \
                 number, or its branch",
            ));
        }
        // Only the echo is masked; a branch is looked up as typed.
        let mut typed = gitea_core::types::echoed(s);
        // A URL quoted in the punctuation it was pasted with (`<https://…/pulls/42>`) is the URL
        // inside, and is kept without the punctuation.
        let inside = gitea_core::types::unwrapped(s);
        let named = if let Some(url) = Self::parse_url(s) {
            PrRef::Url(url)
        } else if let Some(url) = Self::parse_url(inside).filter(|_| inside != s.trim()) {
            typed = gitea_core::types::echoed(inside);
            PrRef::Url(url)
        } else if gitea_core::types::written_as_address(s)
            || gitea_core::types::surely_carries_credentials(gitea_core::types::unwrapped(s))
        {
            return Err(super::Refusal::new(format!(
                "{typed} is not a pull request: an address names one only as \
                 https://HOST/OWNER/NAME/pulls/N; pass that, its number, or its branch"
            )));
        } else if let Ok(index) = s.parse::<IssueIndex>() {
            PrRef::Number(index)
        } else if written_as_number(s) {
            let e = s.parse::<IssueIndex>().err().map(|e| e.to_string()).unwrap_or_default();
            return Err(super::Refusal::new(e));
        } else {
            // The name as typed, for the lookup; only its echo is masked.
            PrRef::Branch(s.to_owned())
        };
        Ok(Self { typed, named })
    }
}

/// Written as a number, to be read as one or refused with the number's own reason: all ASCII
/// digits after one `#`, `-` or `+` (`+3` is not how a number is written), or bare digits that
/// fit a number (`0` among them). Bare digits too long for a number are a branch's name (a
/// timestamp), and are looked up as one.
pub(crate) fn written_as_number(s: &str) -> bool {
    let t = s.trim();
    let all_digits = |d: &str| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit());
    match t.strip_prefix(['#', '-', '+']) {
        Some(digits) => all_digits(digits),
        // Bare digits are a number when they fit one (zero included, to be refused); too long
        // for one (a timestamp), they are a name.
        None => all_digits(t) && t.parse::<i64>().is_ok(),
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
    use gitea_core::config::HostKey;
    use gitea_core::types::RepoSlug;

    fn named(s: &str) -> PrRef {
        let sel = s.parse::<PrSelector>().expect("a selector");
        assert_eq!(sel.as_str(), s, "the selector keeps its text as typed");
        sel.named
    }

    /// Bug this prevents: a pull request URL quoted in the punctuation it was pasted with
    /// (`<https://…/pulls/42>`) refused with advice to pass exactly that URL. It is the URL
    /// inside, kept without the punctuation (and its password masked).
    #[test]
    fn a_wrapped_pull_request_url_is_the_url_inside() {
        for (raw, kept) in [
            ("<https://forge.test/o/r/pulls/42>", "https://forge.test/o/r/pulls/42"),
            ("(//forge.test/o/r/pulls/42),", "//forge.test/o/r/pulls/42"),
        ] {
            let sel = raw.parse::<PrSelector>().unwrap_or_else(|e| panic!("{raw}: {e}"));
            assert!(matches!(sel.named, PrRef::Url(_)), "{raw}: {sel:?}");
            assert_eq!(sel.as_str(), kept, "{raw}");
        }
    }

    /// Bug this prevents: `pr view 0`, `-3` or a number too large looked up as a branch of that
    /// name, which no one meant, rather than refused as the number it was written as.
    #[test]
    fn a_number_that_is_none_is_refused_not_taken_for_a_branch() {
        for s in ["0", "#0", "-3", "#99999999999999999999"] {
            assert!(s.parse::<PrSelector>().is_err(), "{s:?} was accepted");
        }
        let e = "0".parse::<PrSelector>().unwrap_err().to_string();
        assert!(e.contains("numbered from 1"), "{e}");
        assert_eq!(named("##3"), PrRef::Branch("##3".to_owned()));
        // Bare digits, `#N`, `-N` and `+N` read as numbers.
        assert!("+3".parse::<PrSelector>().is_err(), "+3 is written as a number");
        // Bare digits too long for a number are a branch's name, a timestamp say.
        assert_eq!(named("20261222093000123456"), PrRef::Branch("20261222093000123456".to_owned()));
        assert_eq!(named("fix-3"), PrRef::Branch("fix-3".to_owned()));
    }

    /// Bug this prevents: a selector echoed back with the password of an address written with
    /// no scheme, which a branch name may well be.
    #[test]
    fn a_selector_is_echoed_masked() {
        // A one-word host before OWNER/NAME may be a fork's branch: looked up as typed, echoed
        // masked.
        let sel = "alice:deps@scope/pkg/v2".parse::<PrSelector>().unwrap();
        assert_eq!(sel.named(), &PrRef::Branch("alice:deps@scope/pkg/v2".to_owned()));
        assert!(!sel.as_str().contains("alice:deps@"), "{}", sel.as_str());
        // A URL in punctuation is refused, never looked up with its password.
        assert!("<https://ada:s3cret@forge.test/o/r>".parse::<PrSelector>().is_err());
        assert!("ada:pw@localhost/o/r".parse::<PrSelector>().is_err());
        // A branch is echoed as typed, so a hint built from it pastes back; a URL's password
        // is masked.
        let sel = "alice:deps@v2/bump".parse::<PrSelector>().unwrap();
        assert_eq!(sel.as_str(), "alice:deps@v2/bump");
        // A URL with a userinfo is refused, unquoted.
        let e = "https://ada:s3cret@forge.test/o/r/pulls/3".parse::<PrSelector>().unwrap_err();
        assert!(!e.to_string().contains("s3cret") && !e.to_string().contains("forge.test"), "{e}");
        assert!("ada:s3cret@forge.test/o/r/@x".parse::<PrSelector>().is_err());
        // An address that names no pull request is no branch: refused, and named masked.
        for raw in [
            "https://ada:s3cret@forge.test/o/r/issues/5",
            "https://forge.test/o/r",
            "ada:s3cret@forge.test/o/r",
        ] {
            let e = raw.parse::<PrSelector>().unwrap_err().to_string();
            assert!(e.contains("not a pull request") && !e.contains("s3cret"), "{raw}: {e}");
        }
        let e = "0".parse::<PrSelector>().unwrap_err().to_string();
        assert_eq!(e.matches("numbered from 1").count(), 1, "{e}");
    }

    #[test]
    fn each_shape_parses_to_what_it_names() {
        assert_eq!(named("12"), PrRef::Number(IssueIndex::new(12)));
        assert_eq!(named("#12"), PrRef::Number(IssueIndex::new(12)));
        let url = |s: &str, host: &str| {
            let PrRef::Url(url) = named(s) else { panic!("{s} is a URL") };
            let url = url.on(&HostKey::parse(host).expect("a host")).expect("on its host");
            (url.slug, url.page)
        };
        let want = (RepoSlug::new("o", "r"), IssueIndex::new(12));
        assert_eq!(url("https://h/o/r/pulls/12?x#y", "h"), want);
        assert_eq!(url("https://h:3000/sub/o/r/pulls/12", "h:3000/sub"), want);
        assert_eq!(url("/o/r/pull/12", "h"), want);
        assert_eq!(named("feature/x"), PrRef::Branch("feature/x".to_owned()));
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
        let parsed = |raw: &str, host: &str| {
            let url =
                PrSelector::parse_url(raw).unwrap_or_else(|| panic!("{raw} is a pull request"));
            let url = url.on(&HostKey::parse(host).expect("a host")).expect("on its host");
            (url.slug.to_string(), url.page.get())
        };
        for raw in cases {
            let host =
                if raw.contains("/gitea/") { "example.org/gitea" } else { "git.example.org" };
            assert_eq!(parsed(raw, host), ("them/proj".to_owned(), 42), "{raw}");
        }
        // An owner `pull` with a repository `pulls`: the marker words are names here.
        assert_eq!(parsed("https://h/pull/pulls/pulls/3", "h"), ("pull/pulls".to_owned(), 3));
        assert_eq!(PrSelector::parse_url("them/proj"), None);
        assert_eq!(PrSelector::parse_url("https://git.example.org/them/proj"), None);
    }
}
