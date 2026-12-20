//! Remote addresses: whether one carries a password, and the address a server-side import clones.
//!
//! Parsed by hand rather than through a URL crate: `gea` does not depend on one, the shapes that
//! matter are few (`scheme://[userinfo@]host[:port]/path`), and the questions asked of them are
//! two — is there a credential in it, and is it something Gitea can clone.

use std::fmt;
use std::str::FromStr;

use gitea_core::http::redact;

use super::Refusal;

/// The schemes Gitea's migration clones from. `file://` and local paths are an administrator's
/// feature that Gitea refuses for everyone else, and `ssh://` needs a key the server does not have.
const CLONE_SCHEMES: &[&str] = &["http", "https", "git"];

/// Where the administrator's imports [`CLONE_SCHEMES`] leaves out can still be made.
const SERVER_PATHS: &str =
    "a path on the server is an administrator's import, which gea raw repo migrate still sends";

/// The part before the first `/`, `?` or `#` after the scheme: `[userinfo@]host[:port]`, as
/// git, curl and Go's `net/url` (which Gitea clones with) all read it.
fn authority(address: &str) -> &str {
    let after_scheme = address.split_once("://").map_or(address, |(_, rest)| rest);
    after_scheme.split(['/', '?', '#']).next().unwrap_or("")
}

/// The authority's userinfo, `@` excluded: up to its last `@`, since a password may hold one.
fn userinfo(address: &str) -> Option<&str> {
    authority(address).rsplit_once('@').map(|(userinfo, _)| userinfo)
}

/// Whether a remote address carries a password (`https://u:p@host/..`).
///
/// `git@host:o/r` is SSH's own syntax and carries no secret, nor does `https://u@host/..`; a
/// colon before the `@` is what makes it a password. Only the authority's `@` counts: one in the
/// path (`https://h/team/lib@v2.git`) is no parser's userinfo. (The masking of printed values,
/// [`redact`], masks such a path from the scheme to its `@` anyway: it reads nothing, so it
/// masks more than any parser would, never less.)
pub fn embeds_password(address: &str) -> bool {
    userinfo(address.trim()).is_some_and(|userinfo| userinfo.contains(':'))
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
    /// none is given. `None` for an address with no path.
    pub fn repo_name(&self) -> Option<&str> {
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
        let authority = authority(s);
        // The authority's userinfo, as the clone reads it; an `@` in the path is the path's.
        if userinfo(s).is_some() || carries_credential_query(s) {
            return Err(Refusal::new(credentials()));
        }
        let (host, port) = host_port(authority);
        if host.is_empty() {
            return Err(Refusal::new(format!("{s:?} names no host")));
        }
        // A port that is not a number is no address a clone can reach; it is also how a password
        // with a `/` in it would read (`https://u:p/x@h/..` is host `u`, port `p`).
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Refusal::new(format!(
                "{s:?} has a port that is not a number ({port:?}); if that is a password, drop it \
                 and pass it the way this command takes credentials"
            )));
        }
        if s.contains('#') {
            return Err(Refusal::new(format!(
                "{s:?} has a #fragment, which git does not clone; drop it"
            )));
        }
        Ok(Self(s.to_owned()))
    }
}

/// An authority's host and port (empty when it names none); an IPv6 host keeps its brackets.
fn host_port(authority: &str) -> (&str, &str) {
    let split = match authority.strip_prefix('[') {
        Some(rest) => rest.find(']').map(|end| end + 2),
        None => Some(0),
    };
    match split.and_then(|from| authority[from..].find(':').map(|at| from + at)) {
        Some(colon) => (&authority[..colon], &authority[colon + 1..]),
        None => (authority, ""),
    }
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

impl fmt::Display for CloneUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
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
