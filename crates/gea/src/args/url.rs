//! Remote addresses: whether one carries a password, and the address a server-side import clones.
//!
//! Read by the WHATWG URL standard through [`TypedUrl`], as reqwest and Gitea's own Go client
//! read it, so whether an address carries a credential is the parser's answer rather than a
//! guess. An address another parser could read differently (an `@` a userinfo could end at) is
//! refused as ambiguous rather than read either way.

use std::fmt;
use std::str::FromStr;

use gitea_core::http::redact;
use gitea_core::types::TypedUrl;
use gitea_core::types::typed_url::AMBIGUOUS_USERINFO;

use super::Refusal;

/// The schemes Gitea's migration clones from. `file://` and local paths are an administrator's
/// feature that Gitea refuses for everyone else, and `ssh://` needs a key the server does not have.
const CLONE_SCHEMES: &[&str] = &["http", "https", "git"];

/// Where the administrator's imports [`CLONE_SCHEMES`] leaves out can still be made.
const SERVER_PATHS: &str =
    "a path on the server is an administrator's import, which gea raw repo migrate still sends";

/// The authority's userinfo, `@` excluded: up to its last `@`, since a password may hold one.
/// Asked only of an address [`TypedUrl`] read as having one.
fn userinfo(address: &str) -> Option<&str> {
    let after_scheme = address.split_once("://").map_or(address, |(_, rest)| rest);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    authority.rsplit_once('@').map(|(userinfo, _)| userinfo)
}

/// Whether a remote address carries a password (`https://u:p@host/..`).
///
/// `git@host:o/r` is SSH's own syntax and carries no secret, nor does `https://u@host/..`; a
/// colon in the userinfo the standard reads is what makes it a password. An `@` in the path
/// (`https://h/team/lib@v2.git`) is no userinfo. An address whose `@` another parser could read
/// as ending one is answered `true`: a warning that may be needless beats one that is missing.
pub fn embeds_password(address: &str) -> bool {
    let address = address.trim();
    match TypedUrl::parse(address) {
        Ok(typed) => typed.has_credentials() && userinfo(address).is_some_and(|u| u.contains(':')),
        Err(why) => why == AMBIGUOUS_USERINFO,
    }
}

/// An address for a server-side import: `http`, `https` or `git`, a host, and no credentials or
/// fragment in it.
///
/// Credentials are refused rather than warned about: Gitea stores the address it cloned from, so a
/// password in it is persisted on the server as well as in shell history, and `repo migrate` has
/// `--auth-user`/`--auth-token-file` to carry them instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloneUrl(String);

impl CloneUrl {
    /// The address as typed.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The last path segment without `.git`: the name a repository imported from here gets when
    /// none is given, when Gitea takes it ([`gitea_repo_name`]). `None` otherwise.
    pub fn repo_name(&self) -> Option<&str> {
        self.last_segment().filter(|name| gitea_repo_name(name))
    }

    /// The last path segment without `.git`, whatever it holds. `None` for an address with no
    /// path.
    pub fn last_segment(&self) -> Option<&str> {
        let (_, rest) = self.0.split_once("://")?;
        let path = rest.split_once('/').map(|(_, path)| path)?;
        let path = path.split('?').next().unwrap_or(path);
        let last = path.trim_end_matches('/').rsplit('/').next()?;
        let name = last.strip_suffix(".git").unwrap_or(last);
        (!name.is_empty()).then_some(name)
    }
}

impl FromStr for CloneUrl {
    type Err = Refusal;

    /// As `repo migrate` reads it: credentials belong in its `--auth-*` flags.
    fn from_str(s: &str) -> Result<Self, Refusal> {
        Self::parse_or(s, || {
            "the address carries credentials, which Gitea would store with it; drop them and \
             pass --auth-user or --auth-token-file instead"
                .to_owned()
        })
    }
}

