//! `gea auth setup-git` — teach `git` to authenticate with the token `gea` already has.
//!
//! Without this, a user who has just run `gea auth login` still gets a password prompt from
//! `git push`, and the obvious "fix" is to paste the token into the remote URL — where it ends up
//! in `.git/config`, in `git remote -v` output, and in every screenshot of the repository.

use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Args as ClapArgs;
use gitea_core::config::{HostEntry, HostKey, Hosts, Insecure, Origin};
use gitea_core::context::GitCtx;
use gitea_core::context::git::{GitTls, InstanceRoot};
use gitea_core::dry_run::{Withheld, WithheldCommand, shell_word};
use gitea_core::error::{Error, ErrorKind, Result};

use super::common::{self, Setup};
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::cmd::support::targets::Plan;
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Configure every host gea has a login for, not just one
    #[arg(long)]
    pub all: bool,

    /// Write to this repository's .git/config instead of your global git config
    #[arg(long)]
    pub local: bool,

    /// Keep other credential helpers for the host; gea's is added after them instead of
    /// replacing them
    #[arg(long)]
    pub keep_helpers: bool,
}

const LONG_HELP: &str = "\
Configure Git to authenticate over HTTPS using your saved gea token.

Writes a host-specific credential helper to your global Git configuration, or
with --local to the current repository's (the checkout --cwd names). Other
hosts are unchanged. By default gea's helper replaces any other for the host;
--keep-helpers adds it after them instead, and since git asks helpers in order,
the others answer first. --all configures every host gea has a login for.

A host's ca_file and client certificate are written for git too (http.<url>.
sslCAInfo, sslCert, sslKey); one the host has no more is cleared there when the
file it names is gone, and otherwise left, as it may be your own.
git trusts that ca_file alone for the instance, where gea adds it to the
system's CAs. Its insecure setting is not written: turning certificate checks
off in git's own configuration would affect every program that uses it.

The helper answers only for the user git names: the remote URL's user (bob@host)
or credential.username. A name with no gea login on the host gets nothing, so a
push never goes out as someone else. A global credential.username meant for
another site has to go (git config --global --unset credential.username), or be
set for one site only (credential.<url>.username), for gea to answer.

Avoid tokens in remote URLs: they can appear in .git/config and git remote -v
output.

  gea auth setup-git --host git.example.org
  gea auth setup-git --all
  gea auth setup-git --local --keep-helpers        # this repository only
  gea auth setup-git --host git.example.org --dry-run   # show the git config commands";

/// Where git configuration is written.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfigScope {
    /// `~/.gitconfig`.
    Global,
    /// The `.git/config` of the checkout in `dir`. `chosen` when `--cwd` named it: git then runs
    /// there (`-C`), finding the repository from the directory; otherwise it runs where gea
    /// does, in the environment gea was given (which may name the repository: `GIT_DIR`).
    Local { dir: PathBuf, chosen: bool },
}

impl ConfigScope {
    /// The `git config` flag that selects this file.
    const fn flag(&self) -> &'static str {
        match self {
            Self::Global => "--global",
            Self::Local { .. } => "--local",
        }
    }
}

/// Whether gea's helper is the only one for the host, or added after the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelperMode {
    Sole,
    AfterOthers,
}

/// One `git config` invocation, typed so the steps are built and tested without running git.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// `--replace-all KEY VALUE`.
    ReplaceAll { key: String, value: String },
    /// `--add KEY VALUE`.
    Add { key: String, value: String },
    /// `KEY VALUE`.
    Set { key: String, value: String },
    /// `--unset-all KEY REGEX`; git's exit 5 (nothing matched) is not a failure.
    UnsetMatching { key: String, value_regex: String },
    /// `--unset-all KEY`, every value; git's exit 5 (none set) is not a failure.
    UnsetAll { key: String },
}

/// An extended regular expression (what `git config --unset-all` takes) matching exactly
/// `value`: so `--keep-helpers` removes gea's own helper entry and never another tool's, however
/// similar (`gh auth git-credential`, `tea`, `glab`).
fn exactly(value: &str) -> String {
    let mut out = String::from("^");
    for c in value.chars() {
        if "\\.^$|?*+()[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('$');
    out
}

/// An empty helper entry, which git reads as "forget every helper configured so far".
const EMPTY: &str = "^$";

/// Any gea's helper entry, as [`helper_command`] writes it, wherever that gea lived: an
/// executable named `gea` (or `gea.exe`), bare or single-quoted, running `auth git-credential`.
/// So `--keep-helpers` also removes one a gea since moved or upgraded wrote, which git would
/// otherwise run first and fail on; and still no other tool's.
/// The quoted form allows the `'\''` a quote inside the path is written as.
const ANY_GEA: &str =
    r"^!('([^']|'\\'')*[/\]gea(\.exe)?'|[^' ]*[/\]gea(\.exe)?) auth git-credential$";

/// The executable a gea `credential.helper` entry runs, as written in it; `None` when the entry
/// is not a gea's. What [`ANY_GEA`] matches, read the same way here for `gea doctor`, which asks
/// whether git will call gea for a host.
pub(crate) fn gea_helper_path(value: &str) -> Option<std::path::PathBuf> {
    let program = value.strip_prefix('!')?.strip_suffix(" auth git-credential")?;
    let path = match program.strip_prefix('\'').and_then(|p| p.strip_suffix('\'')) {
        // Quoted: anything but a lone quote, which is written `'\''`.
        Some(quoted) => {
            if quoted.replace(r"'\''", "").contains('\'') {
                return None;
            }
            quoted.replace(r"'\''", "'")
        }
        // Bare: no quote or space anywhere.
        None if !program.contains(['\'', ' ']) => program.to_owned(),
        None => return None,
    };
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    (path.len() > name.len() && matches!(name, "gea" | "gea.exe")).then(|| path.into())
}

/// A host `setup-git` configures: its key, the steps, the notes said first, and every address
/// git must send the path for (its own [`needing_the_path`], those [`below_the_root`] it), read
/// back once written.
type Planned = (HostKey, Vec<Step>, Vec<String>, Vec<String>);

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    if args.all && globals.host.is_some() {
        return Err(support::usage("--all configures every host; drop --host"));
    }
    // The helper git runs answers for the host's active login and is never given `--login`, so
    // judging it with one would judge a different helper from the one git asks.
    if let Some(login) = &globals.login {
        return Err(support::usage(format!(
            "--login does not apply: the git credential helper answers git with the host's active \
             login. To have it use {login}, make that login active first: {}",
            gitea_core::error::render::command(
                &format!("auth switch --login {}", gitea_core::dry_run::shell_word(login)),
                globals.host.as_deref(),
                None
            )
        )));
    }
    let mut setup = Setup::load()?;
    let scope = if args.local { local_checkout()? } else { ConfigScope::Global };
    let mode = if args.keep_helpers { HelperMode::AfterOthers } else { HelperMode::Sole };
    let helper = helper_command()?;

    let keys: Vec<HostKey> = if args.all {
        let mut keys = Vec::new();
        let mut skipped = 0usize;
        let mut unanswered = 0usize;
        let with_logins: Vec<(HostKey, bool)> = setup
            .hosts
            .hosts()
            .iter()
            .filter(|h| !h.logins.is_empty())
            .map(|h| (h.name.clone(), active_login_signs(h)))
            .collect();
        for (name, signs) in &with_logins {
            if *signs {
                skipped += 1;
                // raw on purpose: a host as hosts.toml saves it
                support::warn(&format!(
                    "note: skipping {}: its active login signs requests with an SSH key, and git \
                     over HTTPS needs a token",
                    name
                ));
            } else if let Err(why) = refuse_unless_answered(globals, &mut setup, name) {
                unanswered += 1;
                support::warn(&format!("note: skipping {}: {why}", name));
            } else {
                keys.push(name.clone());
            }
        }
        match (keys.is_empty(), skipped) {
            // Skipped for both reasons: say both, so neither is fixed only to meet the other.
            (true, signed) if unanswered > 0 && signed > 0 => {
                return Err(support::usage(format!(
                    "nothing was configured: {signed} host(s) have an active login that signs \
                     requests with an SSH key, and git over HTTPS needs a token; the git \
                     credential helper would give git no token for the other {unanswered} (see \
                     the notes above). Use SSH remotes (gea config set git_protocol ssh), or {}",
                    common::token_instead(None)
                )));
            }
            (true, _) if unanswered > 0 => {
                return Err(support::usage(
                    "the git credential helper would give git no token for any host gea has a \
                     login for (see the notes above): nothing was configured",
                ));
            }
            (true, 0) => return Err(Error::new(ErrorKind::NoHostConfigured)),
            // Hosts there are, every one skipped: say so, with the ways out, rather than
            // send the user to log in to hosts they are logged in to.
            (true, _) => {
                return Err(support::usage(format!(
                    "every host's active login signs requests with an SSH key, and git over \
                     HTTPS needs a token: use SSH remotes (gea config set git_protocol ssh), or \
                     {}",
                    common::token_instead(None)
                )));
            }
            (false, _) => {}
        }
        keys
    } else {
        let key = common::resolve_host(globals, &mut setup)?;
        if setup.hosts.get(&key).is_some_and(active_login_signs) {
            return Err(support::usage(format!(
                "the active login on {key} signs requests with an SSH key, and git over HTTPS \
                 needs a token: use SSH remotes ({}), or {}",
                gitea_core::error::render::command(
                    "config set git_protocol ssh",
                    Some(key.as_str()),
                    None
                ),
                common::token_instead(Some(key.as_str()))
            )));
        }
        refuse_unless_answered(globals, &mut setup, &key)?;
        vec![key]
    };

    let hosts = &setup.hosts;
    let plan = crate::runtime::block_on_value(Plan::resolve(
        &keys,
        async |key: &HostKey| {
            let entry = hosts
                .get(key)
                .ok_or_else(|| support::usage(format!("{key} is not a configured host")))?;
            let below = below_the_root(hosts, entry);
            let paths: Vec<String> =
                needing_the_path(entry).into_iter().chain(below.iter().cloned()).collect();
            let (steps, left) =
                stale_only(plan(entry, &helper, mode, &paths), |k| read_all(k, &scope));
            let notes: Vec<String> = insecure_note(entry)
                .into_iter()
                .chain(env_note(entry))
                .chain(ca_note(entry))
                .chain(left.iter().map(|key| left_note(key, entry, &scope)))
                .collect();
            Ok((key.clone(), steps, notes, paths))
        },
        |(key, _, _, _): &Planned| key.clone(),
    ))?;

    let mut out = Emit::plain(globals);
    let dry_run = crate::session::dry_run();
    crate::runtime::block_on_value(plan.run(async |(key, steps, notes, paths): Planned| {
        for note in &notes {
            support::warn(note);
        }
        match &dry_run {
            // `git config` is run directly rather than through a checkout's `GitCtx`, so the
            // dry run records the steps itself; the report prints them as pasteable lines.
            Some(dry_run) => {
                let log = dry_run.log();
                for step in &steps {
                    log.withhold(Withheld::Command(WithheldCommand {
                        program: "git".to_owned(),
                        dir: scope_dir(&scope).map(Path::to_path_buf),
                        args: argv(step, &scope),
                    }));
                }
                Ok(())
            }
            None => {
                for step in &steps {
                    run_git(step, &scope)?;
                }
                // Read back as git reads it, here: a setting elsewhere (this checkout's, or
                // one that outranks the file just written) may still keep the path back.
                let git = crate::runtime::work_dir_git();
                let mut unsent: Vec<String> = Vec::new();
                for url in &paths {
                    if !path_sent(git.as_ref(), url)? {
                        unsent.push(gitea_core::http::redact::url(url).into_owned());
                    }
                }
                if !unsent.is_empty() {
                    return Err(support::usage(format!(
                        "git still does not send the repository's path to gea for {}, which \
                         the helper needs to tell the instances on {key}'s address apart, so it \
                         answers git's requests for {key} with nothing. Find what sets it (git \
                         config --show-origin --get-urlmatch credential.useHttpPath URL) and \
                         make it true",
                        unsent.join(", ")
                    )));
                }
                out.line(&format!("git will now authenticate to {key} with your gea token"))
            }
        }
    }))?;
    if dry_run.is_some() {
        return Ok(());
    }
    out.line(&format!("Helper: {helper}"))
}

