//! `gea auth git-credential` — git's credential-helper protocol.
//!
//! `git` runs this; a human never does. The protocol is documented in `gitcredentials(7)`: a
//! verb as `argv[1]`, then `key=value` lines on stdin terminated by a blank line or EOF, and for
//! `get` a `key=value` reply on stdout.
//!
//! # Every failure is silent success
//!
//! Nothing here returns an error. That is not laziness — it is the protocol:
//!
//! * On `get`, a helper that cannot answer is expected to say **nothing** and exit 0, so git moves
//!   on to the next helper or prompts. Exiting non-zero makes `git push` fail outright, so a host
//!   `gea` happens not to know about would break pushes that used to work.
//! * `store` is ignored, because git would otherwise hand us a password a *user* typed and we
//!   would silently overwrite the token `auth login` verified.
//! * `erase` is ignored, and this one matters most: git erases credentials after a 401. Honouring
//!   it would mean one expired-token push silently logged the user out of `gea` itself, and the
//!   next `gea pr list` would report "you are not logged in" with no connection to the push.
//!
//! Silent on stdout, that is. A failure worth knowing about — an OAuth session that could not be
//! renewed — is still said on stderr, which git shows the user and does not parse.

use std::io::{BufRead, Write};

use clap::Args as ClapArgs;
use gitea_core::ErrorKind;
use gitea_core::Result;
use gitea_core::error::TlsProblem;

use gitea_core::config::hosts::split_segments;
use gitea_core::config::secrets::{CredStore, EnvStore, Slot, env_instance};
use gitea_core::config::{HostPart, Origin};

use super::common::{self, Setup};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// `get`, `store` or `erase`, as git passes it
    #[arg(value_name = "OPERATION")]
    pub operation: String,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    run_with(globals, args, &mut crate::output::tty::stdin().lock(), &mut crate::output::stdout())
}