impl CloneUrl {
    /// Parse `s`, answering an address with credentials in it with `credentials()`: each flag
    /// that takes an address points at its own way of giving them.
    pub fn parse_or(s: &str, credentials: impl FnOnce() -> String) -> Result<Self, Refusal> {
        let s = s.trim();
        let Some((scheme, _)) = s.split_once("://") else {
            return Err(Refusal::new(format!(
                "{s:?} is not an address Gitea can clone; write it as https://host/owner/name.git \
                 ({SERVER_PATHS})"
            )));
        };
        if !CLONE_SCHEMES.iter().any(|known| scheme.eq_ignore_ascii_case(known)) {
            return Err(Refusal::new(format!(
                "Gitea clones from http, https or git addresses, not {scheme}:// ({SERVER_PATHS})"
            )));
        }
        // Read as the clone reads it. A userinfo is refused; so is an `@` that a different
        // parser could read as ending one (`https://u:1234/5678@h`, `https://abc/def@h`), since
        // which part of it Gitea would store is then anyone's guess.
        let typed = match TypedUrl::parse(s) {
            Ok(typed) => typed,
            Err(why) if why == AMBIGUOUS_USERINFO => {
                return Err(Refusal::new(format!(
                    "{} is ambiguous: an `@` in it could end a userinfo, so it may carry a \
                     password; if the `@` belongs to the path, write it as %40",
                    redact::url(s)
                )));
            }
            Err(why) => {
                return Err(Refusal::new(format!(
                    "{} is not an address Gitea can clone: {why}",
                    redact::url(s)
                )));
            }
        };
        if typed.has_credentials() || carries_credential_query(s) {
            return Err(Refusal::new(credentials()));
        }
        if s.contains('#') {
            return Err(Refusal::new(format!(
                "{s:?} has a #fragment, which git does not clone; drop it"
            )));
        }
        Ok(Self(s.to_owned()))
    }
}

/// Whether Gitea takes `name` as a repository name: `[-.\w]+` (ASCII word characters, `-` and
/// `.`), and not `.` or `..`.
pub fn gitea_repo_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
}

/// Query parameter names that carry a credential besides [`redact::SENSITIVE_QUERY`] (the ones
/// every printed address is masked for), compared whole and ignoring case: the names other
/// forges and storage servers take a secret by.
const MORE_CREDENTIAL_KEYS: &[&str] =
    &["auth_token", "oauth_token", "password", "passwd", "secret", "key", "api_key", "apikey"];

/// Whether the query string names a credential (`?private_token=..`, `?access_token=..`,
/// `?password=..`): Gitea stores the whole address, query included.
fn carries_credential_query(address: &str) -> bool {
    let Some((_, query)) = address.split_once('?') else { return false };
    query.split(['&', '?']).any(|pair| {
        let key = pair.split_once('=').map_or(pair, |(key, _)| key);
        redact::is_sensitive_query(key)
            || MORE_CREDENTIAL_KEYS.iter().any(|known| key.eq_ignore_ascii_case(known))
    })
}

