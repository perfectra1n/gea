//! `gea auth export --web` and `gea auth import --web` — moving a session between machines.
//!
//! # Why the remember token and not the session cookie
//!
//! The session lapses in about a day (`SESSION_LIFE_TIME`, 86400 by default). Exporting that
//! alone gives a CI job that works this afternoon and fails tomorrow — the worst failure shape,
//! because it looks like a regression in whatever changed most recently rather than an expiry.
//! The whole document goes, and the receiving machine mints its own sessions from the remember
//! token for the rest of its ~31 days.
//!
//! # Why only `--web`
//!
//! API tokens are deliberately not exportable. `GEA_TOKEN` with a scoped token created in the
//! web UI is already the better CI story, and an exported one would lose the `scopes` recorded
//! on the login — which is the only reason an `InsufficientScope` error can say what the token
//! actually has instead of `unknown`.
//!
//! # The two guards, and what they are protecting against
//!
//! This value authenticates the **whole account** for about a month and cannot be scoped the way
//! a token can. So export refuses a terminal unless forced — a full-account credential scrolling
//! into scrollback is how one ends up in a screen recording — and its warning goes to stderr,
//! never stdout, so `| gh secret set` stays a clean pipe.

use clap::Args as ClapArgs;
use gitea_core::config::{HostKey, Slot};
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_core::web::{WebCredential, session};

use crate::cmd::auth::common::{self, Setup, warn};
use crate::cmd::auth::web_password;
use crate::cmd::support::{self, Emit, usage};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
pub struct ExportArgs {
    /// Export the web session (the only kind that can be moved)
    #[arg(long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ImportArgs {
    /// Import a web session document, read from stdin
    #[arg(long)]
    pub web: bool,
}

pub fn export(globals: &GlobalOpts, args: &ExportArgs) -> Result<()> {
    require_web(args.web, "export")?;
    let mut setup = Setup::load()?;
    let (key, login) = resolve(&mut setup, globals)?;

    let mut creds = setup.credentials(Some(&key)).typed_host(common::typed_host(globals, &key));
    let found = creds.secret(&mut setup.hosts, &key, &login, Slot::Web)?;
    for kind in creds.take_warnings() {
        warn(&gitea_core::Error::new(kind));
    }
    let cred = found
        .as_ref()
        .and_then(|t| WebCredential::parse(t.expose()))
        .ok_or_else(|| Error::new(ErrorKind::WebSessionMissing { host: key.to_string() }))?;

    // A terminal is not a destination for this. `--force` is the flag that already means
    // "yes, really write that to my terminal" everywhere else in the tool.
    if goes_to_a_terminal(globals) && !globals.force {
        return Err(usage(format!(
            "refusing to print a web session to the terminal: it authenticates the whole {} \
             account until {}, and cannot be scoped. Pipe it (`| gh secret set GEA_WEB_SESSION`), \
             write it to a file with --output, or pass --force if you really want it on screen.",
            crate::output::table::defang_line(&cred.user),
            cred.remember_expires_at.strftime("%Y-%m-%d")
        )));
    }

    // stderr, so stdout stays a clean pipe.
    support::warn(&format!(
        "warning: this is a full-account credential for {} on {}, valid until {}. It cannot be \
         scoped like a token; prefer a dedicated account for CI.",
        crate::output::table::defang_line(&cred.user),
        key,
        cred.remember_expires_at.strftime("%Y-%m-%d")
    ));
    Emit::plain(globals).secret().credential(&cred.to_export_json()?)
}

/// Whether the export would land on a terminal: the stream it really reaches, stdout's or,
/// under a dry run's JSON report, stderr, or an `--output` that names one (`/dev/tty`, a
/// `/dev/pts/N`), which is a screen as much as stdout is.
fn goes_to_a_terminal(globals: &GlobalOpts) -> bool {
    crate::output::reaches_a_terminal(&crate::output::dest_for(globals.output.as_deref()))
}