/// Refuse to configure the helper for `key` when the helper would answer git for it with nothing,
/// asking the helper's own lookup ([`super::git_credential::would_answer`]), so the two cannot
/// drift: an instance known only from the environment whose token is not bound to it, or a saved
/// login with no token stored, or only an environment token issued for another instance.
fn refuse_unless_answered(globals: &GlobalOpts, setup: &mut Setup, key: &HostKey) -> Result<()> {
    let Some(entry) = setup.hosts.get(key) else { return Ok(()) };
    let Some((scheme, _)) = entry.url.split_once("://") else { return Ok(()) };
    let scheme = scheme.to_owned();
    let host = entry.host_flag().unwrap_or_else(|| key.to_string());
    // Asked as git asks for this instance: its scheme, its host as read, and its subpath.
    let read = key.as_read();
    // With a repository's path, as git sends it once `useHttpPath` is set: whether there is a
    // token to answer with. git asks about the root without one, which the helper answers only
    // once git sends the path for the instances below it; that is written by this command and
    // read back after it (see `run`).
    let path = format!("{}/owner/repository.git", read.subpath().trim_matches('/'));
    let (answers, said) = super::git_credential::would_answer(
        globals,
        setup,
        &scheme,
        read.authority(),
        path.trim_start_matches('/'),
    );
    if answers {
        return Ok(());
    }
    use super::git_credential::Remedy;
    let why = said
        .iter()
        .map(|(line, _)| line.trim_start_matches("warning: ").to_owned())
        .collect::<Vec<_>>()
        .join("; ");
    let why = if why.is_empty() { String::new() } else { format!(" ({why})") };
    let host = gitea_core::dry_run::shell_word(&host);
    // The way out for each reason given: an environment token held back is paired with the host
    // through GEA_HOST, a missing token is a login; a reason that carries its own command (or has
    // none) adds nothing. With no reason at all, there is nothing to answer with: log in.
    let wants = |r: Remedy| said.iter().any(|(_, remedy)| *remedy == r);
    let mut remedies = Vec::new();
    if wants(Remedy::LogIn) || said.is_empty() {
        remedies.push(format!("log in to it (gea auth login --host {host})"));
    }
    if wants(Remedy::NameTheInstance) {
        remedies.push(format!(
            "name it as the instance the environment token is for (export GEA_HOST={host})"
        ));
    }
    let then = if remedies.is_empty() {
        String::new()
    } else {
        format!(". To configure it, {}, then run this again", remedies.join(", or "))
    };
    Err(support::usage(format!(
        "the git credential helper would give git no token for {key}{why}{then}"
    )))
}

/// Whether the login the helper answers with, the host's active one, signs its requests (by its
/// advisory `kind`), so git has no token to ask the helper for.
///
/// Chosen as [`gitea_core::config::Hosts::resolve_login`] chooses it: the active login when it
/// is there, else the only one.
fn active_login_signs(entry: &HostEntry) -> bool {
    let active = entry.active_login.as_deref().and_then(|user| entry.login(user));
    let answering = match (active, entry.logins.as_slice()) {
        (Some(login), _) | (None, [login]) => Some(login),
        (None, _) => None,
    };
    answering.is_some_and(|l| l.kind.as_deref() == Some(common::SIGNED_KIND))
}

/// The checkout `--local` writes to: `--cwd`, or the current directory, which must be in a git
/// work tree.
fn local_checkout() -> Result<ConfigScope> {
    let refuse = || {
        support::usage(
            "--local writes this repository's .git/config; run it inside a checkout or pass --cwd",
        )
    };
    crate::runtime::work_dir_git().git_dir()?.ok_or_else(refuse)?;
    Ok(match crate::session::checkout_path(None) {
        Some(dir) => ConfigScope::Local { dir: dir.into_path_buf(), chosen: true },
        None => ConfigScope::Local { dir: std::env::current_dir()?, chosen: false },
    })
}

/// The addresses git must send a repository's path for when it asks about `entry`
/// (`credential.<url>.useHttpPath`): a subpath install's own, always, since anything else may
/// sit behind the same proxy, and git sends the path to a helper only when asked to.
///
/// The instance at the root of an address needs none of its own: the helper takes a request with
/// no path for the instance at the root once git sends the path for every one under a prefix
/// there ([`below_the_root`]), which `setup-git` for the root sets in its own scope.
fn needing_the_path(entry: &HostEntry) -> Vec<String> {
    let under_a_prefix = !entry.name.as_read().subpath().is_empty();
    under_a_prefix.then(|| entry.url.trim_end_matches('/').to_owned()).into_iter().collect()
}

/// Whether git sends the repository's path to a credential helper for `url`: its
/// `credential.useHttpPath`, read as git reads it, every file and URL pattern included. Read with
/// `--bool`, which every git has (`--type=bool` is git 2.18's). Unset is `false`; a git that fails
/// (cannot run, or reads a value that is no boolean) is the `Err`, never taken for "not sent".
pub(crate) fn path_sent(git: &dyn GitCtx, url: &str) -> gitea_core::Result<bool> {
    let args = ["config", "--bool", "--get-urlmatch", "credential.useHttpPath", url];
    let out = git.try_run(&args)?;
    match (out.ok, out.code) {
        (true, _) => Ok(out.stdout.trim() == "true"),
        // `--get-urlmatch` exits 1, saying nothing, when nothing is set for `url`.
        (false, Some(1)) if out.stderr.trim().is_empty() => Ok(false),
        _ => Err(support::usage(format!(
            "git could not read credential.useHttpPath for {}: {}",
            gitea_core::http::redact::url(url),
            gitea_core::http::redact::urls_in_text(out.stderr.trim())
        ))),
    }
}

/// The addresses of the instances saved under a prefix of `entry`'s address, when `entry` is at
/// its root: git asks about the root without a path, which the helper takes for the root's only
/// once git sends the path for each of these (see `git_credential`). `setup-git` for the root
/// has git send it, in its own scope.
fn below_the_root(hosts: &Hosts, entry: &HostEntry) -> Vec<String> {
    let read = entry.name.as_read();
    if !read.subpath().is_empty() {
        return Vec::new();
    }
    hosts
        .hosts()
        .iter()
        .filter(|h| h.name != entry.name)
        .filter(|h| h.name.as_read().authority() == read.authority())
        .filter(|h| !h.name.as_read().subpath().is_empty())
        .map(|h| h.url.trim_end_matches('/').to_owned())
        .collect()
}

/// An address of a saved instance git calls gea for whose path git does not send, although
/// another saved instance shares the address ([`needing_the_path`]): set up before that other
/// one was saved, so the helper now answers git's requests for it with nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingPath {
    /// The address git must send the path for.
    pub url: String,
    /// The git configuration file gea's helper is set in for the instance that needs it
    /// (`global`, `local`, `system`, …), as `git config --show-scope` names it: the one place
    /// `useHttpPath` belongs.
    pub scope: String,
}

