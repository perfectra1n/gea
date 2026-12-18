//! A repository on the command line.

use std::fmt;
use std::str::FromStr;

use gitea_client::Api;
use gitea_core::Result;
use gitea_core::config::HostKey;
use gitea_core::error::usage;
use gitea_core::types::{RepoRef, RepoSlug};

use super::Refusal;

/// A repository argument: `name`, `owner/name`, `host/owner/name`, or a URL, as typed.
///
/// Parsing checks only the shape. Which owner a bare `name` belongs to, and whether a named host
/// is the one the command talks to, are answered by [`RepoArg::complete`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoArg {
    typed: String,
    host: Option<String>,
    owner: Option<String>,
    name: String,
}

/// Whose repository a bare `name` is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultOwner<'a> {
    /// The authenticated user's, which costs a `GET /user`.
    Me,
    /// This organization's.
    Org(&'a str),
}

impl RepoArg {
    /// The host the argument named, if it named one.
    pub fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    /// The owner the argument named, if it named one.
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// The repository's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The repository this names, on `host`, the host the command talks to.
    ///
    /// A bare `name` belongs to `default`, and only [`DefaultOwner::Me`] costs a request. A host
    /// that is not the one the client is pointed at is a usage error rather than a silent request
    /// to the wrong instance: one client speaks to one host.
    pub async fn complete(
        &self,
        host: &HostKey,
        api: &Api,
        default: DefaultOwner<'_>,
    ) -> Result<RepoSlug> {
        if let Some(named) = &self.host
            && !named.eq_ignore_ascii_case(host.as_str())
        {
            return Err(usage(format!(
                "{} names host {named}, but this command is talking to {host}; add --host {named}",
                self.typed
            )));
        }
        let owner = match (&self.owner, default) {
            (Some(owner), _) => owner.clone(),
            (None, DefaultOwner::Org(org)) => org.to_owned(),
            (None, DefaultOwner::Me) => super::user::me(api).await?,
        };
        Ok(RepoSlug::new(owner, self.name.clone()))
    }
}

impl FromStr for RepoArg {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        match s.parse::<RepoRef>() {
            Ok(r) => Ok(Self {
                typed: s.to_owned(),
                host: r.host,
                owner: Some(r.slug.owner),
                name: r.slug.name,
            }),
            // No `/` at all: a bare repository name, whose owner `complete` supplies.
            Err(_) if !s.contains('/') && !s.trim().is_empty() => {
                Ok(Self { typed: s.to_owned(), host: None, owner: None, name: s.trim().to_owned() })
            }
            Err(e) => Err(Refusal::new(e.to_string())),
        }
    }
}

impl fmt::Display for RepoArg {
    /// The argument as typed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.typed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(s: &str) -> (Option<String>, Option<String>, String) {
        let r: RepoArg = s.parse().unwrap_or_else(|e| panic!("{s:?}: {e}"));
        (r.host, r.owner, r.name)
    }

    fn some(s: &str) -> Option<String> {
        Some(s.to_owned())
    }

    #[test]
    fn each_shape_parses() {
        assert_eq!(parts("gea"), (None, None, "gea".to_owned()));
        assert_eq!(parts(" gea "), (None, None, "gea".to_owned()));
        assert_eq!(parts("me/gea"), (None, some("me"), "gea".to_owned()));
        assert_eq!(parts("me/gea.git"), (None, some("me"), "gea".to_owned()));
        assert_eq!(parts("h.example/me/gea"), (some("h.example"), some("me"), "gea".to_owned()));
        assert_eq!(
            parts("https://h.example/me/gea.git"),
            (some("h.example"), some("me"), "gea".to_owned())
        );
    }

    async fn complete(arg: &str, default: DefaultOwner<'_>) -> Result<RepoSlug> {
        let arg: RepoArg = arg.parse().expect("a repository");
        let host = HostKey::parse("git.example.org").expect("a host");
        // No request is answered: a test that needed `GET /user` would fail.
        let api = crate::cmd::support::testing::api(std::sync::Arc::new(
            gitea_core::http::FakeTransport::new(),
        ));
        arg.complete(&host, &api, default).await
    }

    #[tokio::test]
    async fn a_bare_name_takes_the_default_owner_and_a_named_one_is_kept() {
        let org = DefaultOwner::Org("acme");
        assert_eq!(complete("anvil", org).await.unwrap(), RepoSlug::new("acme", "anvil"));
        assert_eq!(complete("them/anvil", org).await.unwrap(), RepoSlug::new("them", "anvil"));
        let here = complete("GIT.example.org/them/anvil", DefaultOwner::Me).await.unwrap();
        assert_eq!(here, RepoSlug::new("them", "anvil"));
    }

    /// Bug this prevents: a repository named on another instance quietly read as the same
    /// `owner/name` on this one.
    #[tokio::test]
    async fn another_host_is_refused() {
        let e = complete("other.example/them/anvil", DefaultOwner::Me).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("add --host other.example"), "{e}");
    }

    #[test]
    fn a_shape_that_names_no_repository_is_refused() {
        for bad in ["", "  ", "/", "me/"] {
            assert!(bad.parse::<RepoArg>().is_err(), "{bad:?} must be refused");
        }
    }
}
