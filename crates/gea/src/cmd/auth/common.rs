//! Shared plumbing for the setup surface (`auth`, `config`, `alias`, `completion`, `status`).
//!
//! It lives under `auth` because `auth login` is the command that forces the shape: every other
//! group may assume a configured host and reach for [`crate::runtime::Runtime`], while `auth
//! login` runs *before* a host exists and therefore has to assemble `Config`, `Hosts` and
//! `Credentials` by hand. Rather than have two ways to read the configuration directory, the
//! by-hand path is written once here and the rest of the setup surface uses it too.
//!
//! The general plumbing this once carried — the stderr note, the prompting gate, the
//! confirmation, the compiled `--json`/`--jq`/`--template` triad — now lives in
//! [`crate::cmd::support`]. What is left is the part that is genuinely about authentication.
//!
//! # The token never becomes a named `String`
//!
//! `secrecy` is deliberately not a dependency of this crate, so `SecretString` cannot be *named*
//! here. That is a feature: every place a plaintext token exists is a `&str` passed straight into
//! either an `Authorization` header or [`gitea_core::config::Credentials::store`], and there is
//! no local binding for a `grep` to find or a `Debug` to print.

use gitea_core::config::secrets::{CredentialStore, Token};
use gitea_core::config::{Config, Credentials, Env, HostEntry, HostKey, Hosts, StoredSigner};
use gitea_core::error::{Result, TokenSource};
use gitea_core::http::{Auth, Client, Connection, Credentials as HttpCredentials};
use gitea_core::oauth::StoredOauth;

/// The process environment as a `'static`, so [`Credentials`] can borrow it for the life of the
/// command. The same one [`crate::runtime`] reads, fallbacks included.
pub fn env() -> &'static dyn Env {
    &crate::env::PROCESS
}

/// `config.toml` plus `hosts.toml`, with `hosts.toml`'s load-time warnings already reported.
///
/// Deliberately *not* [`crate::runtime::Runtime`]: `Runtime::new` resolves a host and fails with
/// `no Gitea host is set up yet`, which is exactly the state `auth login` exists to leave.
pub struct Setup {
    pub config: Config,
    pub hosts: Hosts,
}

impl Setup {
    pub fn load() -> Result<Self> {
        #[cfg(test)]
        if crate::runtime::testing::active() {
            let (config, hosts) = crate::runtime::testing::config()?;
            return Ok(Self { config, hosts });
        }
        let config = Self::load_config()?;
        let mut hosts = Hosts::load_at(&config.hosts_path())?;
        for kind in hosts.take_warnings() {
            warn(&gitea_core::Error::new(kind));
        }
        Ok(Self { config, hosts })
    }

    /// `config.toml` alone, for a command that has no use for `hosts.toml`: one that does not
    /// load (not TOML, an instance saved twice) is then no reason for it to fail.
    pub fn load_config() -> Result<Config> {
        #[cfg(test)]
        if crate::runtime::testing::active() {
            return crate::runtime::testing::config().map(|(config, _)| config);
        }
        Config::load(env())
    }

    /// A fresh [`Credentials`] honouring the stored `credential_store` preference for `host`.
    pub fn credentials(&self, host: Option<&HostKey>) -> Credentials<'static> {
        Credentials::new(env())
            .with_preference(self.config.credential_store(host.map(HostKey::as_str)))
            .record_store(crate::session::withholding_log().is_none())
    }
}

/// [`crate::runtime::resolve_host`] for `--host`, saying whatever resolving it found worth a
/// warning (an environment token held back from a host it is not for), whether or not a host
/// was found: a "not configured" is often explained by it.
pub fn resolve_host(globals: &crate::global::GlobalOpts, setup: &mut Setup) -> Result<HostKey> {
    let key = crate::runtime::resolve_host(globals.host.as_deref(), &mut setup.hosts, env());
    for kind in setup.hosts.take_warnings() {
        warn(&gitea_core::Error::new(kind));
    }
    key
}

/// Whether `key` is an instance known only from the environment (a job's `GITEA_SERVER_URL`,
/// adopted for its token), with no login saved for it: what it has is the environment's token.
pub fn known_only_from_env(hosts: &Hosts, key: &HostKey) -> bool {
    hosts
        .get(key)
        .is_some_and(|e| e.origin == gitea_core::config::Origin::Env && e.logins.is_empty())
}