/// Every [`MissingPath`], read through `git`, as git itself reads its configuration.
pub(crate) fn paths_missing(git: &dyn GitCtx, hosts: &Hosts) -> Vec<MissingPath> {
    let mut missing: Vec<MissingPath> = Vec::new();
    let saved = hosts.hosts();
    for entry in saved.iter().filter(|e| e.origin == Origin::File) {
        // Only an instance another saved one shares its address with needs telling apart.
        let authority = entry.name.as_read().authority().to_owned();
        let shared =
            saved.iter().any(|h| h.name != entry.name && h.name.as_read().authority() == authority);
        if !shared {
            continue;
        }
        // gea among the helpers git runs for the instance, in the file it is set in.
        let Some(scope) = helpers_for(git, &entry.url)
            .unwrap_or_default()
            .into_iter()
            .find(|(_, value)| gea_helper_path(value).is_some())
            .map(|(scope, _)| scope)
        else {
            continue;
        };
        for url in needing_the_path(entry) {
            // Only a `useHttpPath` git read as not true is missing; a git that could not read it
            // says nothing either way.
            if path_sent(git, &url).is_ok_and(|sent| !sent) && !missing.iter().any(|m| m.url == url)
            {
                missing.push(MissingPath { url, scope: scope.clone() });
            }
        }
    }
    missing
}

/// Every `credential.helper` git runs for `url`, with the configuration file each is set in
/// (`global`, `local`, …): the unscoped ones and those whose URL pattern `url` falls under, in
/// the order git reads them, an empty value clearing those read before it, as git clears them.
/// `git config --get-urlmatch` gives only one, which may be another tool's when gea's is set too.
///
/// A git older than 2.26 has no `--show-scope`: the helpers are then read without it, and each
/// one's scope is `unknown`, which nothing writes to. A failure of git itself is the `Err`, so
/// it is not taken for "no helper".
///
/// A pattern applies when it is `url` or a path prefix of it at a `/`, its scheme and host alike
/// in any case. git also matches a pattern with a `*` in its host, one naming a user and one
/// with an explicit default port: when gea's is not among those read here, git's own match is
/// asked as well ([`git_s_own_match`]), which is authoritative.
pub(crate) fn helpers_for(
    git: &dyn GitCtx,
    url: &str,
) -> gitea_core::Result<Vec<(String, String)>> {
    const KEYS: &str = r"^credential\..*helper$";
    let scoped = git.try_run(&["config", "--show-scope", "--get-regexp", KEYS])?;
    // `--get-regexp` exits 1 when nothing matches; anything else that is not success is git
    // refusing the option (exit 129), read again without it.
    let (out, scoped) = if scoped.ok || (scoped.code == Some(1) && scoped.stderr.trim().is_empty())
    {
        (scoped, true)
    } else {
        (git.try_run(&["config", "--get-regexp", KEYS])?, false)
    };
    if !out.ok {
        if out.code == Some(1) && out.stderr.trim().is_empty() {
            return Ok(Vec::new());
        }
        return Err(support::usage(format!(
            "git could not list its credential helpers: {}",
            out.stderr.trim()
        )));
    }
    let url = url.trim_end_matches('/');
    let applies = |pattern: &str| {
        let pattern = pattern.trim_end_matches('/');
        pattern.is_empty()
            || url.eq_ignore_ascii_case(pattern)
            || url.get(..pattern.len()).is_some_and(|p| p.eq_ignore_ascii_case(pattern))
                && url[pattern.len()..].starts_with('/')
    };
    let mut helpers = Vec::new();
    for line in out.stdout.lines() {
        // `[scope<TAB>]key value`.
        let (scope, rest) = match line.split_once('\t') {
            Some((scope, rest)) if scoped => (scope, rest),
            _ => ("unknown", line),
        };
        let (key, value) = rest.split_once(' ').unwrap_or((rest, ""));
        let Some(pattern) = key
            .strip_prefix("credential.")
            .and_then(|k| if k == "helper" { Some("") } else { k.strip_suffix(".helper") })
        else {
            continue;
        };
        if !applies(pattern) {
            continue;
        }
        if value.trim().is_empty() {
            helpers.clear();
        } else {
            helpers.push((scope.to_owned(), value.trim().to_owned()));
        }
    }
    // git's own match finds what the reading above does not (a `*` in the host, a user name, an
    // explicit default port): whenever gea's helper is not among those read, it is asked, and a
    // helper it names that is not among them is added after them.
    if !helpers.iter().any(|(_, value)| gea_helper_path(value).is_some()) {
        // With helpers read already, git failing at this one more question takes none of them
        // away; with none, its failure is the answer.
        let found = match git_s_own_match(git, url, scoped) {
            Ok(found) => found,
            Err(_) if !helpers.is_empty() => Vec::new(),
            Err(e) => return Err(e),
        };
        // A helper is the same helper under whatever scope it is reported in.
        for (scope, value) in found {
            if !helpers.iter().any(|(_, v)| *v == value) {
                helpers.push((scope, value));
            }
        }
    }
    Ok(helpers)
}

/// The `credential.helper` git's own URL matching gives for `url` (`--get-urlmatch`), with the
/// file it is set in when `scoped`: for the patterns [`helpers_for`] does not read by hand (a
/// `*` in the host, a user name, an explicit default port). git gives only the last helper that
/// way; a helper git matches is not taken for none.
fn git_s_own_match(
    git: &dyn GitCtx,
    url: &str,
    scoped: bool,
) -> gitea_core::Result<Vec<(String, String)>> {
    let mut args = vec!["config"];
    if scoped {
        args.push("--show-scope");
    }
    args.extend(["--get-urlmatch", "credential.helper", url]);
    let out = git.try_run(&args)?;
    if !out.ok {
        if out.code == Some(1) && out.stderr.trim().is_empty() {
            return Ok(Vec::new());
        }
        return Err(support::usage(format!(
            "git could not match a credential helper for {}: {}",
            gitea_core::http::redact::url(url),
            gitea_core::http::redact::urls_in_text(out.stderr.trim())
        )));
    }
    let line = out.stdout.trim();
    let (scope, value) = match line.split_once('\t') {
        Some((scope, value)) if scoped => (scope, value),
        _ => ("unknown", line),
    };
    Ok(if value.trim().is_empty() {
        Vec::new()
    } else {
        vec![(scope.to_owned(), value.trim().to_owned())]
    })
}

/// Has git send the path for every address [`paths_missing`] names, in the configuration file
/// gea's helper for it is set in, and only there: the user's configuration is changed only
/// where `auth setup-git` changed it, the global file or this checkout's. A helper set anywhere
/// else (the system's file, a worktree's) is left alone, with the command to run said. What
/// changed, where and why is said on stderr. For `auth login`, which can save the instance that
/// makes another's path needed.
pub(crate) fn send_missing_paths(git: &dyn GitCtx, hosts: &Hosts) {
    let dry_run = crate::session::withholding_log().is_some();
    for MissingPath { url, scope } in paths_missing(git, hosts) {
        let real_key = format!("credential.{url}.useHttpPath");
        // As it is printed: a saved address keeps a userinfo gea could not read around.
        let url = gitea_core::http::redact::url(&url).into_owned();
        let key = format!("credential.{url}.useHttpPath");
        let why = "another instance gea knows shares its address, and only the path tells them \
                   apart";
        let flag = match scope.as_str() {
            "global" => "--global",
            "local" => "--local",
            _ => {
                // The files `git config` has a flag for are named by it; a helper set on git's
                // command line or in its environment (`command`), or read where git could not
                // say (`unknown`), is set wherever the user sets it.
                let advice = match scope.as_str() {
                    "system" | "worktree" => format!("run `git config --{scope} {key} true`"),
                    _ => format!("set {key} to true where gea's helper for it is set"),
                };
                support::warn(&format!(
                    "warning: git does not send the repository's path to gea for {url}: {why}. \
                     gea's helper for it is set in the {scope} git configuration, which gea \
                     does not change; {advice}"
                ));
                continue;
            }
        };
        // Withheld, and said so, rather than reported as done.
        if dry_run {
            support::warn(&format!(
                "note: --dry-run: not setting {key} in the {scope} git configuration ({why}); \
                 without --dry-run this runs `git config {flag} {key} true`"
            ));
            continue;
        }
        match git.try_run(&["config", flag, &real_key, "true"]) {
            Ok(out) if out.ok => support::warn(&format!(
                "note: set {key}=true in the {scope} git configuration, where gea's helper for \
                 it is set, so git sends the repository's path to gea for {url}: {why}"
            )),
            _ => support::warn(&format!(
                "warning: git does not send the repository's path to gea for {url}: {why}; run \
                 `git config {flag} {key} true`"
            )),
        }
    }
}

