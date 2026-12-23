//! `gea auth login --web` — the browser half of logging in.
//!
//! # Shape
//!
//! Synchronous, except for two short async stretches. The listener has to be bound before the
//! authorize URL can be built (its port is in the redirect URI), and waiting for a browser is a
//! blocking wait with nothing to overlap it with, so the natural structure is:
//!
//! 1. bind, and invent the PKCE verifier and the state — synchronous;
//! 2. find the endpoints — async;
//! 3. open the browser and wait for the reply — synchronous;
//! 4. exchange the code, ask who we are, and store — async.
//!
//! # Secrecy
//!
//! `secrecy` is deliberately not a dependency of the `gea` crate (see `auth/common.rs`), so a
//! plaintext credential must never be bound to a named `String` here. The access token travels
//! from the token response, which holds it as a `SecretString`, straight into
//! `StoredOauth::to_json` and then into `Credentials::store`. Nothing in this file should ever
//! read `let access_token = ...`.

use std::io::Write;
use std::time::Duration;

use gitea_core::ErrorKind;
use gitea_core::config::{Grant, HostEntry, HostKey, Hosts};
use gitea_core::error::{Error, Result, TokenSource};
use gitea_core::http::{Auth, Client, Connection, Credentials as HttpCredentials};
use gitea_core::oauth::{self, AuthorizeParams, Endpoints, Pkce, StoredOauth};

use super::callback::{Callback, Params};
use super::common::{self, Setup};
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::defang_line;

/// Everything `login::run` has already worked out.
pub struct Ctx<'a> {
    pub globals: &'a GlobalOpts,
    pub key: HostKey,
    pub url: String,
    pub term: Term,
    pub interactive: bool,
    pub client_id: Option<String>,
    pub no_browser: bool,
    pub timeout: Duration,
    pub insecure_storage: bool,
    /// How to reach the instance; see [`crate::runtime::connection`].
    pub connection: Connection,
}

pub fn run(mut setup: Setup, ctx: Ctx<'_>) -> Result<()> {
    let client_id = client_id_for(&setup, &ctx);
    let entry = HostEntry::from_input(&ctx.url)?;
    let client = anonymous_client(&entry, &ctx.connection)?;

    // 1. Bind first: the port is part of the redirect URI, which is part of the authorize URL.
    let callback = Callback::bind(ctx.key.as_str())?;
    let pkce = Pkce::generate()?;
    let state = oauth::random_state()?;

    // 2. Endpoints. Never fails; falls back to Gitea's fixed paths.
    let endpoints: Endpoints = crate::runtime::block_on_value(Endpoints::discover(&client));

    let url = oauth::authorize_url(
        &endpoints,
        &AuthorizeParams {
            client_id: &client_id,
            redirect_uri: callback.redirect_uri(),
            state: &state,
            challenge: pkce.challenge(),
        },
    );

    // 3. The reply, however it gets here.
    let params = if ctx.no_browser {
        paste_back(&ctx, &url)?
    } else {
        open_and_wait(&setup, &ctx, &callback, &url)?
    };

    // The state is checked before the code is read, and a mismatch means the code is never sent
    // anywhere. Something other than our own browser reached the callback, and exchanging what
    // it handed us would file that session under this user's name.
    if params.state.as_deref() != Some(state.as_str()) {
        return Err(Error::new(ErrorKind::OauthStateMismatch { host: ctx.key.to_string() }));
    }
    if let Some(error) = params.error {
        return Err(Error::new(ErrorKind::OauthAuthorizationDenied {
            host: ctx.key.to_string(),
            error,
            description: params.error_description,
        }));
    }
    let Some(code) = params.code else {
        return Err(Error::new(ErrorKind::OauthAuthorizationDenied {
            host: ctx.key.to_string(),
            error: "no_code".to_owned(),
            description: Some("the reply carried neither a code nor an error".to_owned()),
        }));
    };

    // 4. Redeem it.
    crate::runtime::block_on(async move {
        let tokens = oauth::exchange_code(
            &client,
            &endpoints,
            &client_id,
            callback.redirect_uri(),
            &code,
            pkce.verifier(),
        )
        .await?;

        let stored = StoredOauth::from_response(
            &tokens,
            &client_id,
            &endpoints.token,
            jiff::Timestamp::now(),
        );

        // The same invariant the token login has: the session is filed under the account the
        // *server* says it belongs to, never under one the user asserted.
        let authed = crate::runtime::client_builder(
            &entry.url,
            HttpCredentials::new(Auth::Bearer(stored.access_token.clone())),
            &ctx.connection,
        )
        .token_source(TokenSource::Flag)
        .build()?;
        let me = common::whoami(&authed).await?;

        let mut creds = setup.credentials(Some(&ctx.key)).insecure_storage(ctx.insecure_storage);
        // This run's login before the store saves it: a save takes a login it does not know
        // for one another gea may have logged out meanwhile.
        setup.hosts.logged_in(&ctx.key, &me.login);
        let source = creds.store(
            &mut setup.hosts,
            &ctx.key,
            &me.login,
            &stored.to_json()?,
            Grant::OAUTH2,
        )?;

        setup.hosts.set_active(&ctx.key)?;
        setup.hosts.select_login(&ctx.key, &me.login)?;
        save_the_session(&mut setup.hosts, &ctx.key, &entry.token_settings_url())?;

        for kind in creds.take_warnings() {
            common::warn(&gitea_core::Error::new(kind));
        }

        let mut out = Emit::plain(ctx.globals);
        out.line(&format!("Logged in to {} as {}", ctx.key, defang_line(&me.login)))?;
        // raw on purpose: where gea stored the credential, a store gea chose
        out.line(&format!("OAuth session stored in {}", common::stored_in(&source)))
    })
}