pub fn import(globals: &GlobalOpts, args: &ImportArgs) -> Result<()> {
    require_web(args.web, "import")?;
    let mut setup = Setup::load()?;
    let (key, _) = resolve(&mut setup, globals)?;
    let url = setup.hosts.get(&key).map(|e| e.url.clone()).ok_or_else(|| {
        Error::new(ErrorKind::UnknownHost {
            given: key.to_string(),
            login_as: key.to_string(),
            known: setup.hosts.known(),
        })
    })?;

    let raw = crate::cmd::support::interact::piped_stdin(
        "pipe the session document in: `gea auth export --web | gea auth import --web` on the \
         same machine, or from a file with `< session.json`",
    )?;
    let cred = WebCredential::parse(raw.trim()).ok_or_else(|| {
        usage(
            "that does not look like a session document. Produce one with \
             `gea auth export --web` on a machine that is signed in.",
        )
    })?;

    // Verify before storing, the same contract login and import share: filing away a credential
    // that cannot mint a session moves the failure somewhere with less context.
    let conn = crate::runtime::connection(globals, &setup.config, setup.hosts.get(&key))?;
    let client = crate::runtime::web_client(&url, &conn)?;
    let cred = crate::runtime::block_on_value(session::renew(&client, cred))?;

    web_password::store(&mut setup, &key, &cred)?;
    Emit::plain(globals).line(&format!(
        "✓ web session for {} on {key} imported; it lapses on {}",
        crate::output::table::defang_line(&cred.user),
        cred.remember_expires_at.strftime("%Y-%m-%d")
    ))
}

/// `--web` is required rather than defaulted, so that a future second kind cannot silently
/// change what a bare `gea auth export` means in someone's script.
fn require_web(web: bool, verb: &str) -> Result<()> {
    if web {
        return Ok(());
    }
    Err(usage(format!(
        "say what to {verb}: `gea auth {verb} --web`. API tokens are not transferable this way; \
         use a scoped token in GEA_TOKEN for CI instead."
    )))
}

/// Host and login exactly as every other `auth` subcommand resolves them, so that
/// `--host`/`--login` mean here what they mean in `gea auth token`.
fn resolve(setup: &mut Setup, globals: &GlobalOpts) -> Result<(HostKey, String)> {
    let key = common::resolve_host(globals, setup)?;
    // An instance known only from the environment has no login a web session is filed under.
    let choice = globals.login_for(common::env(), &setup.hosts, &key);
    if let Some(note) = &choice.note {
        crate::cmd::support::warn(note);
    }
    let selected = choice.login;
    if selected.is_none() && common::known_only_from_env(&setup.hosts, &key) {
        return Err(usage(format!(
            "{key} is known only from the environment, with no login saved for it, so there is no \
             web session filed for it to read or write; log in to it with --with-password, or \
             set GEA_WEB_SESSION where the session is needed"
        )));
    }
    let login = setup.hosts.resolve_login(&key, selected.as_deref())?;
    Ok((key, login))
}

#[cfg(test)]
mod terminal_tests {
    use super::*;

    /// **Security.** Bug this prevents: `gea auth export --web --output /dev/tty` printing the
    /// session on the screen, the one place the command refuses to put it, because only stdout
    /// was checked. An `--output` that is a terminal counts as one; a file does not.
    #[cfg(unix)]
    #[test]
    fn an_output_that_is_a_terminal_counts_as_one() {
        let ptmx = std::path::PathBuf::from("/dev/ptmx");
        if !crate::output::tty::path_is_terminal(&ptmx) {
            return; // no pseudo-terminals here
        }
        let to_tty = GlobalOpts { output: Some(ptmx), ..GlobalOpts::default() };
        assert!(goes_to_a_terminal(&to_tty));
        let dir = tempfile::tempdir().unwrap();
        let to_file =
            GlobalOpts { output: Some(dir.path().join("session.json")), ..GlobalOpts::default() };
        assert!(!goes_to_a_terminal(&to_file));
        let null = GlobalOpts { output: Some("/dev/null".into()), ..GlobalOpts::default() };
        assert!(!goes_to_a_terminal(&null));
    }
}
