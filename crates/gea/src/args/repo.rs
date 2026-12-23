//! A repository on the command line.

use std::fmt;
use std::str::FromStr;

use gitea_client::Api;
use gitea_core::Result;
use gitea_core::config::HostKey;
use gitea_core::http::redact;
use gitea_core::types::{RepoRef, RepoSlug, refuse_other_host, refuse_plain_http};

use super::Refusal;

/// A repository argument: `name`, `owner/name`, `host/owner/name`, or a URL, as typed.
///
/// Parsing checks only the shape. Which owner a bare `name` belongs to, and whether a named host
/// is the one the command talks to, are answered by [`RepoArg::complete`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoArg {
    /// The argument as typed, through [`redact::typed`]: the credentials never sit in the type.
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
    /// This owner's: an organization or a user, named without a request.
    Owner(&'a str),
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
        if let Some(named) = &self.host {
            refuse_other_host(&self.typed, named, host)?;
            refuse_plain_http(&self.typed, named, api.client().web_base())?;
        }
        let owner = match (&self.owner, default) {
            (Some(owner), _) => owner.clone(),
            (None, DefaultOwner::Owner(owner)) => owner.to_owned(),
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
                typed: redact::typed(s),
                host: r.host,
                owner: Some(r.slug.owner),
                name: r.slug.name,
            }),
            // No `/` at all: a bare repository name, whose owner `complete` supplies, without a
            // `.git` as owner/name drops it. Not one with an `@`, which no name has: that is
            // credentials, refused as `RepoRef` refuses them.
            Err(_) if !s.contains(['/', '@']) && !bare_name(s).is_empty() => Ok(Self {
                typed: redact::typed(s),
                host: None,
                owner: None,
                name: bare_name(s).to_owned(),
            }),
            Err(e) => Err(refused(s, &e)),
        }
    }
}

/// `-R`'s parser: a [`RepoRef`], refused in gea's words, its reason kept whatever the value
/// ([`refused`]).
pub fn repo_ref(s: &str) -> std::result::Result<RepoRef, Refusal> {
    s.parse().map_err(|e| refused(s, &e))
}

/// The refusal of `raw` that `RepoRef` refused with `e`: its reason, with the value quoted
/// masked, or withheld (unquoted) when it holds an address that may hide a password.
fn refused(raw: &str, e: &gitea_core::types::slug::ParseSlugError) -> Refusal {
    Refusal::quoting(raw, |shown| {
        format!(
            "{} is not a repository: {}",
            super::refusal::quoted(shown, redact::typed),
            e.reason
        )
    })
}

/// The repository a bare name names: trimmed, and without the `.git` a clone URL ends in.
fn bare_name(s: &str) -> &str {
    s.trim().trim_end_matches(".git")
}

impl fmt::Display for RepoArg {
    /// The argument as typed, with any credentials in it masked.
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

    /// Bug this prevents: a repository argument that may hide a password refused with the
    /// generic "does not take that value" at the clap boundary, so what a repository argument
    /// is written as was lost. The reason stands, the value left out and not quoted.
    #[test]
    fn a_refused_repository_that_may_hide_a_password_keeps_its_reason() {
        let raw = "https://u:s3cret@h/o";
        type Parser = fn(&str) -> std::result::Result<(), Refusal>;
        let parsers: [Parser; 2] = [|s| s.parse::<RepoArg>().map(drop), |s| repo_ref(s).map(drop)];
        for parser in parsers {
            let said = crate::args::refusal::said_at_clap(parser, raw);
            assert!(said.contains("expected owner/name or host/owner/name"), "{said}");
            assert!(said.starts_with(crate::args::refusal::WITHHELD), "{said}");
            assert!(!said.contains("s3cret"), "{said}");
        }
        // One that may be quoted still is, masked.
        let said = crate::args::refusal::said_at_clap(|s| repo_ref(s).map(drop), "a/b/c/d e");
        assert!(said.starts_with("\"a/b/c/d e\" is not a repository"), "{said}");
    }