/// `--client-id`, then the per-host or global preference, then Gitea's built-in application.
///
/// One function so the order exists in exactly one place.
fn client_id_for(setup: &Setup, ctx: &Ctx<'_>) -> String {
    ctx.client_id
        .clone()
        .or_else(|| setup.config.oauth_client_id(Some(ctx.key.as_str())))
        .unwrap_or_else(|| oauth::BUILTIN_CLIENT_ID.to_owned())
}

/// A client with no credential, for discovery and the exchange.
///
/// The exchange authenticates by the `client_id` in its body. Presenting a credential as well —
/// and during `auth login` it would be the one being replaced — invites the server to
/// authenticate the wrong one of the two.
fn anonymous_client(entry: &HostEntry, conn: &Connection) -> Result<Client> {
    crate::runtime::client_builder(&entry.url, HttpCredentials::default(), conn).build()
}

/// Open a browser and wait for it to come back to the loopback port.
fn open_and_wait(setup: &Setup, ctx: &Ctx<'_>, callback: &Callback, url: &str) -> Result<Params> {
    // The URL goes out first, and to stderr, whatever happens next. It is the one thing that
    // unblocks a user in every failure mode this function has.
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "Open this URL to authorize gea:\n\n  {url}\n");
    drop(err);

    let browser = setup.config.resolved_browser(Some(ctx.key.as_str()), &crate::env::PROCESS);
    if let Err(e) = support::open_url(&ctx.term, browser.as_deref(), url) {
        // Not fatal: the URL is already on screen, so a browser that will not start costs the
        // user a copy and paste rather than the login.
        support::note(&ctx.term, &format!("note: {e}"));
    }
    support::note(&ctx.term, "Waiting for the browser to come back...");
    callback.wait(ctx.key.as_str(), ctx.timeout)
}

/// Ask the user to paste the redirect URL back.
///
/// For the case the loopback listener cannot serve: the browser is on a different machine from
/// `gea`. Gitea redirects to `127.0.0.1` *there*, the browser shows a connection error, and
/// the URL bar holds everything we need.
fn paste_back(ctx: &Ctx<'_>, url: &str) -> Result<Params> {
    if !ctx.interactive {
        return Err(support::usage(
            "--no-browser needs a terminal to paste the reply back on; run without it, or use \
             `--with-token` instead",
        ));
    }

    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "Open this URL to authorize gea:\n\n  {url}\n");
    let _ = writeln!(
        err,
        "Your browser will then fail to reach 127.0.0.1, which is expected.\n\
         Copy the URL it ended up on and paste it here."
    );
    drop(err);

    let pasted = support::interact::ask_with_help(
        support::interact::Needed::Value("the redirect URL"),
        "Redirect URL:",
        None,
        Some("the whole URL, starting http://127.0.0.1:"),
    )?;

    // Same parser as the listener, so a pasted URL and a real request cannot disagree.
    super::callback::parse_request_target(pasted.trim()).ok_or_else(|| {
        support::usage("that URL carried no OAuth reply: it should contain `code=` or `error=`")
    })
}

/// Saves `hosts.toml` with the OAuth session just stored for `key`. The instance has granted the
/// session already, so a save that fails (refused, as when another gea saved a second host at
/// this one's address meanwhile) leaves it on the server, saved nowhere: said, with where it is
/// revoked (`settings_url`) and how to log in again once the cause is fixed.
fn save_the_session(hosts: &mut Hosts, key: &HostKey, settings_url: &str) -> Result<()> {
    hosts.save_if_dirty().map_err(|e| {
        e.with_hint(format!(
            "the instance granted gea an OAuth session, which is saved nowhere: revoke it under \
             Authorized OAuth2 Applications at {}, or log in again once this is fixed: \
             {}",
            gitea_core::http::redact::url(settings_url),
            gitea_core::error::render::command("auth login --web", Some(key.as_str()), None)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a web login whose save was refused (another gea saved a second host
    /// at this one's address meanwhile) leaving the OAuth grant the instance just gave gea on
    /// the server, saved nowhere and unmentioned. The error says so, where to revoke it, and how
    /// to log in again.
    #[test]
    fn a_refused_save_says_where_the_session_it_left_on_the_server_is_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let start = "[[hosts]]\nname = \"a.example\"\nurl = \"http://a.example\"\n\n\
                     [[hosts]]\nname = \"b.example\"\nurl = \"https://b.example\"\n";
        std::fs::write(&path, start).unwrap();
        let mut hosts = Hosts::load_at(&path).unwrap();
        std::fs::write(
            &path,
            start.replace("url = \"https://b.example\"", "url = \"https://a.example\""),
        )
        .unwrap();
        let a = HostKey::parse("a.example").unwrap();
        hosts.move_to_https("https://a.example").unwrap();
        hosts.add_login(&a, "ada", None, Vec::new(), None).unwrap();
        hosts.logged_in(&a, "ada");
        let settings = "https://a.example/user/settings/applications";
        let e = save_the_session(&mut hosts, &a, settings).unwrap_err();
        let hint = e.ctx.hint.as_deref().unwrap_or_default();
        assert!(hint.contains(settings), "{hint}");
        assert!(hint.contains("gea auth login --web --host a.example"), "{hint}");
    }
}
