//! `gea auth login --with-password` — the sign-in that yields a web session.
//!
//! # Why a password at all, when everything else here takes a token
//!
//! Gitea's web routes accept no token. The only credential they take is a session cookie, and
//! the only way to get the first one is to sign in the way a browser does. This is the single
//! place in `gea` that handles a password, and it does not keep it: what is stored is the
//! *remember token* Gitea issues, which is revocable from the web UI and lapses on its own.
//!
//! # Secrecy
//!
//! `secrecy` is deliberately not a dependency of the `gea` crate — see `auth/common.rs` — so a
//! plaintext credential must never be bound to a named `String` here. The password travels from
//! the prompt (or stdin) straight into [`gitea_core::web::password`] and is dropped. Nothing
//! in this file should ever read `let password = ...`.

use gitea_core::config::{Grant, HostKey, Slot};
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_core::http::Connection;
use gitea_core::web::{LoginStep, WebClient, WebCredential, login, session};

use crate::cmd::auth::common::{Setup, warn};
use crate::cmd::support::usage;

pub struct Ctx<'a> {
    pub key: HostKey,
    pub url: String,
    pub interactive: bool,
    /// The global `--otp`, when the user supplied one up front.
    pub otp: Option<&'a str>,
    /// The global `--login`. Non-interactively this is the only way to name the account, which
    /// is the shape CI needs: `--login bot < password-file`.
    pub login: Option<&'a str>,
    /// How to reach the instance; see [`crate::runtime::connection`].
    pub connection: Connection,
    /// The global flags, for `--output`, which the confirmation is written to.
    pub globals: &'a crate::global::GlobalOpts,
}

pub fn run(mut setup: Setup, ctx: Ctx<'_>) -> Result<()> {
    let client = crate::runtime::web_client(&ctx.url, &ctx.connection)?;
    let user = ask_user(
        ctx.login,
        ctx.interactive,
        " In CI, prefer setting GEA_WEB_SESSION from a session exported with `gea auth export --web`.",
    )?;

    let cred = crate::runtime::block_on_value(sign_in(&client, &user, &ctx));
    let cred = cred?;

    // Verify before storing, the same contract `auth login` has for a token: a credential that
    // cannot actually mint a session is one that would fail later, somewhere else, with less
    // context than here.
    let cred = crate::runtime::block_on_value(session::renew(&client, cred))?;

    store(&mut setup, &ctx.key, &cred)?;

    let when = cred.remember_expires_at.strftime("%Y-%m-%d");
    let mut out = crate::cmd::support::Emit::plain(ctx.globals);
    out.line(&format!(
        "✓ web session for {} on {} stored; it lapses on {when}",
        crate::output::table::defang_line(&cred.user),
        ctx.key
    ))?;
    let renew = gitea_core::error::render::command(
        "auth login --with-password",
        Some(ctx.key.as_str()),
        None,
    );
    out.line(&format!("  renew it with `{renew}`"))
}

/// The two legs of a sign-in, with the second only when Gitea asks for it.
async fn sign_in(client: &WebClient, user: &str, ctx: &Ctx<'_>) -> Result<WebCredential> {
    let now = jiff::Timestamp::now();
    // The password is read inline and moved straight in; see the module comment on secrecy.
    // Passed as an unnamed temporary: the module comment's rule is that no plaintext
    // credential is ever bound to a named `String` in this crate.
    let step = login::password(client, user, read_password(ctx)?.as_str(), now).await?;

    match step {
        LoginStep::Done(cred) => Ok(*cred),
        LoginStep::TotpRequired { state } => {
            let code = match ctx.otp {
                Some(c) => c.to_owned(),
                None if ctx.interactive => crate::cmd::support::interact::ask(
                    crate::cmd::support::interact::Needed::Flag("--otp"),
                    "Two-factor code:",
                    None,
                )?,
                None => {
                    return Err(usage(
                        "this account needs a two-factor code: pass it with --otp <CODE>"
                            .to_owned(),
                    ));
                }
            };
            match login::totp(client, user, code.trim(), &state, now).await? {
                LoginStep::Done(cred) => Ok(*cred),
                // `totp` already turns a second prompt into a failure; this arm cannot be
                // reached, and an error beats an `unreachable!`.
                LoginStep::TotpRequired { .. } => Err(Error::new(ErrorKind::WebLoginFailed {
                    host: ctx.key.to_string(),
                    reason: Some("the two-factor code was not accepted".to_owned()),
                })),
            }
        }
    }
}

/// The account to sign in as: `--login`, else a prompt, else a usage error naming `--login`, with
/// `ci_hint` appended (what a CI job should do instead).
pub(crate) fn ask_user(login: Option<&str>, interactive: bool, ci_hint: &str) -> Result<String> {
    if let Some(named) = login {
        return Ok(named.to_owned());
    }
    if !interactive {
        return Err(usage(format!(
            "no username to sign in as: pass --login <USER>, or run this on a terminal.{ci_hint}"
        )));
    }
    crate::cmd::support::interact::ask(
        crate::cmd::support::interact::Needed::Flag("--login"),
        "Username:",
        None,
    )
    .map(|s| s.trim().to_owned())
}