/// The testable core. Streams are parameters so a test never touches the process's real stdin —
/// which under `cargo test` may be a terminal, and a helper that blocks on it would hang the
/// suite.
fn run_with(
    globals: &GlobalOpts,
    args: &Args,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<()> {
    // Read the request even for `store` and `erase`: git writes the whole block and a helper that
    // exits without draining it makes git see EPIPE and complain.
    let request = read_request(input)?;
    if args.operation != "get" {
        return Ok(());
    }
    let Ok(mut setup) = Setup::load() else { return Ok(()) };
    let mut say = |line: String, _: Remedy| crate::cmd::support::warn(&line);
    let Some((login, Some(token))) = lookup(globals, &mut setup, &request, Mode::Answer, &mut say)
    else {
        return Ok(());
    };
    // A signing login has no secret for git, which asks over HTTPS; git moves on to its next
    // helper, or prompts. One line on stderr says why, since git shows it to the user.
    let Some(secret) = token.secret() else {
        crate::cmd::support::warn(&format!(
            "gea: {login} signs API requests with an SSH key and has no token for git over \
             HTTPS; use SSH remotes (gea config set git_protocol ssh), or {}",
            common::token_instead(None)
        ));
        return Ok(());
    };

    // Echoing protocol and host back is not required, but it lets git check that the helper
    // answered the question it was asked rather than a cached different one.
    if let Some(p) = request.get("protocol") {
        writeln!(out, "protocol={p}")?;
    }
    if let Some(h) = request.get("host") {
        writeln!(out, "host={h}")?;
    }
    writeln!(out, "username={login}")?;
    writeln!(out, "password={secret}")?;
    out.flush()?;
    Ok(())
}

/// The `key=value` lines git wrote, up to the blank line or EOF.
///
/// A `Vec` rather than a map because git may legally repeat a key (`wwwauth[]` in newer versions),
/// and dropping duplicates would be a silent change of meaning. `get` looks keys up by first
/// occurrence, which is what the protocol specifies.
type Request = Vec<(String, String)>;

trait Lookup {
    fn get(&self, key: &str) -> Option<&str>;
}

impl Lookup for Request {
    fn get(&self, key: &str) -> Option<&str> {
        self.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

fn read_request(input: &mut dyn BufRead) -> Result<Request> {
    let mut out = Request::new();
    for line in input.lines() {
        let line = line?;
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once('=') {
            out.push((k.to_owned(), v.to_owned()));
        }
    }
    Ok(out)
}

/// What would make [`lookup`] answer, for a reason it gives: what `auth setup-git` suggests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Remedy {
    /// An environment token was held back from this instance: name it for the token
    /// (`GEA_HOST`).
    NameTheInstance,
    /// No token to give: log in to the instance.
    LogIn,
    /// The reason carries its own way out, or there is none to suggest.
    None,
}

impl Remedy {
    /// A held-back environment token's warning asks for [`Remedy::NameTheInstance`]; anything else
    /// for nothing in particular.
    fn of(kind: &ErrorKind) -> Self {
        match kind {
            ErrorKind::Warning {
                fix: gitea_core::error::WarningFix::NameTheInstance { .. },
                ..
            } => Self::NameTheInstance,
            _ => Self::None,
        }
    }
}

/// Whether [`lookup`] is answering git, or only saying whether it would.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// For git: an OAuth session about to lapse is renewed first.
    Answer,
    /// For `auth setup-git`, before it configures the helper: whether it would answer, and
    /// nothing renewed.
    Dry,
}

/// Whether the helper would answer git asking over `protocol` for `host` (with `path`), by the
/// very lookup it answers with ([`Mode::Dry`]), and what it would say on the way: for
/// `auth setup-git`, which must not configure the helper for an instance it would answer with
/// nothing, so the two cannot drift.
///
/// Asked of `setup`, the one the caller already loaded, so `hosts.toml`'s load warnings are said
/// once. Only what no store can change refuses: no login and no environment token bound to the
/// instance, a login that signs with an SSH key, a login with no token in a store that was read.
/// A store out of reach now (a keyring with no session behind it) is no refusal: the helper runs
/// later, in a session that may have it.
pub(crate) fn would_answer(
    globals: &GlobalOpts,
    setup: &mut Setup,
    protocol: &str,
    host: &str,
    path: &str,
) -> (bool, Vec<(String, Remedy)>) {
    // This crate's tests run commands against a seam with no credential store behind it.
    #[cfg(test)]
    if crate::runtime::testing::active() {
        return (true, Vec::new());
    }
    let request: Request = vec![
        ("protocol".to_owned(), protocol.to_owned()),
        ("host".to_owned(), host.to_owned()),
        ("path".to_owned(), path.to_owned()),
    ];
    let mut said = Vec::new();
    let found =
        lookup(globals, setup, &request, Mode::Dry, &mut |line, remedy| said.push((line, remedy)));
    let answers = match found {
        // Kept in a store out of reach for now: the helper may well reach it.
        Some((_, None)) => true,
        Some((_, Some(credential))) if credential.secret().is_some() => true,
        Some((login, Some(_))) => {
            said.push((
                format!("{login} signs requests with an SSH key, and has no token for git"),
                Remedy::None,
            ));
            false
        }
        None => false,
    };
    (answers, said)
}

/// The credential for the host git is asking about, or `None`.
///
/// Longest-prefix matching through [`gitea_core::config::Hosts::match_prefix`] rather than a
/// bare hostname lookup, because two Gitea instances can sit behind one authority at different
/// path prefixes — the case `setup-git` enables `credential.useHttpPath` for. Matching on the
/// authority alone would hand instance A's token to instance B. An OAuth session about to lapse
/// is renewed first (not in [`Mode::Dry`]).
///
/// # Why the refresh belongs here and not only in `Runtime`
///
/// `git` invokes this helper whenever it needs a password, which is typically hours after
/// `auth login` and never through `Runtime`. An OAuth access token lives an hour, so without
/// this every `git push` after the first would hand git a token the server has already stopped
/// accepting.
///
/// # Why a failed refresh is a warning, not an error
///
/// The module contract above: on `get`, a helper that cannot answer says nothing on stdout and
/// exits 0. Returning an error here would make one lapsed session break `git push` outright
/// instead of letting git fall through to the next helper or prompt. So the old token is
/// answered — it may have minutes left — and the failure goes to stderr, where the user sees why
/// a push is about to be refused.
///
/// `None` is no answer; a credential of `None` (only in [`Mode::Dry`]) is a login whose token
/// may sit in a store out of reach for now.
fn lookup(
    globals: &GlobalOpts,
    setup: &mut Setup,
    request: &Request,
    mode: Mode,
    say: &mut dyn FnMut(String, Remedy),
) -> Option<(String, Option<common::Credential>)> {
    // `host` is a host and a port. Whatever a reader of URLs would take for something else in
    // it (a path, a query, a userinfo) is a way to have a token answered for one instance and
    // sent to another.
    let host = request.get("host")?;
    if host.contains(['/', '?', '#', '@', '\\']) {
        say(
            format!(
                "git asked about the host {:?}, which is more than a host and a port; gea \
                 answers nothing for it",
                gitea_core::http::redact::typed(host)
            ),
            Remedy::None,
        );
        return None;
    }
    let path = request.get("path").unwrap_or("");
    let env = common::env();
    // The instance the environment names, with a token there for it (a Gitea Actions job's
    // `GITEA_SERVER_URL` and `GITEA_TOKEN`), is a candidate like a saved one, as it is for every
    // other command: `auth setup-git` configures this helper for it. Never written down.
    if let Some((_, named)) = env_instance(env) {
        let _ = setup.hosts.adopt_env_host(Some(&named), env);
        for kind in setup.hosts.take_warnings() {
            say(one_line(&kind), Remedy::of(&kind));
        }
    }

    // Every saved host on git's `host=` is a candidate, a root install among them, so a host
    // that matches nothing here is not saved. One saved under two names is answered with nothing,
    // and the reason goes to stderr, where the user sees why git is asking for a password.
    // Several instances on one address are told apart by the path, which git sends only when
    // asked to (`credential.<url>.useHttpPath`). A request with no path is the root's only when
    // git is known to send the path for every instance under a prefix there: otherwise it may
    // well be about one of those, and the root's token would go to it. With no root saved, it
    // could be about any of them. Either way nothing is answered, and why is said.
    if unnamed_among_several(setup, host, path, say) {
        return None;
    }

    let key = match setup.hosts.match_prefix(host, path) {
        Ok(found) => found.map(|(entry, _)| entry.name.clone())?,
        Err(e) => {
            say(one_line(e.kind()), Remedy::None);
            return None;
        }
    };
    // The host alone is not enough: git asking over plain http, or on another port, is not
    // asking for the instance the token was saved for.
    let protocol = request.get("protocol")?;
    let entry = setup.hosts.get(&key)?;
    if !entry.serves_origin(protocol, host) {
        return None;
    }
    let url = entry.url.clone();

    // The user git names: only that login is answered for ([`named_user`]).
    let Ok(named) = named_user(setup, &key, request, host, path, say) else {
        return None;
    };
    let choice = globals.login_for(env, &setup.hosts, &key);
    let Ok(wanted) = wanted_login(named.as_deref(), &choice, &key, say) else {
        return None;
    };
    let wanted = wanted.as_deref();
    let login = match setup.hosts.resolve_login(&key, wanted) {
        Ok(login) => login,
        // Several logins, none of them active: the choice is the user's, and nothing is answered.
        Err(_) if wanted.is_none() && setup.hosts.get(&key).is_some_and(|e| e.logins.len() > 1) => {
            if mode == Mode::Dry {
                say(
                    format!(
                        "{key} has several logins and none is active: {}",
                        gitea_core::error::render::command("auth switch", Some(key.as_str()), None)
                    ),
                    Remedy::None,
                );
            }
            return None;
        }
        // An instance with no saved login, that the environment names: the environment's token
        // is for it (see `EnvStore`). Nothing else: a `--login` that is not saved is not
        // answered with a token that belongs to no login.
        // Answered as `ENV_USERNAME`: only when git names no user, or that one.
        Err(_)
            if choice.login.is_none()
                && wanted.is_none_or(|user| user.eq_ignore_ascii_case(ENV_USERNAME)) =>
        {
            let (answers, why) = answers_with_env_token(&setup.hosts, &key, env);
            if !answers && why.is_empty() && mode == Mode::Dry {
                say(
                    format!("{key} has no login, and no environment token is for it"),
                    Remedy::LogIn,
                );
            }
            for kind in why {
                say(one_line(&kind), Remedy::of(&kind));
            }
            if !answers {
                return None;
            }
            let token = EnvStore::bound_only(env).get(&key, "", Slot::Api, &setup.hosts);
            return Some((ENV_USERNAME.to_owned(), Some(common::Credential::new(token.ok()??))));
        }
        Err(e) => {
            if mode == Mode::Dry {
                say(gitea_core::error::render::headline(e.kind()), Remedy::None);
            }
            return None;
        }
    };
    // A saved login whose stores hold nothing falls back to the environment, as every command
    // does, but only to a token the environment issued for this instance.
    let mut creds = setup.credentials(Some(&key)).env_bound_only();
    let token = creds.token(&mut setup.hosts, &key, &login);
    // An environment token held back is said (one line, as git shows it); an unreachable
    // keyring is the normal state of a CI runner and is not.
    let mut out_of_reach = false;
    for kind in creds.take_warnings() {
        if matches!(kind, ErrorKind::KeyringUnavailable { .. }) {
            out_of_reach = true;
        } else {
            say(one_line(&kind), Remedy::of(&kind));
        }
    }
    let token = match token {
        Ok(Some(token)) => token,
        Ok(None) | Err(_) if mode == Mode::Dry && out_of_reach => return Some((login, None)),
        Ok(None) if mode == Mode::Dry => {
            say(format!("{login} has no token stored for {key}"), Remedy::LogIn);
            return None;
        }
        Err(e) if mode == Mode::Dry => {
            say(
                format!(
                    "{login}'s token could not be read: {}",
                    gitea_core::error::render::headline(e.kind())
                ),
                Remedy::LogIn,
            );
            return None;
        }
        _ => return None,
    };
    let credential = common::Credential::new(token);
    // Said only now, the host's own login answering where the environment's user was passed
    // over; not when git named the user itself.
    say_passed_over(choice.note.as_deref().filter(|_| named.is_none()), say);
    if mode == Mode::Dry {
        return Some((login, Some(credential)));
    }

    // Renew before answering, if it is an OAuth session that is about to lapse. A failure is a
    // one-line warning on stderr, not an error (see above): the old access token may still have
    // minutes left, and if it does not, git's own 401 handling beats a failed push.
    let credential = match credential.session() {
        Some(s)
            if s.can_refresh()
                && s.is_expiring(crate::oauth_refresh::SKEW, jiff::Timestamp::now()) =>
        {
            // The host's own settings (its CA, client certificate, headers) apply; the global
            // `--insecure-skip-tls-verify` cannot reach here: see `CERTIFICATE_LIMIT`.
            let conn = crate::runtime::connection_unsaid(
                &GlobalOpts { insecure_skip_tls_verify: false, ..globals.clone() },
                &setup.config,
                setup.hosts.get(&key),
            )
            .map(|(conn, warnings)| {
                // One line each, like everything this helper says (see the module docs).
                let insecure = conn.tls().accepts_invalid_certs().then(|| {
                    ErrorKind::TlsVerificationDisabled {
                        source: gitea_core::http::InsecureSource::Setting { host: key.clone() },
                    }
                });
                for kind in warnings.into_iter().map(ErrorKind::from).chain(insecure) {
                    say(one_line(&kind), Remedy::None);
                }
                conn
            });
            let refreshed = conn.and_then(|conn| {
                crate::oauth_refresh::refresh_blocking(
                    s,
                    &mut setup.hosts,
                    &key,
                    &login,
                    &mut creds,
                    &url,
                    &conn,
                )
            });
            match refreshed {
                Ok(fresh) => common::Credential::Oauth(Box::new(fresh)),
                Err(e) => {
                    warn_refresh_failed(&e);
                    credential
                }
            }
        }
        _ => credential,
    };

    // Deliberately not saving `hosts.toml` here: git can invoke a helper many times during one
    // fetch, and rewriting the file under a `git` process's feet buys nothing. A refresh is the
    // exception and saves itself, because a rotated refresh token that is not recorded is a
    // session that cannot be renewed again.
    Some((login, Some(credential)))
}

/// Whether the helper answers git for `key`, which has no saved login of its own, with the
/// environment's token: only when the environment names exactly that instance
/// ([`EnvStore::bound_only`]), since git runs the helper for any host it is configured for. With
/// why not, when it does not. The one rule, which `auth setup-git` asks too before it configures
/// the helper for an instance known only from the environment, so the two cannot drift.
pub(crate) fn answers_with_env_token(
    hosts: &gitea_core::config::Hosts,
    key: &gitea_core::config::HostKey,
    env: &dyn gitea_core::config::Env,
) -> (bool, Vec<ErrorKind>) {
    let Some(entry) = hosts.get(key) else { return (false, Vec::new()) };
    if !(entry.logins.is_empty() || entry.origin == Origin::Env) {
        return (false, Vec::new());
    }
    let store = EnvStore::bound_only(env);
    let answers = store.serves(key, hosts, Slot::Api);
    (answers, store.take_warnings())
}

/// The username answered with a token from the environment, which names no account. Gitea reads
/// the token from the password and ignores the name; this is the name such a token is
/// conventionally sent with.
const ENV_USERNAME: &str = "x-access-token";

/// The user names a URL carries where the token is what counts: `git` from an SSH address, and
/// those scripts and Gitea's own migrations (`oauth2`) and the checkout action
/// (`x-access-token`) write. git asking under one is answered as if it named no user.
const PLACEHOLDERS: [&str; 5] = ["git", "oauth2", "token", "x-access-token", "gea"];

/// Said when the helper's OAuth refresh fails on the instance's certificate.
///
/// The helper uses the host's settings from `hosts.toml` — its `ca_file`, client certificate and
/// `insecure` — but never the global flag. git runs it, not gea, so `--insecure-skip-tls-verify`
/// given to the gea command that ran git never reaches it, and there is no channel for that
/// permission that the environment cannot forge. The old token is still handed to git.
const CERTIFICATE_LIMIT: &str = "warning: could not renew the OAuth session: the instance's TLS \
     certificate is not trusted, and --insecure-skip-tls-verify cannot reach the git credential \
     helper. Trust the instance's CA (gea config set ca_file /path/to/ca.pem --host <host>), or \
     log in with a token instead of OAuth (gea auth login --with-token).";

/// Say once per helper process, on one line, why the session was not renewed. git reads the
/// helper's stderr straight to the user, in the middle of its own output, so a multi-line
/// diagnosis — or the same one per request — would bury the push it interrupts.
fn warn_refresh_failed(e: &gitea_core::Error) {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| crate::cmd::support::warn(&refresh_failed_line(e)));
}