/// The host typed with `--host`, when it is `key`: the host the user's own environment token
/// follows (see `EnvStore::typed_host`).
pub fn typed_host(globals: &crate::global::GlobalOpts, key: &HostKey) -> Option<HostKey> {
    globals.host.is_some().then(|| key.clone())
}

/// Report a survivable problem on stderr, keeping the remedy the renderer attaches to it.
pub fn warn(warning: &gitea_core::Error) {
    crate::exit::warn(warning, crate::runtime::diagnostic_color());
}

// ------------------------------------------------------------------------------ token check

/// A client for one host and one candidate token.
///
/// `source` is threaded through so a 401 can name *where* the rejected token came from — the
/// whole difference between "your token was rejected" and "the token in your keyring under
/// `gea:me@git.example.org` was rejected".
pub fn client_for(
    entry: &HostEntry,
    token: &str,
    source: TokenSource,
    conn: &Connection,
) -> Result<Client> {
    crate::runtime::client_builder(&entry.url, HttpCredentials::new(Auth::token(token)), conn)
        .token_source(source)
        .build()
}

/// A client for a resolved [`Credential`], sending the scheme that credential actually is.
///
/// The bug this prevents: checking an OAuth session with `Authorization: token <jwt>`. Gitea
/// happens to accept that today because its parser tries a JWT parse first, so the mistake would
/// not show up until the day it stopped being true.
pub fn client_for_kind(
    entry: &HostEntry,
    credential: &Credential,
    source: TokenSource,
    conn: &Connection,
) -> Result<Client> {
    let auth = match credential {
        Credential::Pat(t) => Auth::token(t.expose()),
        Credential::Oauth(s) => Auth::bearer(s.expose_access()),
        Credential::Signed(s) => {
            // An encrypted key file asks for its passphrase where a prompt is allowed (status is
            // the serial phase); without one the row says so rather than guessing.
            let may_prompt = crate::cmd::support::may_prompt();
            Auth::Signed(s.signer(entry.name.as_str(), env(), || key_passphrase(may_prompt))?)
        }
    };
    crate::runtime::client_builder(&entry.url, HttpCredentials::new(auth), conn)
        .token_source(source)
        .build()
}

/// `GET /user`, which is the only honest test of a token.
///
/// Used by `login` to discover the login a token *actually* belongs to, and by `status` to answer
/// "does this still work?".
pub async fn whoami(client: &Client) -> Result<gitea_model::User> {
    gitea_client::ops::User::new(client).get_current().await
}

/// A resolved credential, whichever kind the store held.
///
/// Both `auth token` and `auth git-credential` read a credential and emit a secret, and both
/// must emit the *access token* for an OAuth session rather than the stored document — which
/// also carries the refresh token. Having one type with one `expose` is what keeps that from
/// being two independent chances to print the wrong thing.
pub enum Credential {
    Pat(Token),
    /// Boxed: `StoredOauth` is much the larger variant, and this is returned by value.
    Oauth(Box<StoredOauth>),
    /// The login signs its requests with an SSH key; there is no secret to hand out.
    Signed(StoredSigner),
}

impl Credential {
    /// Classify a stored value. A personal access token parses as neither document.
    pub fn new(token: Token) -> Self {
        if let Some(s) = StoredOauth::parse(token.expose()) {
            return Self::Oauth(Box::new(s));
        }
        match StoredSigner::parse(token.expose()) {
            Some(s) => Self::Signed(s),
            None => Self::Pat(token),
        }
    }

    /// The secret to send, which for an OAuth session is the access token and nothing else.
    /// `None` for a signing login: there is no secret to hand to git or to print.
    pub fn secret(&self) -> Option<&str> {
        match self {
            Self::Pat(t) => Some(t.expose()),
            Self::Oauth(s) => Some(s.expose_access()),
            Self::Signed(_) => None,
        }
    }

    pub fn session(&self) -> Option<&StoredOauth> {
        match self {
            Self::Oauth(s) => Some(s),
            Self::Pat(_) | Self::Signed(_) => None,
        }
    }

    /// The kind as `auth status` and `hosts.toml` name it.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Pat(_) => "pat",
            Self::Oauth(_) => "oauth2",
            Self::Signed(_) => SIGNED_KIND,
        }
    }
}