/// Printed with [`redact::without_credentials`], which reads the address as the parser does: an
/// accepted address has none to leave out, so it prints whole, its host and any `@` in its path
/// included, where the masking of an unread value would hide them.
impl fmt::Display for CloneUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&redact::without_credentials(&self.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a password typed into the address being accepted, then stored by
    /// Gitea beside the repository it cloned.
    #[test]
    fn clone_url_refuses_credentials_and_odd_schemes() {
        for bad in [
            "https://u:p@h/x",
            "https://u@h/x",
            "ftp://h/x",
            "file:///x",
            "ssh://git@h/x",
            "https://h/x#frag",
            "https://h/o/r.git?private_token=glpat-x",
            "https://h/o/r.git?ref=main&access_token=x",
            "https://h/o/r?Password=x",
            "https://h/o/r.git?refresh_token=x",
            "https://h/o/r?a=1?code_verifier=x",
            "https://u:p/x@h/o/r",
            // What another parser reads as a userinfo, the standard as a host and a path.
            "https://user:1234/5678@host/o/r.git",
            "https://abc/def@host/o/r.git",
            "https://h:port/o/r",
            "h/x",
            "https:///x",
        ] {
            assert!(bad.parse::<CloneUrl>().is_err(), "{bad} should be refused");
        }
        for good in [
            "https://h/o/r.git",
            "http://h:3000/o/r",
            "git://h/o/r",
            "HTTPS://h/o/r",
            "https://h/o/r?ref=main",
            "https://h/o/r?author=me&keyword=x",
            // An `@` after the authority is the path's: a tag-like name, not a userinfo.
            "https://h/team/lib@v2.git",
            "https://[::1]:3000/o/r",
        ] {
            assert_eq!(good.parse::<CloneUrl>().unwrap().as_str(), good);
        }
    }

    /// Bug this prevents: an address whose `@` one parser reads as ending a userinfo and another
    /// as part of a path accepted, so a secret reaches Gitea. Refused as ambiguous, asking for
    /// the `@` percent-encoded; an `@` past the path's first segment is the path's.
    #[test]
    fn an_at_a_parser_could_read_as_userinfo_is_refused_as_ambiguous() {
        for (address, ok) in [
            ("https://user:pass@host/o/r.git", false),
            ("https://user:1234/5678@host/o/r.git", false),
            ("https://abc/def@host/o/r.git", false),
            ("https://host/team/lib@v2.git", true),
        ] {
            let got = address.parse::<CloneUrl>();
            assert_eq!(got.is_ok(), ok, "{address}: {got:?}");
        }
        for ambiguous in ["https://user:1234/5678@host/o/r.git", "https://abc/def@host/o/r.git"] {
            let said = ambiguous.parse::<CloneUrl>().unwrap_err().to_string();
            assert!(said.contains("ambiguous") && said.contains("%40"), "{ambiguous}: {said}");
        }
    }

    /// The address as printed keeps its host, even with an `@` in its path, which the masking
    /// of an unread value would hide.
    #[test]
    fn an_accepted_address_prints_with_its_host() {
        let url: CloneUrl = "https://host/team/lib@v2.git".parse().unwrap();
        assert_eq!(url.to_string(), "https://host/team/lib@v2.git");
    }

    /// Bug this prevents: a default name Gitea refuses (`lib@v2`) sent, for a 422 to come back.
    #[test]
    fn a_name_gitea_would_refuse_is_not_offered_as_the_default() {
        let name = |s: &str| s.parse::<CloneUrl>().unwrap().repo_name().map(str::to_owned);
        assert_eq!(name("https://h/team/lib@v2.git"), None);
        assert_eq!(name("https://h/o/my-lib_2.0.git").as_deref(), Some("my-lib_2.0"));
        assert_eq!(name("https://h/o/..").as_deref(), None);
    }

    #[test]
    fn clone_url_names_the_repository() {
        let name = |s: &str| s.parse::<CloneUrl>().unwrap().repo_name().map(str::to_owned);
        assert_eq!(name("https://h/o/proj.git").as_deref(), Some("proj"));
        assert_eq!(name("https://h/o/proj/").as_deref(), Some("proj"));
        assert_eq!(name("https://h/o/proj?x=1").as_deref(), Some("proj"));
        assert_eq!(name("https://h"), None);
        assert_eq!(name("https://h/"), None);
    }

    #[test]
    fn a_password_in_the_address_is_found_and_plain_ssh_is_not() {
        assert!(embeds_password("https://me:hunter2@github.com/me/proj.git"));
        assert!(!embeds_password("git@codeberg.org:me/proj.git"));
        assert!(!embeds_password("https://me@github.com/me/proj.git"));
        assert!(!embeds_password("https://github.com/me/proj.git"));
        // A colon in the path is not a password, nor is an `@` there.
        assert!(!embeds_password("https://github.com/me/proj:x.git"));
        assert!(!embeds_password("https://h/team/lib:x@v2.git"));
    }
}