/// Whether a request for `host` with `path` is refused because it names none of the several
/// instances gea knows there (see [`lookup`]), said why through `say`. A request with no path
/// is the root's only when git is known to send the path for every instance under a prefix
/// there; a git that cannot say whether it does is said, and refuses too.
fn unnamed_among_several(
    setup: &Setup,
    host: &str,
    path: &str,
    say: &mut dyn FnMut(String, Remedy),
) -> bool {
    let sharing: Vec<_> = setup
        .hosts
        .hosts()
        .iter()
        .filter(|h| h.name.same_host(host, HostPart::Authority))
        .collect();
    if split_segments(path).is_empty() && sharing.len() > 1 {
        let git = crate::runtime::work_dir_git();
        let mut unsent: Vec<String> = Vec::new();
        for h in sharing.iter().filter(|h| !h.name.as_read().subpath().is_empty()) {
            let url = h.url.trim_end_matches('/');
            match super::setup_git::path_sent(git.as_ref(), url) {
                Ok(true) => {}
                Ok(false) => unsent.push(url.to_owned()),
                // Not known to be sent: answered with nothing, saying git's own reason.
                Err(e) => {
                    say(one_line(e.kind()), Remedy::None);
                    return true;
                }
            }
        }
        let root = sharing.iter().find(|h| h.name.as_read().subpath().is_empty());
        let (why, fix) = match root {
            Some(_) if unsent.is_empty() => return false,
            // setup-git for the root has git send the path for every instance below it.
            Some(root) => (
                format!(
                    "git does not send the path for {}, so this request may be about it",
                    unsent
                        .iter()
                        .map(|u| gitea_core::http::redact::url(u).into_owned())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                // raw on purpose: a host name saved in hosts.toml, quoted by `command`.
                format!(
                    "run `{}`, which has git send it",
                    gitea_core::error::render::command(
                        "auth setup-git",
                        Some(root.name.as_str()),
                        None
                    )
                ),
            ),
            None => (
                "none of them is at its root".to_owned(),
                "run `gea auth setup-git --host HOST` for each one you use there".to_owned(),
            ),
        };
        say(
            format!(
                "more than one instance gea knows is on {host}, and git did not say which it is \
                 asking about ({why}); {fix}"
            ),
            Remedy::None,
        );
        return true;
    }
    false
}

/// `note`, that the environment's user was passed over, said as the helper says everything.
fn say_passed_over(note: Option<&str>, say: &mut dyn FnMut(String, Remedy)) {
    if let Some(note) = note {
        say(note.trim_start_matches("note: ").to_owned(), Remedy::None);
    }
}

/// The login to answer with: the one git names (`named`), else the one `choice` selects. `Err`
/// when the two disagree, said in either mode: a conflict the user set up,
/// which git, asking for a password next, would leave unexplained.
fn wanted_login(
    named: Option<&str>,
    choice: &crate::global::LoginChoice,
    key: &gitea_core::config::HostKey,
    say: &mut dyn FnMut(String, Remedy),
) -> Result<Option<String>, ()> {
    match (named, choice.login.as_deref()) {
        // `git` is a login saved here ([`named_user`] refuses any other name unsaid), so naming
        // it shows nothing git was handed in the URL that hosts.toml does not hold already.
        (Some(git), Some(flag)) if !git.eq_ignore_ascii_case(flag) => {
            // `--login`, or the variable that answered.
            let by = choice.by.as_deref().unwrap_or("--login");
            say(
                format!(
                    "git asks for {}'s credential on {key}, but {} selects {}; gea answers nothing \
                     rather than push as another user",
                    crate::output::table::defang_line(git),
                    by,
                    crate::output::table::defang_line(flag),
                ),
                Remedy::None,
            );
            Err(())
        }
        (git, flag) => Ok(git.or(flag).map(str::to_owned)),
    }
}

/// The user git names, as the helper reads it ([`lookup`]): the saved login of that name, `None`
/// for no name (none sent, one that stands for nobody, or `credential.username` passed over), or
/// `Err` when git names somebody no login here is, which is answered with nothing. Each
/// passing over and refusal is said.
fn named_user(
    setup: &Setup,
    key: &gitea_core::config::HostKey,
    request: &Request,
    host: &str,
    path: &str,
    say: &mut dyn FnMut(String, Remedy),
) -> Result<Option<String>, ()> {
    // The user git names (`https://bob@host/…`, `credential.username`) is the only one answered
    // for: that login's token when it is saved for this host, nothing otherwise. Never another
    // user's, which would push as someone else.
    // Gitea's logins are alike in any case: git's name is read as the login saved so. A name
    // that stands for nobody, where the token is what counts ([`PLACEHOLDERS`]), is no name,
    // unless a login is saved under it.
    let named = request.get("username").filter(|u| !u.is_empty()).and_then(|asked| {
        let saved = setup
            .hosts
            .get(key)
            .and_then(|e| e.logins.iter().find(|l| l.user.eq_ignore_ascii_case(asked)));
        match saved {
            Some(l) => Some(l.user.clone()),
            None if PLACEHOLDERS.iter().any(|p| p.eq_ignore_ascii_case(asked)) => None,
            None => Some(asked.to_owned()),
        }
    });
    // git sends `username` alike whether the remote's URL named it (`bob@host`), which binds, or
    // `credential.username` in its configuration did, which may be meant for another site. One
    // that is no login here and equals git's own unscoped `credential.username`, and that
    // neither a `credential.<url>.username` for this address nor a remote's URL in the checkout
    // git runs in names, is the configuration's default: passed over, and said. Outside a
    // checkout, where no remote can say, it is not. Any other
    // name no login has gets nothing, said.
    let saved_here = |n: &str| {
        setup
            .hosts
            .get(key)
            .is_some_and(|e| e.logins.iter().any(|l| l.user.eq_ignore_ascii_case(n)))
    };
    Ok(match named {
        // Never echoed: a name no login here has may be a token (`https://$TOKEN@host/…`), and
        // the helper's stderr reaches CI logs.
        Some(n) if !saved_here(&n) => {
            let address = format!("{}://{host}/{path}", request.get("protocol").unwrap_or("https"));
            if configured_username(&address).is_some_and(|c| c.eq_ignore_ascii_case(&n))
                && !scoped_here(&address, &n)
                && a_remote_names(key, &n) == Some(false)
            {
                say(
                    format!(
                        "git names a user from credential.username who is no login on {key}; \
                         gea answers with {key}'s own login"
                    ),
                    Remedy::None,
                );
                None
            } else {
                say(
                    format!(
                        "git asks for the credential of a user who is no login on {key}; gea \
                         answers nothing rather than push as another user"
                    ),
                    Remedy::None,
                );
                return Err(());
            }
        }
        other => other,
    })
}

/// Whether a remote of the checkout git runs in names `user` in its URL for the instance `key`
/// (`http://user@host/…`, as `url` or `pushurl`): a name that binds, even where
/// `credential.username` says it too. git sends the helper no URL, only the name. `None` when
/// that cannot be told: git runs in no checkout, or its remotes cannot be read.
fn a_remote_names(key: &gitea_core::config::HostKey, user: &str) -> Option<bool> {
    let git = crate::runtime::work_dir_git();
    git.git_dir().ok().flatten()?;
    let remotes = git.config_get_regexp(r"^remote\..*\.(url|pushurl)$").ok()?;
    Some(remotes.iter().filter_map(|(_, url)| url::Url::parse(url).ok()).any(|url| {
        let authority = match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_owned(),
            (None, _) => return false,
        };
        matches!(url.scheme(), "http" | "https")
            && url.username().eq_ignore_ascii_case(user)
            && key.same_host(&authority, gitea_core::config::HostPart::Authority)
    }))
}