/// Move git's entries for the saved instance `entry` from `from`, the address it moved from, to
/// its address now, in each file of the scopes `setup-git` writes (the global ones, `~/.gitconfig`
/// and git's XDG file, and this checkout's) where gea's helper is set for `from`, each by its
/// own path: the `credential.<from>` section is renamed (`useHttpPath` included), or, where the
/// file already has a `credential.<to>` section, only gea's own entries move to it (its helper and
/// `useHttpPath`, never the empty reset, which would turn off the helpers set there before it).
/// The TLS settings git needs for the new address (`http.<root>.sslCAInfo`, `sslCert`, `sslKey`)
/// are set there too, as `setup-git` sets them. gea's helper for `from` set anywhere else (the
/// system's file, a file one of them includes, git's command line), or where git refuses a
/// write, is said with the command that sets the new address up. Everything is said on stderr.
pub(crate) fn move_helpers(git: &dyn GitCtx, entry: &HostEntry, from: &str) {
    let (from, to, key) =
        (from.trim_end_matches('/'), entry.url.trim_end_matches('/'), &entry.name);
    let dry_run = crate::session::withholding_log().is_some();
    // As they are printed: a saved address keeps a userinfo gea could not read around.
    let (shown_from, shown_to) =
        (gitea_core::http::redact::url(from), gitea_core::http::redact::url(to));
    let helper = format!("credential.{from}.helper");
    let setup_git = format!("gea auth setup-git --host {key}");
    // Every gea helper for `from`, in every file git reads (includes too), with where it is:
    // its scope too where git can say (`--show-scope` is git 2.26's), its file in any case.
    let found = match helpers_with_origin(git, &helper) {
        // git cannot be started: there is no git configuration, and nothing to move.
        Read::NoGit => return,
        Read::Failed => None,
        Read::Found(found) => Some(found),
    };
    // One entry a file: a file with two of gea's helpers is moved, or said, once.
    let Some(found) = found.map(|found| {
        let mut files: Vec<(String, String)> = Vec::new();
        for (scope, origin) in found {
            let origin = same_file(&origin);
            if !files.iter().any(|(_, o)| *o == origin) {
                files.push((scope, origin));
            }
        }
        files
    }) else {
        support::warn(&format!(
            "warning: git could not say where its credential helper for {shown_from} is set, so \
             gea's was not moved to {shown_to}; run `{setup_git}`"
        ));
        return;
    };
    // The files of the scopes `setup-git` writes, as `--global`/`--local` read them (no include).
    let mut own: Vec<(String, String)> = global_files()
        .into_iter()
        .map(|f| ("global".to_owned(), same_file(&format!("file:{f}"))))
        .collect();
    for (scope, flag) in [("global", "--global"), ("local", "--local")] {
        if let Ok(out) = git.try_run(&["config", flag, "--show-origin", "--get-all", &helper]) {
            for origin in out.stdout.lines().filter_map(|l| l.split('\t').next()) {
                let origin = same_file(origin);
                if !own.iter().any(|(_, o)| *o == origin) {
                    own.push((scope.to_owned(), origin));
                }
            }
        }
    }
    let mut moved: Vec<String> = Vec::new();
    for (scope, origin) in &own {
        if moved.contains(origin)
            || !found.iter().any(|(s, o)| o == origin && (s == scope || s == "unknown"))
        {
            continue;
        }
        // A path git quotes (one with a tab, a quote or a byte it escapes) is not read back.
        let Some(path) = origin.strip_prefix("file:").filter(|p| !p.starts_with('"')) else {
            continue;
        };
        moved.push(origin.clone());
        let what = format!(
            "gea's credential helper entries for {shown_from} to {shown_to} in {path} (the {scope} \
             git configuration)"
        );
        if dry_run {
            support::warn(&format!("note: --dry-run: not moving {what}"));
            continue;
        }
        let file = |args: &[&str]| -> std::result::Result<String, String> {
            let mut argv = vec!["config", "--file", path];
            argv.extend_from_slice(args);
            match git.try_run(&argv) {
                Ok(out) if out.ok => Ok(out.stdout),
                Ok(out) => {
                    Err(gitea_core::http::redact::urls_in_text(out.stderr.trim()).into_owned())
                }
                Err(e) => Err(e.to_string()),
            }
        };
        if let Err(why) = move_in_file(&file, from, to) {
            support::warn(&format!("warning: git could not move {what}: {why}; run `{setup_git}`"));
            continue;
        }
        // The CA and client certificate git needs to reach the new address, as `plan` sets them.
        let tls = GitTls::for_settings(&entry.settings, Insecure::Verify);
        let set: Vec<(String, String)> = InstanceRoot::from_instance_url(to)
            .map(|root| tls.settings_for(&root, true))
            .unwrap_or_default();
        let mut written = Vec::new();
        for (k, v) in &set {
            match file(&[k, v]) {
                Ok(_) => written.push(k.clone()),
                Err(why) => support::warn(&format!(
                    "warning: git could not set {k} for {shown_to} in {path}: {why}; run \
                     `{setup_git}`"
                )),
            }
        }
        let tls_said = match written.is_empty() {
            true => String::new(),
            false => format!(", and set {} for it", written.join(", ")),
        };
        support::warn(&format!("note: moved {what}{tls_said}"));
    }
    for (scope, origin) in found.iter().filter(|(_, o)| !moved.contains(o)) {
        support::warn(&format!(
            "warning: gea's credential helper for {shown_from} is set in {origin} (the {scope} \
             git configuration), which gea does not change there; run `{setup_git}` to set git \
             up for {shown_to}"
        ));
    }
}

/// The files git reads as its global configuration: `GIT_CONFIG_GLOBAL` when set, else
/// `~/.gitconfig` and git's XDG file (`$XDG_CONFIG_HOME/git/config`, `~/.config/git/config`
/// without it), which `--global` alone does not read once `~/.gitconfig` exists.
fn global_files() -> Vec<String> {
    let env = common::env();
    if let Some(file) = env.get("GIT_CONFIG_GLOBAL").filter(|f| !f.is_empty()) {
        return vec![file];
    }
    // Windows has no HOME of its own, unless set; git takes USERPROFILE then.
    let home = env.get("HOME").filter(|h| !h.is_empty()).or_else(|| {
        cfg!(windows).then(|| env.get("USERPROFILE")).flatten().filter(|h| !h.is_empty())
    });
    let xdg = env
        .get("XDG_CONFIG_HOME")
        .filter(|x| !x.is_empty())
        .or_else(|| home.as_ref().map(|h| format!("{}/.config", h.trim_end_matches('/'))));
    let mut files = Vec::new();
    if let Some(home) = &home {
        files.push(format!("{}/.gitconfig", home.trim_end_matches('/')));
    }
    if let Some(xdg) = xdg {
        files.push(format!("{}/git/config", xdg.trim_end_matches('/')));
    }
    files
}

/// `origin` (`file:<path>`, as `--show-origin` names a file) with each run of `/` in its path one,
/// as the file system reads it: git names git's XDG file `…//git/config` when
/// `XDG_CONFIG_HOME` ends with a slash. Anything not a file is as it is.
fn same_file(origin: &str) -> String {
    let Some(path) = origin.strip_prefix("file:") else { return origin.to_owned() };
    let mut out = String::from("file:");
    for c in path.chars() {
        if !(c == '/' && out.ends_with('/')) {
            out.push(c);
        }
    }
    out
}

/// Move `credential.<from>` to `credential.<to>` in one git configuration file, through `file`
/// (`git config --file <it>` with the arguments given): renamed whole, or, where the file
/// already has a section for `to` (written so, or with a slash at its end, which git matches as
/// the same address), gea's own helper (unless there already) and `useHttpPath` alone moved into
/// it, so the old section's empty reset never comes after the helpers set there. A write that
/// fails partway takes back what it added, so the file is left as it was found.
fn move_in_file(
    file: &dyn Fn(&[&str]) -> std::result::Result<String, String>,
    from: &str,
    to: &str,
) -> std::result::Result<(), String> {
    let old = format!("credential.{from}");
    let has_section = |url: &str| {
        let pattern = format!("^{}\\.", exactly_key(&format!("credential.{url}")));
        file(&["--get-regexp", &pattern]).is_ok_and(|out| !out.trim().is_empty())
    };
    let Some(there) = [to.to_owned(), format!("{to}/")].into_iter().find(|t| has_section(t)) else {
        return file(&["--rename-section", &old, &format!("credential.{to}")]).map(drop);
    };
    let new = format!("credential.{there}");
    let have = file(&["--get-all", &format!("{new}.helper")]).unwrap_or_default();
    let mut added: Vec<String> = Vec::new();
    let undo = |added: &[String]| {
        for value in added {
            let _ = file(&["--unset-all", &format!("{new}.helper"), &exactly(value)]);
        }
    };
    let helpers = file(&["--get-all", &format!("{old}.helper")]).unwrap_or_default();
    for value in helpers.lines().map(str::trim).filter(|v| gea_helper_path(v).is_some()) {
        if have.lines().any(|h| h.trim() == value) || added.iter().any(|a| a == value) {
            continue;
        }
        if let Err(e) = file(&["--add", &format!("{new}.helper"), value]) {
            undo(&added);
            return Err(e);
        }
        added.push(value.to_owned());
    }
    // git reads the last of several `useHttpPath` values: that one is kept.
    if let Ok(sent) = file(&["--get-all", &format!("{old}.useHttpPath")]) {
        if let Some(last) = sent.lines().map(str::trim).rfind(|v| !v.is_empty())
            && let Err(e) = file(&["--replace-all", &format!("{new}.useHttpPath"), last])
        {
            undo(&added);
            return Err(e);
        }
        let _ = file(&["--unset-all", &format!("{old}.useHttpPath")]);
    }
    let _ = file(&["--unset-all", &format!("{old}.helper"), ANY_GEA]);
    Ok(())
}