/// `Login.kind` (advisory) and `auth status`'s `kind` for a login that signs its requests.
pub const SIGNED_KIND: &str = "ssh-signature";

/// The way out for a signing login on `host` when something needs a token, `host` named as the
/// user would type it. A login holds one credential per account, so the token replaces the
/// signing login: said, so following the advice does not undo the signing unannounced.
pub fn token_instead(host: Option<&str>) -> String {
    let login = gitea_core::error::render::command("auth login --with-token", host, None);
    format!("log in with a token instead ({login}), which replaces the SSH-key login")
}

/// The passphrase for an encrypted SSH key, asked on a terminal; `None` when nobody can be.
pub fn key_passphrase(may_prompt: bool) -> Result<Option<secrecy::SecretString>> {
    if !may_prompt {
        return Ok(None);
    }
    crate::cmd::support::interact::secret_with_help(
        crate::cmd::support::interact::Needed::Value("the SSH key passphrase"),
        "SSH key passphrase:",
        Some("input is masked"),
    )
    .map(|s| Some(secrecy::SecretString::from(s)))
}

/// A human label for a credential store, as `auth status` and `auth login` print it.
///
/// The file store's mode is part of the label on purpose: a user who silently fell back to it
/// needs to know the token is on disk, and that it is not world-readable.
pub fn store_label(store: CredentialStore) -> &'static str {
    match store {
        CredentialStore::Keyring => "the operating system keyring",
        CredentialStore::File => "hosts.toml (mode 0600)",
        CredentialStore::Env => "an environment variable",
    }
}

/// Which store a [`TokenSource`] came out of.
///
/// `Credentials::store` returns the source rather than the store kind, and the source is the
/// authoritative answer to "where did it actually end up?" — the *cached* `credential_store` in
/// `hosts.toml` can lag behind a fallback that has just happened.
pub fn store_of(source: &TokenSource) -> CredentialStore {
    match source {
        TokenSource::Keyring { .. } => CredentialStore::Keyring,
        TokenSource::File { .. } => CredentialStore::File,
        // `Flag` cannot be a *stored* source; treat it as the environment, which is the other
        // read-only one. Reachable only if a future `TokenSource` variant is added.
        TokenSource::Env { .. } | TokenSource::Flag => CredentialStore::Env,
    }
}

/// Where a token was just put, as a full sentence fragment for `auth login`'s report.
///
/// Separate from [`store_label`] because the useful detail differs per store: for the keyring it is
/// the entry name (so `secret-tool` can find it), and for the file it is the path *and* the mode
/// (so a user who fell back knows the token is on disk and who can read it).
pub fn stored_in(source: &TokenSource) -> String {
    match source {
        TokenSource::Keyring { entry } => {
            format!("the operating system keyring, entry {entry}")
        }
        TokenSource::File { path } => format!("{} at mode 0600", path.display()),
        TokenSource::Env { var } => format!("${var}"),
        TokenSource::Flag => "a command-line flag".to_owned(),
    }
}

/// Where a token came from, as a short phrase. Never contains the token itself.
pub fn source_label(source: &TokenSource) -> String {
    match source {
        TokenSource::Keyring { entry } => format!("keyring entry {entry}"),
        TokenSource::File { path } => path.display().to_string(),
        TokenSource::Env { var } => format!("${var}"),
        TokenSource::Flag => "a command-line flag".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a store label that names the file but not its mode, so a user who fell
    /// back to the file store has no idea whether their token is world-readable.
    #[test]
    fn every_store_label_says_where_the_token_is() {
        assert!(store_label(CredentialStore::File).contains("0600"));
        assert!(store_label(CredentialStore::Keyring).contains("keyring"));
        assert!(store_label(CredentialStore::Env).contains("environment"));
    }

    /// The token must never appear in a source label; only the place that holds it.
    #[test]
    fn a_source_label_names_the_place_not_the_secret() {
        assert_eq!(
            source_label(&TokenSource::Env { var: "GITEA_TOKEN".to_owned() }),
            "$GITEA_TOKEN"
        );
        assert_eq!(
            source_label(&TokenSource::Keyring { entry: "gea:me@h".to_owned() }),
            "keyring entry gea:me@h"
        );
    }
}