/// Whether a `credential.<url>.username` of `user` is set for a URL that matches `address`, as
/// git matches it: a name configured for this very instance binds as one in the remote's URL
/// does. Only the unscoped `credential.username`, a default for every site, is passed over.
fn scoped_here(address: &str, user: &str) -> bool {
    let git = crate::runtime::work_dir_git();
    let Ok(set) = git.config_get_regexp(r"^credential\..+\.username$") else { return false };
    set.iter().filter(|(_, v)| v.trim().eq_ignore_ascii_case(user)).any(|(key, _)| {
        let Some(pattern) =
            key.strip_prefix("credential.").and_then(|k| k.strip_suffix(".username"))
        else {
            return false;
        };
        // Asked of git itself, with this one pattern under a key nothing else sets, so the
        // match is git's own.
        let probe = format!("credential.{pattern}.gea-scope-probe=1");
        git.try_run(&[
            "-c",
            &probe,
            "config",
            "--get-urlmatch",
            "credential.gea-scope-probe",
            address,
        ])
        .is_ok_and(|out| out.ok && out.stdout.trim() == "1")
    })
}

/// git's own `credential.username` for `address`, as it reads its configuration; `None` when
/// none is set or git cannot say.
fn configured_username(address: &str) -> Option<String> {
    let out = crate::runtime::work_dir_git()
        .try_run(&["config", "--get-urlmatch", "credential.username", address])
        .ok()?;
    let name = out.stdout.trim();
    (out.ok && !name.is_empty()).then(|| name.to_owned())
}

