//! `gea auth token` — the deliberate, single exit through which a token becomes plaintext.
//!
//! `auth status` will not print a token under any flag. This command will, because a script
//! genuinely needs one (`curl -H "Authorization: token $(gea auth token)"`, a `docker login`,
//! a `git` remote helper). Concentrating that into one obviously-named command is the point: it
//! makes "where can a token leak from?" answerable, and it lets *this* command warn when the
//! destination is a terminal, where the secret lands in scrollback and in any recording.

use clap::Args as ClapArgs;
use gitea_core::error::{Error, ErrorKind, Result};

use super::common::{self, Setup};
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;
use crate::output::Term;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {}

const LONG_HELP: &str = "\
Print the token for a host. Treat this output as a secret.

On a terminal, a warning is printed first because the token may remain in scrollback
or recordings. Piped output has no trailing newline.

  curl -H \"Authorization: token $(gea auth token --host git.example.org)\" ...";

pub fn run(globals: &GlobalOpts, _args: &Args) -> Result<()> {
    let mut setup = Setup::load()?;
    let key = common::resolve_host(globals, &mut setup)?;
    let typed = common::typed_host(globals, &key);
    let choice = globals.login_for(common::env(), &setup.hosts, &key);
    if let Some(note) = &choice.note {
        crate::cmd::support::warn(note);
    }
    let selected = choice.login;
    let token = if selected.is_none() && common::known_only_from_env(&setup.hosts, &key) {
        // An instance known only from the environment has no login to look up: its token is the
        // environment's, as every other command sends it.
        let store = gitea_core::config::secrets::EnvStore::new(common::env()).typed_host(typed);
        let token = gitea_core::config::secrets::CredStore::get(
            &store,
            &key,
            "",
            gitea_core::config::Slot::Api,
            &setup.hosts,
        )?;
        for kind in store.take_warnings() {
            common::warn(&gitea_core::Error::new(kind));
        }
        token
    } else {
        let login = setup.hosts.resolve_login(&key, selected.as_deref())?;
        let mut creds = setup.credentials(Some(&key)).typed_host(typed);
        let token = creds.token(&mut setup.hosts, &key, &login)?;
        for kind in creds.take_warnings() {
            common::warn(&gitea_core::Error::new(kind));
        }
        token
    };
    if let Err(e) = crate::runtime::save_bookkeeping(&mut setup.hosts) {
        common::warn(&e);
    }

    let Some(token) = token else {
        return Err(Error::new(ErrorKind::NotAuthenticated { host: key.to_string() }));
    };

    // The bug this prevents: printing the stored value verbatim. For an OAuth session that
    // value is a document containing *both* tokens, and the refresh token is the one that must
    // never leave this machine — it is the session, where the access token is an hour of it.
    let credential = common::Credential::new(token);
    let Some(secret) = credential.secret() else {
        return Err(support::usage(format!(
            "the login on {key} signs requests with an SSH key; it has no token to print. For a \
             tool that needs one, {}",
            common::token_instead(Some(key.as_str()))
        )));
    };

    let term = Term::detect();
    let out = Emit::plain(globals).secret().bind(&term);
    if let Some(warning) = scrollback_warning(&out) {
        support::note(&term, warning);
    }
    if credential.session().is_some() {
        support::note(
            &term,
            "note: this is an OAuth access token and expires within the hour; for a script or \
             a CI job, create a token in the web UI instead",
        );
    }

    print(out, secret)
}

/// The warning for a token about to land on a terminal, or `None` when `out` is a pipe or
/// `--output`'s file: there it is in no scrollback, and saying so would be false.
fn scrollback_warning(out: &Emit) -> Option<&'static str> {
    out.term().tty.then_some(
        "warning: this token is now in your terminal's scrollback; `gea auth token | pbcopy` \
         or a pipe keeps it out of your history",
    )
}

/// The token, with a newline for a human and none for a pipe or a file. `$(gea auth token)`
/// strips a trailing newline anyway, but `read -r -N` and a `curl --config -` do not, and a stray
/// byte in an `Authorization` header is a 401 nobody can explain.
/// Whether it is a human is [`Emit::term`]'s answer: the terminal, or a pipe for `--output`'s
/// file.
fn print(mut out: Emit, token: &str) -> Result<()> {
    out.credential(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `gea auth token --output token.txt` run at a terminal writing the
    /// newline meant for the person at it into the file, a stray byte in whatever header the
    /// file is read into.
    #[test]
    fn a_token_saved_to_a_file_has_no_newline() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("token.txt");
        let g = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let tty = Term::tty(80);
        print(Emit::plain(&g).bind(&tty), "s3cret").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "s3cret");
    }

    /// Bug this prevents: `gea auth token --output token.txt` (or a pipe) warning that the token
    /// is now in the terminal's scrollback, when it went to a file or a program instead.
    #[test]
    fn the_scrollback_warning_is_only_for_a_token_printed_on_a_terminal() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let to_file =
            GlobalOpts { output: Some(dir.path().join("token.txt")), ..GlobalOpts::default() };
        let plain = GlobalOpts::default();
        let tty = Term::tty(80);
        assert!(scrollback_warning(&Emit::plain(&plain).bind(&tty)).is_some());
        assert_eq!(scrollback_warning(&Emit::plain(&to_file).bind(&tty)), None);
        assert_eq!(scrollback_warning(&Emit::plain(&plain).bind(&Term::piped())), None);
    }
}