    #[test]
    fn each_shape_parses() {
        assert_eq!(parts("gea"), (None, None, "gea".to_owned()));
        assert_eq!(parts(" gea "), (None, None, "gea".to_owned()));
        assert_eq!(parts("me/gea"), (None, some("me"), "gea".to_owned()));
        assert_eq!(parts("me/gea.git"), (None, some("me"), "gea".to_owned()));
        // A bare name loses `.git` as owner/name does: `templates.git` is the repository
        // `templates`, and `.git` alone names none.
        assert_eq!(parts("templates.git"), (None, None, "templates".to_owned()));
        assert_eq!(parts(" templates.git "), (None, None, "templates".to_owned()));
        assert!(".git".parse::<RepoArg>().is_err());
        assert_eq!(parts("h.example/me/gea"), (some("h.example"), some("me"), "gea".to_owned()));
        assert_eq!(
            parts("https://h.example/me/gea.git"),
            (some("https://h.example"), some("me"), "gea".to_owned())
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
        let org = DefaultOwner::Owner("acme");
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

    /// Bug this prevents: a repository argument written with `https://` acted on through a
    /// client that reaches its instance over plain http, sending the token in the clear.
    #[tokio::test]
    async fn an_https_repository_on_a_plain_http_client_is_refused() {
        let arg: RepoArg = "https://git.example.org/them/anvil".parse().unwrap();
        let host = HostKey::parse("git.example.org").expect("a host");
        let fake = std::sync::Arc::new(gitea_core::http::FakeTransport::new());
        let plain = gitea_client::Api::new(
            gitea_core::http::Client::builder(
                "http://git.example.org",
                gitea_core::http::Auth::None,
            )
            .transport(fake)
            .build()
            .unwrap(),
        );
        let e = arg.complete(&host, &plain, DefaultOwner::Me).await.unwrap_err();
        assert!(e.to_string().contains("over plain http"), "{e}");
        let ok: RepoArg = "http://git.example.org/them/anvil".parse().unwrap();
        assert!(ok.complete(&host, &plain, DefaultOwner::Me).await.is_ok());
    }

    /// Bug this prevents: the host of a subpath install, or one written with its default port,
    /// refused as "another host" because the raw text was compared with the normalised key.
    #[tokio::test]
    async fn a_subpath_install_and_a_default_port_name_the_host_they_are() {
        let host = HostKey::parse("example.org/gitea").expect("a host");
        let api = crate::cmd::support::testing::api(std::sync::Arc::new(
            gitea_core::http::FakeTransport::new(),
        ));
        for typed in [
            "https://example.org/gitea/o/r",
            "https://example.org:443/gitea/o/r",
            "https://user:tok@EXAMPLE.org:443/gitea/o/r.git/",
            "example.org/gitea/o/r",
        ] {
            let arg: RepoArg = typed.parse().expect("a repository");
            let slug = arg.complete(&host, &api, DefaultOwner::Me).await;
            assert_eq!(slug.expect(typed), RepoSlug::new("o", "r"), "{typed}");
        }
        for (typed, named) in [
            ("https://example.org/o/r", "example.org"),
            ("https://example.org/other/o/r", "example.org/other"),
            ("https://example.org:3000/gitea/o/r", "example.org:3000/gitea"),
        ] {
            let arg: RepoArg = typed.parse().expect("a repository");
            let e = arg.complete(&host, &api, DefaultOwner::Me).await.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{typed}");
            assert!(e.to_string().contains(&format!("add --host {named}")), "{typed}: {e}");
        }
    }

    #[test]
    fn a_shape_that_names_no_repository_is_refused() {
        for bad in ["", "  ", "/", "me/"] {
            assert!(bad.parse::<RepoArg>().is_err(), "{bad:?} must be refused");
        }
    }
}