/// `kind` as the helper says a warning: its headline, on one line.
fn one_line(kind: &ErrorKind) -> String {
    format!("warning: {}", gitea_core::error::render::headline(kind))
}

fn refresh_failed_line(e: &gitea_core::Error) -> String {
    match e.kind() {
        ErrorKind::Tls {
            problem: TlsProblem::UntrustedIssuer | TlsProblem::Certificate, ..
        } => CERTIFICATE_LIMIT.to_owned(),
        _ => format!(
            "warning: could not renew the OAuth session ({}); git gets the old token",
            gitea_core::error::render::error_headline(e)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The limit is stated with both ways out, since the flag cannot help here.
    #[test]
    fn the_certificate_limit_names_both_remedies() {
        assert!(CERTIFICATE_LIMIT.contains("config set ca_file"));
        assert!(CERTIFICATE_LIMIT.contains("--with-token"));
        let tls = ErrorKind::Tls {
            host: "git.example.org".into(),
            cause: "UnknownIssuer".into(),
            problem: TlsProblem::UntrustedIssuer,
        };
        assert_eq!(refresh_failed_line(&tls.into()), CERTIFICATE_LIMIT);
        // A handshake the two ends cannot agree on is no certificate's fault.
        let handshake = ErrorKind::Tls {
            host: "git.example.org".into(),
            cause: "received fatal alert: ProtocolVersion".into(),
            problem: TlsProblem::Handshake,
        };
        assert!(!refresh_failed_line(&handshake.into()).contains("certificate"));
        assert!(!CERTIFICATE_LIMIT.contains('\n'), "one line");
    }

    /// Bug this prevents: the helper printing a connection's multi-line warning blocks (checks
    /// off, a header's unset variable) in the middle of git's progress output.
    #[test]
    fn connection_warnings_are_one_line_each() {
        let host = gitea_core::config::HostKey::parse("git.example.org").unwrap();
        let kinds = [
            ErrorKind::TlsVerificationDisabled {
                source: gitea_core::http::InsecureSource::Setting { host: host.clone() },
            },
            ErrorKind::from(gitea_core::http::ConnectionWarning::EnvHeaderUnset {
                host: host.to_string(),
                header: "x-proxy".into(),
                var: "PROXY_TOKEN".into(),
            }),
        ];
        for kind in &kinds {
            let line = one_line(kind);
            assert!(line.starts_with("warning: ") && !line.contains('\n'), "{line}");
        }
    }

    /// Any other failure is one line too, naming the cause.
    #[test]
    fn a_refresh_failure_is_one_line() {
        let line = refresh_failed_line(&gitea_core::Error::new(ErrorKind::OauthRefreshFailed {
            host: "git.example.org".into(),
            login: "ada".into(),
            reason: Some("invalid_grant".into()),
        }));
        assert!(!line.contains('\n'), "{line}");
        assert!(line.contains("old token"), "{line}");
    }

    #[test]
    fn a_request_is_read_up_to_the_blank_line() {
        let mut input = "protocol=https\nhost=git.example.org\n\nignored=yes\n".as_bytes();
        let req = read_request(&mut input).unwrap();
        assert_eq!(req.get("protocol"), Some("https"));
        assert_eq!(req.get("host"), Some("git.example.org"));
        assert_eq!(req.get("ignored"), None);
    }

    /// Bug this prevents: splitting on the last `=` (or on every `=`), which mangles a value that
    /// legitimately contains one — git sends `wwwauth[]=Basic realm="x=y"` on a 401.
    #[test]
    fn a_value_may_contain_an_equals_sign() {
        let mut input = "wwwauth[]=Basic realm=\"a=b\"\n".as_bytes();
        let req = read_request(&mut input).unwrap();
        assert_eq!(req.get("wwwauth[]"), Some("Basic realm=\"a=b\""));
    }

    /// Bug this prevents: honouring `erase`. git erases credentials after a 401, so one expired
    /// token during `git push` would silently log the user out of gea, and the next `gea`
    /// command would report "you are not logged in" with nothing linking it to the push.
    #[test]
    fn store_and_erase_do_nothing_at_all() {
        for op in ["store", "erase"] {
            let args = Args { operation: op.to_owned() };
            let mut input =
                "protocol=https\nhost=git.example.org\npassword=typed-by-a-human\n".as_bytes();
            let mut out = Vec::new();
            run_with(&GlobalOpts::default(), &args, &mut input, &mut out).unwrap();
            assert!(out.is_empty(), "{op} answered with {:?}", String::from_utf8_lossy(&out));
        }
    }
}