/// `key` with what a regular expression reads as special escaped, to match it as written.
fn exactly_key(key: &str) -> String {
    let mut out = String::new();
    for c in key.chars() {
        if "\\.^$|?*+()[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Every gea helper `git` reads for `helper` (a `credential.<url>.helper` key), as its scope
/// (`unknown` for a git older than 2.26, which has no `--show-scope`) and the file it is set in
/// (`--show-origin`, git 2.8's); none set is an empty list.
fn helpers_with_origin(git: &dyn GitCtx, helper: &str) -> Read {
    let mut started = false;
    let mut read = |args: &[&str]| -> Option<Vec<String>> {
        let out = git.try_run(args).ok()?;
        started = true;
        // `--get-all` exits 1, saying nothing, when the key is not set anywhere.
        match (out.ok, out.code) {
            (true, _) => Some(out.stdout.lines().map(str::to_owned).collect()),
            (false, Some(1)) if out.stderr.trim().is_empty() => Some(Vec::new()),
            _ => None,
        }
    };
    let found = found_with_origin(&mut read, helper);
    match found {
        Some(found) => Read::Found(found),
        None if started => Read::Failed,
        None => Read::NoGit,
    }
}

/// What [`helpers_with_origin`] read.
enum Read {
    /// git could not be started.
    NoGit,
    /// git ran, and could say neither where nor what.
    Failed,
    /// The helpers, with where each is set.
    Found(Vec<(String, String)>),
}

/// [`helpers_with_origin`]'s two reads, through `read`.
fn found_with_origin(
    read: &mut dyn FnMut(&[&str]) -> Option<Vec<String>>,
    helper: &str,
) -> Option<Vec<(String, String)>> {
    let gea = |value: &str| gea_helper_path(value.trim()).is_some();
    if let Some(lines) = read(&["config", "--show-scope", "--show-origin", "--get-all", helper]) {
        return Some(
            lines
                .iter()
                .filter_map(|line| {
                    let mut parts = line.splitn(3, '\t');
                    let (scope, origin, value) = (parts.next()?, parts.next()?, parts.next()?);
                    gea(value).then(|| (scope.to_owned(), origin.to_owned()))
                })
                .collect(),
        );
    }
    let lines = read(&["config", "--show-origin", "--get-all", helper])?;
    Some(
        lines
            .iter()
            .filter_map(|line| {
                let (origin, value) = line.split_once('\t')?;
                gea(value).then(|| ("unknown".to_owned(), origin.to_owned()))
            })
            .collect(),
    )
}

/// The steps that make `helper` answer for `entry`'s instance, and give git its TLS settings;
/// `paths` are the addresses git must send the path for ([`needing_the_path`]).
fn plan(entry: &HostEntry, helper: &str, mode: HelperMode, paths: &[String]) -> Vec<Step> {
    let url = entry.url.trim_end_matches('/');
    let section = format!("credential.{url}.helper");
    let mut steps = match mode {
        // Copying `gh`: `--replace-all <section> ""` resets the list to a single empty entry,
        // then ours is added. The empty first entry is not noise: git treats an empty helper as
        // "discard every helper configured so far", so this makes ours authoritative for this
        // host without disturbing helpers for any other. Running only `--add` would leave a
        // stale entry from a previous `setup-git` behind, asked first.
        HelperMode::Sole => vec![
            Step::ReplaceAll { key: section.clone(), value: String::new() },
            Step::Add { key: section, value: helper.to_owned() },
        ],
        // Only gea's own earlier entry goes, and any empty one (left by a default run, it would
        // discard the helpers this mode is meant to keep); the others stay, ahead of ours.
        HelperMode::AfterOthers => vec![
            Step::UnsetMatching { key: section.clone(), value_regex: exactly(helper) },
            Step::UnsetMatching { key: section.clone(), value_regex: ANY_GEA.to_owned() },
            Step::UnsetMatching { key: section.clone(), value_regex: EMPTY.to_owned() },
            Step::Add { key: section, value: helper.to_owned() },
        ],
    };

    // git sends the path to a helper only when asked to; see `needing_the_path`.
    for url in paths {
        steps.push(Step::Set {
            key: format!("credential.{url}.useHttpPath"),
            value: "true".to_owned(),
        });
    }

    // The CA and client certificate git needs to reach the instance at all. Certificate checks
    // stay on: `insecure` is never written into git's configuration (see `insecure_note`). One
    // the host no longer has is offered for clearing, so a CA or certificate since removed from
    // the host is not left for git to keep using; `stale_only` keeps the offer only where the
    // file it names is gone.
    let tls = GitTls::for_settings(&entry.settings, Insecure::Verify);
    if let Some(root) = InstanceRoot::from_instance_url(url) {
        let set = tls.settings_for(&root, true);
        steps.extend(
            GitTls::home_keys(&root)
                .filter(|key| !set.iter().any(|(k, _)| k == key))
                .map(|key| Step::UnsetAll { key }),
        );
        steps.extend(set.into_iter().map(|(key, value)| Step::Set { key, value }));
    }
    steps
}

/// What to say about a host whose `ca_file` is written for git: git trusts it alone.
fn ca_note(entry: &HostEntry) -> Option<String> {
    entry.settings.ca_file.is_some().then(|| GitTls::ca_file_note(entry.name.as_str()))
}

/// What to say about a host whose certificate checks are off: git is not told to skip them.
fn insecure_note(entry: &HostEntry) -> Option<String> {
    (!entry.settings.insecure.is_verify()).then(|| {
        // raw on purpose: the name goes into a printed command, which `command` defangs
        format!(
            "note: {host} skips certificate checks in gea (insecure), but git's configuration is \
             not changed to: that would reach every program using it. Trust the CA instead: {}, \
             then run this again",
            gitea_core::error::render::command(
                "config set ca_file /path/to/ca.pem",
                Some(entry.name.as_str()),
                None
            ),
            host = entry.name
        )
    })
}

/// What to say about an instance known only from the environment (a Gitea Actions job's): the
/// helper answers git with the environment's token, so only while git runs with it set.
fn env_note(entry: &HostEntry) -> Option<String> {
    (entry.origin == gitea_core::config::Origin::Env).then(|| {
        let var = gitea_core::config::secrets::TOKEN_VARS
            .iter()
            .find(|v| common::env().get(v).is_some())
            .unwrap_or(&"GITEA_TOKEN");
        // raw on purpose: a host as the environment names it, not the server's text
        format!(
            "note: {} is not saved; git gets the token in ${var}, and only while it is set",
            entry.name
        )
    })
}

/// `step` as `git` arguments for `scope`.
fn argv(step: &Step, scope: &ConfigScope) -> Vec<String> {
    let scope_flag = scope.flag();
    let mut out = vec!["config".to_owned(), scope_flag.to_owned()];
    match step {
        Step::ReplaceAll { key, value } => {
            out.extend(["--replace-all".to_owned(), key.clone(), value.clone()])
        }
        Step::Add { key, value } => out.extend(["--add".to_owned(), key.clone(), value.clone()]),
        Step::Set { key, value } => out.extend([key.clone(), value.clone()]),
        Step::UnsetMatching { key, value_regex } => {
            out.extend(["--unset-all".to_owned(), key.clone(), value_regex.clone()]);
        }
        Step::UnsetAll { key } => out.extend(["--unset-all".to_owned(), key.clone()]),
    }
    out
}

/// `steps`, with each [`Step::UnsetAll`] kept only when every value `values` reads for its key
/// is an absolute path to a file that is gone: what an earlier run wrote for a CA or certificate
/// since removed. A value that still names a file, or one gea would not have written (relative,
/// `~/`), may be the user's own setting for git, and stays.
///
/// Also returns the keys left set that way, so the user can be told: git trusts `sslCAInfo`
/// alone for the instance, and an old one still in place keeps overriding the system's CAs.
fn stale_only(steps: Vec<Step>, values: impl Fn(&str) -> Vec<String>) -> (Vec<Step>, Vec<String>) {
    let mut left = Vec::new();
    let kept = steps
        .into_iter()
        .filter(|step| match step {
            Step::UnsetAll { key } => {
                let found = values(key);
                let gone = found.iter().map(Path::new).all(|p| p.is_absolute() && !p.exists());
                if !found.is_empty() && !gone {
                    left.push(key.clone());
                }
                !found.is_empty() && gone
            }
            Step::ReplaceAll { .. }
            | Step::Add { .. }
            | Step::Set { .. }
            | Step::UnsetMatching { .. } => true,
        })
        .collect();
    (kept, left)
}

/// What to say about `key`, which git still has for `entry`'s instance though gea no longer
/// sets it: it is left, as it may be the user's own, with the command that removes it.
fn left_note(key: &str, entry: &HostEntry, scope: &ConfigScope) -> String {
    // The checkout `--local` means, named, so the line works from wherever it is pasted.
    let at = scope_dir(scope)
        .map(|dir| format!("-C {} ", shell_word(&dir.display().to_string())))
        .unwrap_or_default();
    // raw on purpose: a key of the user's git configuration
    format!(
        "note: git still has {key}, which gea no longer sets for {}; if gea wrote it, remove it: \
         git {at}config {} --unset-all {}",
        entry.name,
        scope.flag(),
        shell_word(key)
    )
}

/// Every value of `key` in `scope`'s git configuration; none when git cannot say.
fn read_all(key: &str, scope: &ConfigScope) -> Vec<String> {
    let scope_flag = scope.flag();
    let mut cmd = git_for(scope);
    match cmd.args(["config", scope_flag, "--get-all", key]).output() {
        Ok(out) if out.status.success() => {
            String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect()
        }
        Ok(_) | Err(_) => Vec::new(),
    }
}

/// The checkout `--local` writes, named, for a printed command: nowhere in particular otherwise.
fn scope_dir(scope: &ConfigScope) -> Option<&Path> {
    match scope {
        ConfigScope::Global => None,
        ConfigScope::Local { dir, .. } => Some(dir),
    }
}

/// `git`, to run for `scope`: in the checkout `--cwd` named (`-C`, the repository found from
/// that directory, not from the environment); otherwise where gea runs, in the environment gea
/// was given, which may name the repository on purpose (`GIT_DIR=~/.dotfiles gea …`).
fn git_for(scope: &ConfigScope) -> Command {
    let mut cmd = Command::new("git");
    if let ConfigScope::Local { dir, chosen: true } = scope {
        gitea_core::context::git::find_repository_from_dir(cmd.arg("-C").arg(dir));
    }
    cmd
}

/// The value git stores, e.g. `!/usr/local/bin/gea auth git-credential`.
///
/// A leading `!` makes git run the string as a shell command rather than looking for
/// `git-credential-<name>` on `$PATH`. The absolute path of *this* executable is used rather than
/// the bare word `gea`, so a user running `./target/debug/gea` does not end up with a git
/// configuration pointing at some other `gea` on their `$PATH`.
fn helper_command() -> Result<String> {
    let exe = std::env::current_exe().map_err(|e| {
        support::usage(format!(
            "cannot find the gea executable path for the Git credential helper: {e}"
        ))
    })?;
    Ok(helper_for(&exe.display().to_string()))
}

/// The helper value for the gea at `path`. git runs it through a shell, so a path with anything
/// a shell would split or expand (a space, `&`, `;`, `$`) is single-quoted, with the usual
/// `'\''` escape, which is safe for every byte a path can hold.
fn helper_for(path: &str) -> String {
    format!("!{} auth git-credential", shell_word(path))
}

/// `git config` has no writer on [`gitea_core::context::GitCtx`] for the global file, which
/// exposes the read paths plus a repository-*local* setter. Shelling out here is deliberate and
/// narrow: it is a write to the user's own git configuration, not remote-URL parsing, which
/// `docs/porcelain-conventions.md` reserves to `gitea_core::context`. `--local` runs it with
/// `-C <checkout>`, so `--cwd` is honoured.
#[cfg(not(test))]
fn run_git(step: &Step, scope: &ConfigScope) -> Result<()> {
    let args = argv(step, scope);
    let mut cmd = git_for(scope);
    let out = cmd.args(&args).output().map_err(|e| {
        support::usage(format!("could not run git ({e}); it has to be installed for this to work"))
    })?;
    // `--unset-all` exits 5 when nothing matched: there was nothing earlier to remove.
    let nothing_to_unset = matches!(step, Step::UnsetMatching { .. } | Step::UnsetAll { .. })
        && out.status.code() == Some(5);
    if !out.status.success() && !nothing_to_unset {
        return Err(support::usage(format!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// A unit test would write the git configuration of whoever runs the tests.
#[cfg(test)]
fn run_git(step: &Step, scope: &ConfigScope) -> Result<()> {
    panic!("a unit test ran `git {}` for real", argv(step, scope).join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: git's own URL match, asked only to find what the reading missed,
    /// failing the whole reading of helpers it had already found, and a helper it repeats under
    /// another scope listed twice.
    #[test]
    fn git_s_own_match_adds_to_what_was_read_and_never_takes_it_away() {
        use gitea_core::context::git::{FakeGit, GitOutput};
        let read = || GitOutput {
            ok: true,
            code: Some(0),
            stdout: "global\tcredential.helper store\n".into(),
            ..GitOutput::default()
        };
        let failing =
            GitOutput { ok: false, code: Some(128), stderr: "boom".into(), ..GitOutput::default() };
        let git = FakeGit::repo().with_response(read()).with_response(failing);
        let helpers = helpers_for(&git, "https://h.example").expect("what was read");
        assert_eq!(helpers, [("global".to_owned(), "store".to_owned())]);
        let again = GitOutput {
            ok: true,
            code: Some(0),
            stdout: "system\tstore\n".into(),
            ..GitOutput::default()
        };
        let git = FakeGit::repo().with_response(read()).with_response(again);
        let helpers = helpers_for(&git, "https://h.example").unwrap();
        assert_eq!(helpers, [("global".to_owned(), "store".to_owned())]);
    }

    /// No unit test writes the git configuration of whoever runs it.
    #[test]
    fn writing_git_configuration_fails_the_test() {
        let step = Step::Set { key: "gea.test-only".to_owned(), value: "x".to_owned() };
        for scope in
            [ConfigScope::Global, ConfigScope::Local { dir: std::env::temp_dir(), chosen: true }]
        {
            let wrote = std::panic::catch_unwind(|| run_git(&step, &scope));
            assert!(wrote.is_err(), "{scope:?}");
        }
    }

    /// Bug this prevents: `setup-git` writing the helper for a host whose active login signs
    /// (the helper answers with that one, and has no token for git), because another, inactive
    /// login has a token; or skipping a host whose active login has one.
    #[test]
    fn the_active_login_decides_whether_a_host_only_signs() {
        let mut hosts = gitea_core::config::Hosts::empty_at(std::path::Path::new("/x/hosts.toml"));
        let entry = hosts.add_host("git.example.org").unwrap();
        let login = |user: &str, kind: &str| {
            let mut l = gitea_core::config::Login::new(user);
            l.kind = Some(kind.to_owned());
            l
        };
        entry.logins = vec![login("bot", "pat"), login("alice", common::SIGNED_KIND)];
        entry.active_login = Some("alice".to_owned());
        assert!(active_login_signs(entry), "alice is active, and signs");
        entry.active_login = Some("bot".to_owned());
        assert!(!active_login_signs(entry), "bot is active, with a token");
        entry.logins.truncate(1);
        entry.logins[0] = login("alice", common::SIGNED_KIND);
        entry.active_login = None;
        assert!(active_login_signs(entry), "the only login answers");
        entry.active_login = Some("gone".to_owned());
        assert!(active_login_signs(entry), "a stale active login: the only one answers");
    }

    /// Bug this prevents: a helper entry that names the bare word `gea`, so a developer testing
    /// `./target/debug/gea auth setup-git` silently configures git to use whatever other `gea`
    /// is first on `$PATH` — or none at all.
    #[test]
    fn the_helper_names_this_executable_absolutely() {
        let helper = helper_command().unwrap();
        assert!(helper.starts_with('!'), "{helper}");
        assert!(helper.ends_with(" auth git-credential"), "{helper}");
        let exe = std::env::current_exe().unwrap().display().to_string();
        assert!(helper.contains(exe.trim_matches('\'')), "{helper}");
    }

    /// Bug this prevents: a path containing a space becoming two shell words, so git reports
    /// `credential helper '!/Users/a' not found` and nobody connects that to the space in
    /// `/Users/a b/bin/gea`.
    #[test]
    fn a_path_with_a_space_is_quoted() {
        assert_eq!(helper_for("/a b/gea"), "!'/a b/gea' auth git-credential");
        assert_eq!(helper_for("/a/gea"), "!/a/gea auth git-credential");
        // Anything sh would act on is quoted too, not just a space.
        assert_eq!(helper_for("/opt/a&b/gea"), "!'/opt/a&b/gea' auth git-credential");
        assert_eq!(helper_for("/o'neil/gea"), r"!'/o'\''neil/gea' auth git-credential");
    }

    fn entry(url: &str) -> HostEntry {
        HostEntry::from_input(url).unwrap()
    }

    /// The plan for `e` as the only saved host.
    fn plan_alone(e: &HostEntry, mode: HelperMode) -> Vec<Step> {
        plan(e, H, mode, &needing_the_path(e))
    }

    /// Bug this prevents: setting up an instance under a prefix writing the root instance's
    /// `useHttpPath` in setup-git's own scope, whatever scope the root's helper is set in. Only
    /// an instance under a prefix needs the path: the helper takes a request without one for
    /// the instance at the root.
    #[test]
    fn instances_sharing_an_address_have_git_send_the_path() {
        let saved =
            ["https://h.example", "https://h.example/gitea", "https://o.example"].map(entry);
        let [root, sub, other] = &saved;
        // The root's is never written, in no scope: a request with no path is the root's.
        assert!(needing_the_path(root).is_empty());
        assert_eq!(needing_the_path(sub), ["https://h.example/gitea"]);
        assert!(needing_the_path(other).is_empty());
    }

    fn argvs(steps: &[Step], scope: &ConfigScope) -> Vec<String> {
        steps.iter().map(|s| argv(s, scope).join(" ")).collect()
    }

    const H: &str = "!/bin/gea auth git-credential";

    #[test]
    fn sole_mode_resets_then_adds() {
        let steps = plan_alone(&entry("https://git.example.org"), HelperMode::Sole);
        assert_eq!(
            argvs(&steps, &ConfigScope::Global)[..2],
            [
                "config --global --replace-all credential.https://git.example.org.helper ",
                "config --global --add credential.https://git.example.org.helper !/bin/gea auth git-credential",
            ]
        );
        assert!(steps[2..].iter().all(|s| matches!(s, Step::UnsetAll { .. })), "{steps:?}");
    }

    /// Bug this prevents: `--keep-helpers` still wiping a password manager's helper, or leaving a
    /// previous gea helper behind so git asks it twice.
    #[test]
    fn keep_helpers_removes_only_gea_then_adds() {
        let steps = plan_alone(&entry("https://git.example.org"), HelperMode::AfterOthers);
        assert_eq!(
            steps[..4],
            [
                Step::UnsetMatching {
                    key: "credential.https://git.example.org.helper".into(),
                    value_regex: "^!/bin/gea auth git-credential$".into(),
                },
                Step::UnsetMatching {
                    key: "credential.https://git.example.org.helper".into(),
                    value_regex: ANY_GEA.into(),
                },
                Step::UnsetMatching {
                    key: "credential.https://git.example.org.helper".into(),
                    value_regex: "^$".into(),
                },
                Step::Add {
                    key: "credential.https://git.example.org.helper".into(),
                    value: H.into()
                },
            ]
        );
        assert!(!steps.iter().any(|s| matches!(s, Step::ReplaceAll { .. })));
    }

    /// Bug this prevents: `--keep-helpers` deleting `gh auth git-credential` (or any helper whose
    /// value merely ends like gea's), because the pattern was not anchored to gea's own value.
    #[test]
    fn the_unset_pattern_matches_only_gea_s_own_helper() {
        let pattern = exactly("!'/a b/gea.exe' auth git-credential");
        assert_eq!(pattern, r"^!'/a b/gea\.exe' auth git-credential$");
        let re_meta = exactly("!/x/(gea)+[1]? auth git-credential");
        assert_eq!(re_meta, r"^!/x/\(gea\)\+\[1\]\? auth git-credential$");
    }

    /// Bug this prevents: clearing a TLS setting the user wrote for git themselves, which still
    /// works, because the host has no such setting in gea.
    #[test]
    fn only_a_setting_naming_a_file_that_is_gone_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join("ca.pem");
        std::fs::write(&there, "x").unwrap();
        let gone = dir.path().join("old.pem").display().to_string();
        let steps = vec![
            Step::UnsetAll { key: "a".into() },
            Step::UnsetAll { key: "b".into() },
            Step::UnsetAll { key: "c".into() },
            Step::UnsetAll { key: "d".into() },
        ];
        let (kept, left) = stale_only(steps, |key| match key {
            "a" => vec![gone.clone()],
            "b" => vec![there.display().to_string()],
            "c" => vec!["relative.pem".to_owned()],
            _ => Vec::new(),
        });
        assert_eq!(kept, [Step::UnsetAll { key: "a".into() }]);
        // What stays is said, so an old CA left overriding the system's is not a mystery.
        assert_eq!(left, ["b", "c"]);
    }

    /// Bug this prevents: `--keep-helpers` leaving the helper a gea at another path wrote (an
    /// upgrade, a move from `./target/debug`), which git runs first and fails on every push;
    /// or removing another tool's helper while at it. Checked by git itself, whose regex
    /// dialect is the one that matters.
    #[test]
    fn a_gea_helper_names_the_executable_it_runs() {
        let path = |v: &str| gea_helper_path(v).map(|p| p.to_string_lossy().into_owned());
        assert_eq!(
            path("!/usr/local/bin/gea auth git-credential").as_deref(),
            Some("/usr/local/bin/gea")
        );
        assert_eq!(
            path(r"!'/home/o'\''neil/gea' auth git-credential").as_deref(),
            Some("/home/o'neil/gea")
        );
        assert_eq!(path("!gh auth git-credential"), None);
    }

    #[test]
    fn any_gea_helper_is_removed_and_no_other() {
        if gea_testenv::git().arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config");
        let git = |args: &[&str]| {
            gea_testenv::git().arg("config").arg("--file").arg(&file).args(args).output().unwrap()
        };
        let key = "credential.https://h.example.helper";
        let kept = [
            "!gh auth git-credential",
            "!/usr/bin/tea auth git-credential",
            "!/x/geax auth git-credential",
            "store",
        ];
        let gone = [
            "!/home/u/.cargo/bin/gea auth git-credential",
            "!'/a b/gea' auth git-credential",
            r"!'C:\Program Files\gea\gea.exe' auth git-credential",
            "!./target/debug/gea auth git-credential",
            r"!'/home/o'\''neil/bin/gea' auth git-credential",
        ];
        for value in kept.iter().chain(&gone) {
            assert!(git(&["--add", key, value]).status.success());
        }
        for value in &kept {
            assert!(gea_helper_path(value).is_none(), "{value} is not gea's");
        }
        for value in &gone {
            assert!(gea_helper_path(value).is_some(), "{value} is gea's");
        }
        assert!(git(&["--unset-all", key, ANY_GEA]).status.success());
        let left = String::from_utf8(git(&["--get-all", key]).stdout).unwrap();
        assert_eq!(left.lines().collect::<Vec<_>>(), kept, "{left}");
    }

    /// The same, against git itself: gh's helper and another tool's stay, gea's earlier entry
    /// and an empty reset entry go, and gea's is added last.
    #[test]
    fn keep_helpers_keeps_other_tools_helpers_in_a_real_git_config() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            gea_testenv::git().arg("-C").arg(dir.path()).args(args).output().unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        let key = "credential.https://git.example.org.helper";
        for value in ["", "!/usr/bin/gh auth git-credential", "store", H] {
            assert!(git(&["config", "--local", "--add", key, value]).status.success());
        }
        // The steps as `run_git` would run them, in this test's own repository: `run_git` itself
        // refuses to run in a unit test.
        let scope = ConfigScope::Local { dir: dir.path().to_owned(), chosen: true };
        for step in plan_alone(&entry("https://git.example.org"), HelperMode::AfterOthers) {
            let args = argv(&step, &scope);
            let out = git(&args.iter().map(String::as_str).collect::<Vec<_>>());
            let nothing_to_unset =
                matches!(step, Step::UnsetMatching { .. } | Step::UnsetAll { .. })
                    && out.status.code() == Some(5);
            assert!(out.status.success() || nothing_to_unset, "{step:?}: {out:?}");
        }
        let out = git(&["config", "--local", "--get-all", key]);
        let values: Vec<String> =
            String::from_utf8_lossy(&out.stdout).lines().map(str::to_owned).collect();
        assert_eq!(values, ["!/usr/bin/gh auth git-credential", "store", H]);
    }

    #[test]
    fn subpath_hosts_set_use_http_path() {
        let steps = plan_alone(&entry("https://example.org/gitea"), HelperMode::Sole);
        assert!(steps.contains(&Step::Set {
            key: "credential.https://example.org/gitea.useHttpPath".into(),
            value: "true".into(),
        }));
    }

    /// Bug this prevents: `GIT_DIR=~/.dotfiles gea auth setup-git --local` (no `--cwd`) writing
    /// nothing to that repository: git ran with `-C` the current directory and the repository
    /// variables removed, so it looked for a repository there. Only a checkout `--cwd` named is
    /// reached with `-C`, and only there are the variables dropped.
    #[test]
    fn local_scope_keeps_the_environment_unless_cwd_named_the_checkout() {
        let parts = |cmd: &Command| {
            let args: Vec<String> =
                cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            let removed = cmd.get_envs().filter(|(_, v)| v.is_none()).count();
            (args, removed)
        };
        let here = ConfigScope::Local { dir: PathBuf::from("/work/proj"), chosen: false };
        assert_eq!(parts(&git_for(&here)), (Vec::new(), 0));
        let named = ConfigScope::Local { dir: PathBuf::from("/work/proj"), chosen: true };
        let (args, removed) = parts(&git_for(&named));
        assert_eq!(args, ["-C", "/work/proj"]);
        assert!(removed > 0, "the repository variables are removed");
        assert_eq!(parts(&git_for(&ConfigScope::Global)), (Vec::new(), 0));
    }

    #[test]
    fn local_scope_runs_in_the_checkout_with_dash_c() {
        let scope = ConfigScope::Local { dir: PathBuf::from("/work/proj"), chosen: true };
        let steps = plan_alone(&entry("https://git.example.org"), HelperMode::Sole);
        assert!(argvs(&steps, &scope).iter().all(|a| a.starts_with("config --local ")));
        assert_eq!(scope_dir(&scope), Some(Path::new("/work/proj")));
        assert_eq!(scope_dir(&ConfigScope::Global), None);
    }

    #[test]
    fn ca_and_client_cert_are_written_for_git() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["ca.pem", "c.pem"] {
            std::fs::write(dir.path().join(f), "x").unwrap();
        }
        let mut e = entry("https://example.org/gitea");
        e.settings.ca_file =
            Some(gitea_core::config::PemPath::resolve(Path::new("ca.pem"), dir.path()).unwrap());
        e.settings.client_cert =
            Some(gitea_core::config::PemPath::resolve(Path::new("c.pem"), dir.path()).unwrap());
        let steps = plan_alone(&e, HelperMode::Sole);
        let ca = dir.path().join("ca.pem").display().to_string();
        let cert = dir.path().join("c.pem").display().to_string();
        for (key, value) in [
            ("http.https://example.org/gitea/.sslCAInfo", &ca),
            ("http.https://example.org/gitea/.sslCert", &cert),
            ("http.https://example.org/gitea/.sslKey", &cert),
        ] {
            assert!(
                steps.contains(&Step::Set { key: key.into(), value: value.clone() }),
                "{key}: {steps:?}"
            );
        }
        assert!(!steps.iter().any(|s| matches!(s, Step::UnsetAll { .. })), "all set: {steps:?}");
    }

    /// Bug this prevents: a CA or client certificate removed from the host lingering in git's
    /// configuration, so git keeps using a file that may be gone.
    #[test]
    fn tls_settings_the_host_no_longer_has_are_cleared() {
        let steps = plan_alone(&entry("https://example.org/gitea"), HelperMode::Sole);
        let cleared: Vec<String> = ["sslCAInfo", "sslCert", "sslKey"]
            .map(|k| format!("http.https://example.org/gitea/.{k}"))
            .into();
        for key in &cleared {
            assert!(steps.contains(&Step::UnsetAll { key: key.clone() }), "{key}: {steps:?}");
        }
        assert!(
            !steps.iter().any(|s| matches!(s, Step::Set { key, .. } if key.contains(".ssl"))),
            "nothing set for a host with no TLS settings: {steps:?}"
        );
        assert_eq!(
            argv(&Step::UnsetAll { key: cleared[0].clone() }, &ConfigScope::Global),
            ["config", "--global", "--unset-all", cleared[0].as_str()]
        );
    }

    /// Bug this prevents: a ca_file holding only the private CA written as git's whole bundle
    /// for the instance without a word, so a certificate chaining to a public CA, which gea
    /// accepts, fails in git with nothing saying why.
    #[test]
    fn a_ca_file_written_for_git_says_git_trusts_it_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ca.pem"), "x").unwrap();
        let mut e = entry("https://git.example.org");
        assert!(ca_note(&e).is_none());
        e.settings.ca_file =
            Some(gitea_core::config::PemPath::resolve(Path::new("ca.pem"), dir.path()).unwrap());
        let note = ca_note(&e).expect("a note for a ca_file");
        assert!(note.contains("alone") && note.contains("system"), "{note}");
    }

    /// Bug this prevents: `insecure` on one host turning certificate checks off in
    /// `~/.gitconfig`, for every program that reads it.
    #[test]
    fn insecure_host_writes_no_ssl_verify() {
        let mut e = entry("https://git.example.org");
        e.settings.insecure = Insecure::SkipVerification;
        let steps = plan_alone(&e, HelperMode::Sole);
        assert!(!argvs(&steps, &ConfigScope::Global).iter().any(|a| a.contains("sslVerify")));
        assert!(insecure_note(&e).is_some_and(|n| n.contains("config set ca_file")));
        assert!(insecure_note(&entry("https://git.example.org")).is_none());
    }

    /// The dry run reports exactly what `--local --keep-helpers` would run: `git config --local`
    /// in the checkout, removing only gea's earlier helper before adding it again.
    #[test]
    fn a_local_dry_run_withholds_local_git_config_in_the_checkout() {
        use crate::runtime::testing::{self, Seam};
        let fake = std::sync::Arc::new(gitea_core::http::FakeTransport::new());
        testing::install(Seam { transport: fake, git: crate::cmd::support::testing::checkout });
        let globals = GlobalOpts { dry_run: true, ..GlobalOpts::default() };
        crate::session::begin(&globals);
        let args = Args { all: false, local: true, keep_helpers: true };
        let result = run(&globals, &args);
        let withheld = crate::session::dry_run().map(|d| d.log().entries()).unwrap_or_default();
        testing::clear();
        crate::session::begin(&GlobalOpts::default());
        result.unwrap();
        let commands: Vec<(Option<PathBuf>, String)> = withheld
            .into_iter()
            .filter_map(|w| match w {
                Withheld::Command(c) => Some((c.dir, c.args.join(" "))),
                // `Withheld` is non-exhaustive; nothing but commands is expected here.
                _ => None,
            })
            .collect();
        // The helper's four; nothing stale to clear in a checkout that never had TLS settings.
        assert_eq!(commands.len(), 4, "{commands:?}");
        assert!(commands.iter().all(|(dir, _)| dir.is_some()), "{commands:?}");
        assert!(
            commands[0]
                .1
                .starts_with("config --local --unset-all credential.https://forge.test.helper "),
            "{commands:?}"
        );
        assert!(commands[2].1.ends_with("credential.https://forge.test.helper ^$"), "{commands:?}");
        assert!(
            commands[3]
                .1
                .starts_with("config --local --add credential.https://forge.test.helper !"),
            "{commands:?}"
        );
    }

    /// What `move_helpers` ran and said, for `git`.
    fn moved_with(git: &gitea_core::context::git::FakeGit) -> (Vec<Vec<String>>, Vec<String>) {
        let to = entry("https://git.example");
        let said = crate::cmd::support::testing::warnings(|| {
            move_helpers(git, &to, "http://git.example");
        });
        let ran = git.actions().into_iter().map(|a| a.argv).collect();
        (ran, said)
    }

    const GEA_HELPER: &str = "!/usr/bin/gea auth git-credential";

    /// Bug this prevents: a git older than 2.26, which refuses `--show-scope` (exit 129), taken
    /// for one with no helper set, so a moved host's helper entries stayed behind unsaid.
    #[test]
    fn a_git_without_show_scope_still_has_the_helper_moved() {
        use gitea_core::context::git::{FakeGit, GitOutput};
        let global = "file:/home/u/.gitconfig";
        let git = FakeGit::repo()
            .with_response(GitOutput::failure(129, "error: unknown option `show-scope'"))
            .with_response(GitOutput::success().with_stdout(format!("{global}\t{GEA_HELPER}\n")))
            .with_response(GitOutput::success().with_stdout(format!("{global}\t{GEA_HELPER}\n")))
            // No checkout's file; then the rename goes through.
            .with_response(GitOutput::failure(1, ""));
        let (ran, said) = moved_with(&git);
        let renamed = ran.iter().any(|a| a.iter().any(|w| w == "--rename-section"));
        assert!(renamed, "{ran:?}\n{said:?}");
        assert!(said.iter().any(|w| w.contains("moved")), "{said:?}");
        // And a git that can say nothing of where its helpers are: the command is said.
        let git = FakeGit::repo()
            .with_response(GitOutput::failure(129, "error: unknown option `show-scope'"))
            .with_response(GitOutput::failure(129, "error: unknown option `show-origin'"));
        let (_, said) = moved_with(&git);
        assert!(said.iter().any(|w| w.contains("gea auth setup-git --host")), "{said:?}");
    }

    /// Bug this prevents: a `--rename-section` git refused in the global file left unsaid.
    #[test]
    fn a_refused_rename_is_said_with_the_file_and_gits_words() {
        use gitea_core::context::git::{FakeGit, GitOutput};
        let global = "file:/home/u/.gitconfig";
        let git = FakeGit::repo()
            .with_response(
                GitOutput::success().with_stdout(format!("global\t{global}\t{GEA_HELPER}\n")),
            )
            .with_response(GitOutput::success().with_stdout(format!("{global}\t{GEA_HELPER}\n")))
            // No checkout's file, no `credential.<to>` section yet (either spelling), and the
            // rename refused.
            .with_response(GitOutput::failure(1, ""))
            .with_response(GitOutput::failure(1, ""))
            .with_response(GitOutput::failure(1, ""))
            .with_response(GitOutput::failure(255, "error: could not lock config file"));
        let (_, said) = moved_with(&git);
        let told = said
            .iter()
            .any(|w| w.contains("/home/u/.gitconfig") && w.contains("could not lock config file"));
        assert!(told, "{said:?}");
    }

    /// Bug this prevents: a TLS setting git refused to write for a moved host's new address
    /// left unsaid, so git could not reach it and nothing said why.
    #[test]
    fn a_refused_tls_setting_is_said_with_gits_words() {
        use gitea_core::context::git::{FakeGit, GitOutput};
        let global = "file:/home/u/.gitconfig";
        let git = FakeGit::repo()
            .with_response(
                GitOutput::success().with_stdout(format!("global\t{global}\t{GEA_HELPER}\n")),
            )
            .with_response(GitOutput::success().with_stdout(format!("{global}\t{GEA_HELPER}\n")))
            // No checkout's file, no `credential.<to>` section yet (either spelling), the
            // rename, a refused write.
            .with_response(GitOutput::failure(1, ""))
            .with_response(GitOutput::failure(1, ""))
            .with_response(GitOutput::failure(1, ""))
            .with_response(GitOutput::success())
            .with_response(GitOutput::failure(255, "error: could not lock config file"));
        let mut to = entry("https://git.example");
        let ca = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../gitea-core/tests/fixtures/tls/ca.pem");
        to.settings.ca_file =
            Some(gitea_core::config::PemPath::resolve(&ca, std::path::Path::new("/")).unwrap());
        let said = crate::cmd::support::testing::warnings(|| {
            move_helpers(&git, &to, "http://git.example");
        });
        let told = said.iter().any(|w| {
            w.contains("sslCAInfo")
                && w.contains("could not lock config file")
                && w.contains("gea auth setup-git --host")
        });
        assert!(told, "{said:?}");
    }

    /// Bug this prevents: a move into a section already there that failed partway leaving gea's
    /// helper added to the new section and still in the old one. What was added is taken back.
    #[test]
    fn a_move_that_fails_partway_takes_back_what_it_added() {
        let calls = std::cell::RefCell::new(Vec::<Vec<String>>::new());
        let file = |args: &[&str]| -> std::result::Result<String, String> {
            calls.borrow_mut().push(args.iter().map(|a| (*a).to_owned()).collect());
            match args {
                ["--get-regexp", ..] => Ok("credential.https://h.helper store\n".to_owned()),
                ["--get-all", key] if key.ends_with(".helper") && key.contains("http://h") => {
                    Ok(format!("\n{GEA_HELPER}\n"))
                }
                ["--get-all", key] if key.ends_with(".helper") => Ok("store\n".to_owned()),
                ["--get-all", key] if key.ends_with(".useHttpPath") => Ok("true\n".to_owned()),
                ["--replace-all", ..] => Err("error: could not lock config file".to_owned()),
                _ => Ok(String::new()),
            }
        };
        let e = move_in_file(&file, "http://h", "https://h").expect_err("refused partway");
        assert!(e.contains("could not lock"), "{e}");
        let calls = calls.into_inner();
        let added = calls.iter().any(|c| c.first().is_some_and(|a| a == "--add"));
        let taken_back = calls.iter().any(|c| {
            c.first().is_some_and(|a| a == "--unset-all")
                && c.get(1).is_some_and(|k| k == "credential.https://h.helper")
        });
        assert!(added && taken_back, "{calls:?}");
    }

    /// Bug this prevents: a warning that gea's helper could not be moved, where git cannot be
    /// started at all, so there is no git configuration and nothing to move.
    #[test]
    fn no_git_at_all_says_nothing() {
        use gitea_core::context::git::{GitIo, GitOutput, Remote};
        use std::ffi::OsString;
        use std::path::PathBuf;
        struct NoGit;
        impl GitCtx for NoGit {
            fn exec(&self, _: &[OsString], _: GitIo) -> gitea_core::Result<GitOutput> {
                Err(gitea_core::Error::new(gitea_core::ErrorKind::Usage(
                    "git is not installed".into(),
                )))
            }
            fn git_dir(&self) -> gitea_core::Result<Option<PathBuf>> {
                Ok(None)
            }
            fn remotes(&self) -> gitea_core::Result<Vec<Remote>> {
                Ok(Vec::new())
            }
            fn config_get(&self, _: &str) -> gitea_core::Result<Option<String>> {
                Ok(None)
            }
            fn config_get_regexp(&self, _: &str) -> gitea_core::Result<Vec<(String, String)>> {
                Ok(Vec::new())
            }
            fn config_set_local(&self, _: &str, _: &str) -> gitea_core::Result<()> {
                Ok(())
            }
            fn config_unset_local(&self, _: &str) -> gitea_core::Result<()> {
                Ok(())
            }
            fn current_branch(&self) -> gitea_core::Result<Option<String>> {
                Ok(None)
            }
            fn remote_head(&self, _: &str) -> gitea_core::Result<Option<String>> {
                Ok(None)
            }
        }
        let to = entry("https://git.example");
        let said = crate::cmd::support::testing::warnings(|| {
            move_helpers(&NoGit, &to, "http://git.example");
        });
        assert!(said.is_empty(), "{said:?}");
    }

    /// Bug this prevents: one warning a gea helper, where a file gea does not write holds two.
    #[test]
    fn a_file_with_two_gea_helpers_is_said_once() {
        use gitea_core::context::git::{FakeGit, GitOutput};
        let system = "file:/etc/gitconfig";
        let lines = format!(
            "system\t{system}\t{GEA_HELPER}\nsystem\t{system}\t!/opt/gea auth git-credential\n"
        );
        let git = FakeGit::repo()
            .with_response(GitOutput::success().with_stdout(lines))
            .with_response(GitOutput::failure(1, ""))
            .with_response(GitOutput::failure(1, ""));
        let (_, said) = moved_with(&git);
        assert_eq!(said.iter().filter(|w| w.contains("/etc/gitconfig")).count(), 1, "{said:?}");
    }
}