/// Hidden on a terminal, a line from stdin otherwise, so CI can pipe one in.
///
/// Signing in sends the password for real (the leaves that do it refuse a dry run as a whole), so
/// it is read even in a dry run ([`InDryRun::Read`](crate::cmd::support::interact::InDryRun::Read)) rather than masked.
fn read_password(ctx: &Ctx<'_>) -> Result<String> {
    use crate::cmd::support::interact::{Ask, InDryRun, Needed, SecretAsk, read_secret};
    read_secret(
        None,
        &SecretAsk {
            may_prompt: ctx.interactive,
            needed: Needed::Value("the password"),
            prompt: "Password:",
            missing: "no password: pipe one in, or run this on a terminal",
            piped: crate::cmd::support::Shape::FirstLine,
            ask: Ask::Once,
            in_dry_run: InDryRun::Read,
        },
    )
}

pub(crate) fn store(setup: &mut Setup, key: &HostKey, cred: &WebCredential) -> Result<()> {
    let mut creds = gitea_core::config::Credentials::new(crate::cmd::auth::common::env())
        .with_preference(setup.config.credential_store(Some(key.as_str())));
    let doc = cred.to_json()?;
    // A sign-in, by password or an import: this run's login, kept by every save in it.
    creds.store_in(
        &mut setup.hosts,
        key,
        &cred.user,
        Slot::Web,
        &doc,
        Grant::default(),
        gitea_core::config::Storing::Login,
    )?;
    for kind in creds.take_warnings() {
        warn(&gitea_core::Error::new(kind));
    }
    setup.hosts.save_if_dirty()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a web sign-in (`auth login --web-password`, `auth import --web`) for a
    /// login another gea logged out meanwhile, stored but then dropped by the save as a change
    /// to a login that is gone. Stored as a login, the save knows it is this run's.
    #[test]
    fn a_web_sign_in_racing_a_logout_keeps_the_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let text = "active = \"h.example\"\n\n[[hosts]]\nname = \"h.example\"\n\
                    url = \"https://h.example\"\nactive_login = \"ada\"\n\
                    credential_store = \"file\"\n\n[[hosts.logins]]\nuser = \"ada\"\n\
                    token = \"t\"\n";
        std::fs::write(&path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(dir.path().join("config.toml"), "credential_store = \"file\"\n").unwrap();
        let mut setup = Setup {
            config: gitea_core::config::Config::load_from_dir(dir.path()).unwrap(),
            hosts: gitea_core::config::Hosts::load_at(&path).unwrap(),
        };
        let key = HostKey::parse("h.example").unwrap();
        // Another gea logs ada out meanwhile.
        let mut other = gitea_core::config::Hosts::load_at(&path).unwrap();
        other.remove_login(&key, "ada").unwrap();
        other.remove_host(&key);
        other.save().unwrap();
        let cred = WebCredential::new("ada", "remember".into(), jiff::Timestamp::now());
        store(&mut setup, &key, &cred).unwrap();
        let saved = gitea_core::config::Hosts::load_at(&path).unwrap();
        assert!(
            saved.get(&key).and_then(|e| e.login("ada")).is_some(),
            "{:?}",
            std::fs::read_to_string(&path)
        );
    }

    /// Bug this prevents: a web sign-in writing its login back whole over the API token another
    /// gea refreshed meanwhile, so the refreshed token was lost and the old one, which the server
    /// had let go, left in its place: logged out. Only what this run changed is written.
    #[test]
    fn a_web_sign_in_keeps_a_token_refreshed_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let text = |token: &str| {
            format!(
                "active = \"h.example\"\n\n[[hosts]]\nname = \"h.example\"\n\
                 url = \"https://h.example\"\nactive_login = \"ada\"\n\
                 credential_store = \"file\"\n\n[[hosts.logins]]\nuser = \"ada\"\n\
                 token = \"{token}\"\n"
            )
        };
        std::fs::write(&path, text("old")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        std::fs::write(dir.path().join("config.toml"), "credential_store = \"file\"\n").unwrap();
        let mut setup = Setup {
            config: gitea_core::config::Config::load_from_dir(dir.path()).unwrap(),
            hosts: gitea_core::config::Hosts::load_at(&path).unwrap(),
        };
        let key = HostKey::parse("h.example").unwrap();
        // Another gea refreshes ada's token meanwhile.
        std::fs::write(&path, text("refreshed")).unwrap();
        let cred = WebCredential::new("ada", "remember".into(), jiff::Timestamp::now());
        store(&mut setup, &key, &cred).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("refreshed") && !saved.contains("\"old\""), "{saved}");
        assert!(saved.contains("web_session"), "{saved}");
    }
}
