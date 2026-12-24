//! Working out which repository, host, and login a command is about.
//!
//! The resolution order below is fixed, and every miss records an [`Attempt`] so that a
//! failure can *show its work*. "could not determine which repository to use" is a useless
//! message; "I checked -R, then $GEA_REPO, then git config, then 3 remotes, and here is what
//! each one said" is a message someone can act on.
//!
//! 1. `-R/--repo` — a [`RepoRef`], so `owner/name`, `host/owner/name`, or a URL. No git
//!    repository required, which is what makes `gea pr list -R other/repo` work from `$HOME`.
//! 2. `$GEA_REPO`, then `$GITEA_REPO`.
//! 3. Not inside a git work tree → [`ErrorKind::RepoNotResolved`] carrying the attempts.
//! 4. git config `remote.<name>.gea-resolved`, written by `gea repo set-default`.
//! 5. Remote-name scoring: `upstream` 3, `gitea` 2, `codeberg` 2, `origin` 1, everything
//!    else 0. Highest wins; a tie at the top is [`ErrorKind::AmbiguousRemote`].
//! 6. Remotes exist but none names a configured host →
//!    [`ErrorKind::RemoteHostUnknown`].
//!
//! # The host is decided here, and only here
//!
//! [`RepoContext::host`] is not decoration: it is the host the request is *sent to*, and the
//! caller must not resolve one of its own. `hosts.toml`'s `active` is the **last** resort, below
//! the checkout's own remotes, because a clone of `code.example/them/proj` is a statement about
//! which server the command is about — far more specific than a global default that was last
//! set by whichever `gea auth switch` ran most recently.
//!
//! Getting that order wrong is not a cosmetic bug. Resolving the *slug* from the remote and the
//! *host* from `active` sends `them/proj` to a server nobody named; the visible outcome is a
//! 404, and the invisible one — when that server happens to hold a repository of the same name
//! — is a confident, green answer about the wrong repository on the wrong instance.
//!
//! So the host precedence is:
//!
//! 1. `--host`, `$GEA_HOST`, `$GITEA_HOST` — the explicit instruments, and they win
//!    everywhere, including over a remote that names another host.
//! 2. A host named inside `-R`/`$GEA_REPO` (`host/owner/name` or a URL). Disagreeing with 1 is
//!    [`ErrorKind::Usage`] rather than a silent preference.
//! 3. The git remotes, via [`host_from_remotes`] — `gea-resolved` first, then remote-name
//!    scoring, the same walk and the same order this module uses for the repository.
//! 4. `active`, or the sole configured host.

pub mod git;
pub mod remote_url;

use crate::config::{Env, HostKey, HostPart, Hosts};
use crate::error::{Attempt, Error, ErrorKind, RemoteCandidate, Result, usage};
use crate::types::{RepoRef, RepoSlug};

pub use git::{FakeGit, GitCli, GitCtx, Remote};
pub use remote_url::{RemoteUrl, Resolution};

/// The git config key suffix `gea repo set-default` writes.
///
/// Namespaced per remote (`remote.origin.gea-resolved`) exactly as `gh` does with
/// `gh-resolved`, so both tools can coexist in one clone without fighting.
pub const RESOLVED_SUFFIX: &str = "gea-resolved";

/// The `gea-resolved` value meaning "this remote is the repository".
pub const RESOLVED_BASE: &str = "base";

/// The `gea-resolved` value meaning "the user said none of these remotes".
pub const RESOLVED_NONE: &str = "NONE";

/// `remote.<name>.gea-resolved`.
pub fn resolved_key(remote: &str) -> String {
    format!("remote.{remote}.{RESOLVED_SUFFIX}")
}

/// How much we prefer a remote by name.
///
/// `upstream` outranks `origin` so that in a fork checkout — the normal contributor setup —
/// `gea pr create` and `gea issue list` default to the upstream project rather than to the
/// contributor's own fork, which is where the pull request needs to go and where the issues
/// live. `gitea` and `codeberg` sit between them because a user who names a remote after
/// the forge is naming the canonical one.
pub fn remote_score(name: &str) -> u8 {
    match name {
        "upstream" => 3,
        "gitea" | "codeberg" => 2,
        "origin" => 1,
        _ => 0,
    }
}

/// The order remotes are considered in: highest [`remote_score`] first, then alphabetically.
///
/// Shared by [`resolve_repo`] and [`host_from_remotes`] precisely so the host and the
/// repository cannot be decided by two different remotes. Alphabetical second means a
/// `--debug` transcript is reproducible rather than dependent on git's output order.
fn by_preference(a: &Remote, b: &Remote) -> std::cmp::Ordering {
    remote_score(&b.name).cmp(&remote_score(&a.name)).then_with(|| a.name.cmp(&b.name))
}

/// The `gea-resolved` value that pins `owner/name` on the saved host `host`: `host/owner/name`,
/// which reads back whole, an instance installed under a path (`forge.test/gitea`) included,
/// since everything between the host and the last two segments is read as part of the host.
///
/// A host saved under a name that holds credentials is refused: shown masked, the pin would name
/// no host when read back, and written as saved it would put the password in git's config. The
/// refusal says how to save the instance under a name without them.
pub fn pin_value(host: &HostKey, owner: &str, name: &str) -> Result<String> {
    if host.holds_credentials() {
        return Err(usage(format!(
            "{host} is saved under a name with credentials in it, which a pin cannot name; log \
             in to it under its address without them ({}), then pin that",
            crate::error::render::command("auth login", Some("https://HOST"), None)
        )));
    }
    Ok(format!("{host}/{owner}/{name}"))
}

/// The host this checkout is on, or `None` when its remotes say nothing usable.
///
/// "Nothing usable" covers every shape that is not an answer: outside a work tree, no remotes,
/// remotes that are local paths, remotes on a host no `hosts.toml` entry matches, and a remote
/// the user opted out of with `gea repo set-default --none`. All of them return `Ok(None)`
/// rather than an error, because every caller has a documented fallback (`active`) and because
/// failing here would break `gea api user` inside an unrelated clone — a GitHub checkout is not
/// a reason for gea to stop working.
///
/// A `gea-resolved` pin answers first: `base` by its remote's instance, `host/owner/name` by the
/// host it names (a bare `owner/name` names no host, and the walk goes on). Then the first
/// remote, in resolution's order, that names one saved instance does. A remote on a hostname
/// several saved instances share, met before any that names one, is
/// [`ErrorKind::RemoteOnSeveralHosts`]: it says only that it is one of them, and guessing which
/// would act on another's repository. A remote written with `https://` for a host saved over
/// plain http is refused, as [`Hosts::over_https_only`] refuses it.
///
/// This reads the tree in the same order as [`resolve_repo`] and honours the same
/// `gea-resolved` override, so the two always name the same host.
pub fn host_from_remotes(hosts: &Hosts, git: &dyn GitCtx) -> Result<Option<HostKey>> {
    if git.git_dir()?.is_none() {
        return Ok(None);
    }
    let mut remotes = git.remotes()?;
    remotes.sort_by(by_preference);
    let keys = hosts.remote_targets();

    // `gea repo set-default` is the documented escape hatch, so it has to be able to move the
    // host as well as the repository.
    let configured = git.config_get_regexp(&format!(r"^remote\..*\.{RESOLVED_SUFFIX}$"))?;
    for remote in &remotes {
        let key = resolved_key(&remote.name);
        let Some((_, value)) = configured.iter().find(|(k, _)| *k == key) else {
            continue;
        };
        match value.trim() {
            // The user said "none of these remotes". Inferring a host from one of them anyway
            // would be re-asking the question they already answered.
            RESOLVED_NONE => return Ok(None),
            RESOLVED_BASE => {
                for url in remote.urls() {
                    if let Resolution::Matched { host, .. } = remote_url::resolve(url, &keys) {
                        hosts.over_https_only(url, host)?;
                        return hosts.lookup_seen(host.as_str()).map(Some);
                    }
                }
            }
            // `host/owner/name` names the host outright. A bare `owner/name` names only the
            // repository, so it is no answer to *this* question and the walk continues — which
            // is also what keeps this function from recursing back into `host_from_pref`.
            other => {
                if let Ok(r) = other.parse::<RepoRef>()
                    && let Some(h) = &r.host
                    && let Some(saved) = hosts.resolve(h)?
                {
                    return Ok(Some(saved.name.clone()));
                }
            }
        }
    }

    // In the order resolution reads them: the first remote that names an instance does. One on a
    // hostname several saved instances share, before any that names one plainly, says only that
    // it is one of them, and guessing which (the active one) would act on another's repository:
    // refused, as resolution refuses it.
    // A remote with one URL that names an instance plainly (a push URL beside an SSH fetch URL)
    // is on that one, whatever its other URL says. An ambiguous remote ranked as high as the
    // first plain one ties with it, and is refused, as resolution refuses it.
    // Remotes come best ranked first, so the first plain one's rank is the top, and an ambiguous
    // one met before it or ranked alike settles the question as resolution does: refused.
    let mut plain: Option<(u8, HostKey)> = None;
    for remote in &remotes {
        let score = remote_score(&remote.name);
        if plain.as_ref().is_some_and(|(top, _)| score < *top) {
            break;
        }
        let mut matched = None;
        let mut on_several = None;
        // Any URL of the remote that names an instance plainly makes it plain (no tie), every
        // URL looked at first.
        let mut plain_too = false;
        for url in remote.urls() {
            match remote_url::resolve(url, &keys) {
                // Past the first plain remote, a same-ranked one is looked at only for whether
                // it ties: its host is never the answer, so nothing about it can fail the command.
                Resolution::Matched { .. } if plain.is_some() => plain_too = true,
                Resolution::Matched { host, .. } => {
                    hosts.over_https_only(url, host)?;
                    matched = Some(hosts.lookup_seen(host.as_str())?);
                    break;
                }
                Resolution::Ambiguous { url, hosts: on } => {
                    on_several.get_or_insert_with(|| ambiguous_remote(&remote.name, &url, &on));
                }
                _ => {}
            }
        }
        match (matched, on_several) {
            (Some(host), _) => {
                plain.get_or_insert((score, host));
            }
            (None, Some(e)) if !plain_too => return Err(e),
            (None, _) => {}
        }
    }
    Ok(plain.map(|(_, host)| host))
}

/// Which rule produced a [`RepoContext`]. Surfaced by `--debug` and by
/// `gea repo set-default --view`, both of which exist to answer "why is gea talking to
/// *that* repository?".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoSource {
    /// `-R/--repo`.
    Flag,
    /// `$GEA_REPO` or `$GITEA_REPO`, named as the variable that actually answered — which may
    /// be an alias the environment accepts for either (`GITEA_CLI_REPO`).
    Env { var: String },
    /// git config `remote.<remote>.gea-resolved = <value>`.
    GitConfig { remote: String, value: String },
    /// Remote-name scoring picked this remote.
    Remote { remote: String, score: u8 },
    /// A pull request or run URL the command was given, which names its own repository and
    /// spoke for it where nothing named one outright.
    Url,
}

impl RepoSource {
    /// Whether the user named the repository for this command: `-R` or the environment. The one
    /// rule for a pasted pull request or run URL naming another repository: it contradicts these,
    /// and is refused; a `gea repo set-default` pin and the checkout's remotes are defaults,
    /// which the URL overrides.
    pub fn is_named(&self) -> bool {
        matches!(self, Self::Flag | Self::Env { .. })
    }
}

impl std::fmt::Display for RepoSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Flag => f.write_str("-R/--repo"),
            Self::Env { var } => write!(f, "${var}"),
            // The value as typed, masked: a URL there may hold a password, and this is printed
            // by `--debug` and `gea doctor`.
            Self::GitConfig { remote, value } => {
                let value = crate::types::masked(value);
                write!(f, "git config remote.{remote}.{RESOLVED_SUFFIX}={value}")
            }
            Self::Remote { remote, score } => write!(f, "remote {remote:?} (score {score})"),
            Self::Url => f.write_str("the URL"),
        }
    }
}

/// The resolved target of a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoContext {
    pub host: HostKey,
    /// `None` when the host has no login yet. Deliberately not an error here: a missing
    /// credential is the HTTP layer's problem to report, with its own remedy, and failing
    /// during *repository* resolution would print the wrong advice.
    pub login: Option<String>,
    pub slug: RepoSlug,
    pub source: RepoSource,
}

impl RepoContext {
    /// This repository as a follow-up command names it: `--host <saved name> -R owner/name`
    /// through [`command`](crate::error::render::command), so the advice reaches this
    /// instance from wherever it is pasted.
    pub fn repo_ref(&self) -> RepoRef {
        RepoRef { host: Some(self.host.to_string()), slug: self.slug.clone() }
    }

    /// `gea <words> --host <saved name> -R owner/name`: a command a hint names next for this
    /// repository, through [`command`](crate::error::render::command), so it reaches this
    /// repository on this instance from wherever it is pasted.
    pub fn command(&self, words: &str) -> String {
        self.command_with(words, &[]).to_string()
    }

    /// [`RepoContext::command`] for a command with operands the user named, which are quoted,
    /// and put behind `--` when one starts with `-`; see
    /// [`command_with`](crate::error::render::command_with). A flag to add goes through
    /// [`Command::flag`](crate::error::render::Command::flag).
    pub fn command_with(&self, words: &str, operands: &[&str]) -> crate::error::render::Command {
        crate::error::render::command_with(
            words,
            operands,
            Some(&self.host.to_string()),
            Some(&self.slug),
        )
    }
}

/// Command-line inputs to resolution. All optional; everything else comes from the
/// environment, git, and `hosts.toml`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ResolveOptions<'a> {
    pub repo: Option<&'a RepoRef>,
    pub host: Option<&'a str>,
    pub login: Option<&'a str>,
}

/// Requires a git work tree, for commands that genuinely cannot work without one
/// (`gea repo set-default`, `gea pr checkout`).
///
/// [`resolve_repo`] deliberately does *not* use this: it reports
/// [`ErrorKind::RepoNotResolved`] instead, because that variant carries the list of things it
/// tried, and "not a git repository" is only the last of them.
pub fn require_git_repo(git: &dyn GitCtx) -> Result<std::path::PathBuf> {
    git.git_dir()?.ok_or_else(|| Error::new(ErrorKind::NotAGitRepo))
}

/// The repository named outright for a command, and where: `-R`, `$GEA_REPO`/`$GITEA_REPO`, or
/// a `gea repo set-default owner/name` value. `None` when nothing names one, `set-default`'s
/// `base` (a choice of remote) and `NONE` included.
///
/// Reads no remote's URL, looks up no host and scores nothing, so a checkout that would not
/// resolve (an unknown host, two remotes alike, a remote on another instance than `--host`)
/// is simply not a name: for a command given a URL, which names its own repository and must
/// only agree with one named outright. A failure to read git is the same as nothing set.
pub fn named_repo(
    repo: Option<&RepoRef>,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<Option<(RepoSlug, RepoSource)>> {
    if let Some(r) = repo {
        return Ok(Some((r.slug.clone(), RepoSource::Flag)));
    }
    for var in ["GEA_REPO", "GITEA_REPO"] {
        if let Some(found) = env.lookup(var) {
            let r: RepoRef = found
                .value
                .parse()
                .map_err(|e| usage(format!("${} is not a repository: {e}", found.name)))?;
            return Ok(Some((r.slug, RepoSource::Env { var: found.name })));
        }
    }
    if !git.git_dir().is_ok_and(|d| d.is_some()) {
        return Ok(None);
    }
    let (Ok(remotes), Ok(configured)) =
        (git.remotes(), git.config_get_regexp(&format!(r"^remote\..*\.{RESOLVED_SUFFIX}$")))
    else {
        return Ok(None);
    };
    let mut ordered: Vec<&Remote> = remotes.iter().collect();
    ordered.sort_by(|a, b| by_preference(a, b));
    for remote in ordered {
        let key = resolved_key(&remote.name);
        let Some((_, value)) = configured.iter().find(|(k, _)| *k == key) else { continue };
        let value = value.trim();
        if value == RESOLVED_NONE || value == RESOLVED_BASE {
            return Ok(None);
        }
        return Ok(value.parse::<RepoRef>().ok().map(|r| {
            let source =
                RepoSource::GitConfig { remote: remote.name.clone(), value: value.to_owned() };
            (r.slug, source)
        }));
    }
    Ok(None)
}

/// Resolves the repository a command is about. See the module docs for the order.
pub fn resolve_repo(
    opts: &ResolveOptions<'_>,
    hosts: &Hosts,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<RepoContext> {
    let mut tried: Vec<Attempt> = Vec::new();

    // The host the user asked for, and where they asked for it — the label is needed so a
    // conflict can name both sides.
    // Labelled with the name the value was found under, which is not always the one asked for.
    let from_env = |key: &str| env.lookup(key).map(|v| (v.value, format!("${}", v.name)));
    let host_pref: Option<(String, String)> = opts
        .host
        .map(|h| (h.to_owned(), "--host".to_owned()))
        .or_else(|| from_env("GEA_HOST"))
        .or_else(|| from_env("GITEA_HOST"));

    // `--login` is what it says; the environment's user selects among the host's saved logins,
    // and leaves the host's own where it names none, as the runtime reads it.
    let login_pref: Option<LoginPref> = opts
        .login
        .map(|u| LoginPref::Named(u.to_owned()))
        .or_else(|| crate::config::env_user(env).map(|v| LoginPref::FromEnv(v.value)));

    // ---------------------------------------------------------------- 1. -R/--repo
    if let Some(r) = opts.repo {
        // A host inside `-R` is looked up as typed, as `--host` is ([`Hosts::lookup`]): exactly a
        // saved name selects that entry, any other spelling of an instance saved twice is refused.
        let host = match (&r.host, &host_pref) {
            (Some(from_flag), Some((from_host, label))) => {
                let a = HostKey::parse(from_flag)?;
                let b = HostKey::parse(from_host)?;
                if a != b {
                    // Silently preferring one would send the request to a host the user did
                    // not name, which for a destructive command is unacceptable.
                    return Err(usage(format!(
                        "-R names host {a}, but {label} says {b}; they must agree, so drop \
                         one of them"
                    )));
                }
                // One instance: the entry is the one `--host` spells, as the runtime that builds
                // the client reads it, so the repository and the client share credentials. `-R`
                // is looked up too, for what it says of the scheme: one written with https is
                // never reached over a plain-http entry.
                hosts.lookup(from_flag)?;
                hosts.lookup(from_host)?
            }
            (Some(from_flag), None) => hosts.lookup(from_flag)?,
            // Both arms go through `host_from_pref`, so `-R owner/name` inside a checkout picks
            // up that checkout's host instead of `active`.
            (None, _) => host_from_pref(hosts, &host_pref, git, env)?,
        };
        return finish(hosts, host, login_pref.as_ref(), r.slug.clone(), RepoSource::Flag);
    }
    tried.push(Attempt::new("-R/--repo", "not given"));

    // ------------------------------------------------------- 2. $GEA_REPO, $GITEA_REPO
    for (var, label) in [("GEA_REPO", "$GEA_REPO"), ("GITEA_REPO", "$GITEA_REPO")] {
        let Some(found) = env.lookup(var) else {
            tried.push(Attempt::new(label, "not set"));
            continue;
        };
        let r: RepoRef = found
            .value
            .parse()
            .map_err(|e| usage(format!("${} is not a repository: {e}", found.name)))?;
        let host = match &r.host {
            Some(h) => agreeing(hosts, h, &format!("${}", found.name), &host_pref)?,
            None => host_from_pref(hosts, &host_pref, git, env)?,
        };
        return finish(
            hosts,
            host,
            login_pref.as_ref(),
            r.slug,
            RepoSource::Env { var: found.name },
        );
    }

    // -------------------------------------------------------------- 3. a git work tree?
    if git.git_dir()?.is_none() {
        tried.push(Attempt::new(
            "git work tree",
            "not inside one, so there are no remotes to inspect",
        ));
        return Err(Error::new(ErrorKind::RepoNotResolved { tried }));
    }

    let remotes = git.remotes()?;
    // Highest score first, then alphabetically, so the order this walks in is deterministic
    // and a `--debug` transcript is reproducible.
    let mut ordered: Vec<&Remote> = remotes.iter().collect();
    ordered.sort_by(|a, b| by_preference(a, b));

    // ------------------------------------------- 4. remote.<name>.gea-resolved
    let configured = git.config_get_regexp(&format!(r"^remote\..*\.{RESOLVED_SUFFIX}$"))?;
    let named_host = match &host_pref {
        Some((h, _)) => Some(hosts.lookup(h)?),
        None => None,
    };
    'pinned: for remote in &ordered {
        let key = resolved_key(&remote.name);
        let Some((_, value)) = configured.iter().find(|(k, _)| *k == key) else {
            continue;
        };
        let value = value.trim();

        if value == RESOLVED_NONE {
            // The user explicitly said "none of these remotes". Stop, rather than falling
            // through to scoring and re-asking the question they already answered.
            tried.push(Attempt::new(
                "git config gea-resolved",
                format!(
                    "{key} is {RESOLVED_NONE}: you opted out for this remote. Pass \
                     -R owner/name, or run `gea repo set-default` to choose one"
                ),
            ));
            return Err(Error::new(ErrorKind::RepoNotResolved { tried }));
        }

        if value == RESOLVED_BASE {
            // This remote *is* the repository, so its URL is authoritative.
            let keys = hosts.remote_targets();
            let mut seen_host: Option<RemoteUrl> = None;
            for url in remote.urls() {
                match remote_url::resolve(url, &keys) {
                    Resolution::Matched { host, slug } => {
                        // A remote pinned with `set-default` on another instance than `--host`
                        // names is no answer for it: the remotes on that one are scored below.
                        if let Some(named) = &named_host
                            && !(named == host || named.same_host(host.as_str(), HostPart::Site))
                        {
                            continue 'pinned;
                        }
                        hosts.over_https_only(url, host)?;
                        return finish(
                            hosts,
                            // `--host` still wins: one `Client` speaks to one host, and that
                            // host is whatever the user named explicitly.
                            explicit_or(hosts, &host_pref, host, &remote.name)?,
                            login_pref.as_ref(),
                            slug,
                            RepoSource::GitConfig {
                                remote: remote.name.clone(),
                                value: value.to_owned(),
                            },
                        );
                    }
                    Resolution::UnknownHost { url } => {
                        seen_host.get_or_insert(url);
                    }
                    // `--host` says which of the instances it is on; else none is chosen.
                    Resolution::Ambiguous { url: seen, hosts: on } => {
                        let Some(Resolution::Matched { host, slug }) =
                            settled_by(hosts, named_host.as_ref(), &on, url)
                        else {
                            // On none of `--host`'s: no answer for it; the remotes on it are
                            // scored below. With nothing named, it is on either.
                            if named_host.is_some() {
                                continue 'pinned;
                            }
                            return Err(ambiguous_remote(&remote.name, &seen, &on));
                        };
                        hosts.over_https_only(url, host)?;
                        return finish(
                            hosts,
                            host.clone(),
                            login_pref.as_ref(),
                            slug,
                            RepoSource::GitConfig {
                                remote: remote.name.clone(),
                                value: value.to_owned(),
                            },
                        );
                    }
                    Resolution::NotARepoPath { .. } | Resolution::Unparseable => continue,
                }
            }
            if let Some(url) = seen_host {
                return Err(remote_host_unknown(hosts, &remote.name, &url));
            }
            tried.push(Attempt::new(
                "git config gea-resolved",
                format!(
                    "{key} is `{RESOLVED_BASE}`, but {}'s URL is not a repository URL",
                    remote.name
                ),
            ));
            continue;
        }

        // `owner/name` or `host/owner/name`, used verbatim — no URL parsing at all, which is
        // exactly why `set-default` is the documented escape hatch for SSH aliases and for
        // any URL shape this parser gets wrong.
        let r: RepoRef = value.parse().map_err(|e| {
            usage(format!(
                "git config {key} is {value:?}, which is not `{RESOLVED_BASE}`, \
                 `{RESOLVED_NONE}`, `owner/name`, or `host/owner/name`: {e}"
            ))
        })?;
        let host = match &r.host {
            Some(h) => agreeing(hosts, h, &format!("git config {key}"), &host_pref)?,
            // A pin with no host is this checkout's choice of repository, on the instance its
            // remotes are on. With `--host`, some remote must be on that instance, as scoring
            // requires: reading the pin on another one acts on whatever repository has that
            // name there.
            None => {
                if let (Some(named), Some((_, label))) = (&named_host, &host_pref) {
                    let keys = hosts.remote_targets();
                    let is_named = |host: &HostKey| {
                        host == named || named.same_host(host.as_str(), HostPart::Site)
                    };
                    // A remote on a hostname several saved instances share is on `named` when it
                    // is one of them: `--host` says which.
                    let on_named =
                        ordered.iter().flat_map(|r| r.urls()).any(|url| match remote_url::resolve(
                            url, &keys,
                        ) {
                            Resolution::Matched { host, .. } => is_named(host),
                            Resolution::Ambiguous { hosts: on, .. } => {
                                on.iter().any(|h| is_named(h))
                            }
                            _ => false,
                        });
                    if !on_named {
                        return Err(usage(format!(
                            "git config {key} pins {value}, but no remote of this checkout is on \
                             {named}, which {label} names; they must agree. Pass -R \
                             {named}/owner/name for a repository on {named}, or drop {label}"
                        )));
                    }
                }
                host_from_pref(hosts, &host_pref, git, env)?
            }
        };
        return finish(
            hosts,
            host,
            login_pref.as_ref(),
            r.slug,
            RepoSource::GitConfig { remote: remote.name.clone(), value: value.to_owned() },
        );
    }
    tried.push(Attempt::new("git config gea-resolved", "not set on any remote"));

    // ------------------------------------------------------ 5. and 6. remote-name scoring
    let keys = hosts.remote_targets();
    let mut matched: Vec<(u8, &Remote, &HostKey, RepoSlug, &str)> = Vec::new();
    let mut unknown: Option<(&str, RemoteUrl)> = None;
    // Remotes on a hostname several instances share, with their score: refused only when one
    // would be the remote chosen, below.
    let mut ambiguous: Vec<(u8, &str, RemoteUrl, Vec<&HostKey>)> = Vec::new();

    for remote in &ordered {
        for url in remote.urls() {
            match remote_url::resolve(url, &keys) {
                Resolution::Matched { host, slug } => {
                    matched.push((remote_score(&remote.name), remote, host, slug, url));
                    break;
                }
                Resolution::UnknownHost { url } => {
                    // Remember the first (highest-scoring) unconfigured host, so the error
                    // names the remote the user most likely meant.
                    if unknown.is_none() {
                        unknown = Some((&remote.name, url));
                    }
                }
                // A remote on a hostname several instances share says nothing of which: never
                // the first of them, whose writes would land on the other. `--host` says which.
                Resolution::Ambiguous { url: seen, hosts: on } => {
                    match settled_by(hosts, named_host.as_ref(), &on, url) {
                        Some(Resolution::Matched { host, slug }) => {
                            matched.push((remote_score(&remote.name), remote, host, slug, url));
                            break;
                        }
                        _ => ambiguous.push((remote_score(&remote.name), &remote.name, seen, on)),
                    }
                }
                // Skip rather than fail: a local-path remote, or a `file://` mirror, is not
                // an error, it is just not a forge.
                Resolution::NotARepoPath { .. } | Resolution::Unparseable => {}
            }
        }
    }

    // An ambiguous remote that would be chosen (no other remote names a repository, or none
    // outranks it) is refused, naming the instances; one outranked is passed over. With
    // `--host`, only the remotes on that instance are candidates, and it settled the others.
    // A remote another of whose URLs names an instance plainly is on that one, not ambiguous.
    ambiguous.retain(|(_, name, ..)| !matched.iter().any(|(_, remote, ..)| remote.name == **name));
    let outranking = matched.iter().map(|(s, ..)| *s).max();
    if host_pref.is_none()
        && let Some((_, remote, url, on)) = ambiguous
            .iter()
            .filter(|(s, ..)| outranking.is_none_or(|top| *s >= top))
            .max_by_key(|(s, ..)| *s)
    {
        return Err(ambiguous_remote(remote, url, on));
    }

    if matched.is_empty() {
        if let Some((remote, url)) = unknown {
            return Err(remote_host_unknown(hosts, remote, &url));
        }
        tried.push(Attempt::new(
            "git remotes",
            if remotes.is_empty() {
                "this repository has no remotes".to_owned()
            } else {
                format!(
                    "none of {} named a repository on a known host",
                    remotes.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
                )
            },
        ));
        return Err(Error::new(ErrorKind::RepoNotResolved { tried }));
    }

    // `--host` names the instance: only the remotes on it are candidates, scored among
    // themselves, so a fork whose `upstream` is on another instance than its `origin` resolves
    // to whichever remote `--host` names. None on it is a contradiction, refused naming both.
    if let Some((h, label)) = &host_pref {
        let named = hosts.lookup(h)?;
        let on = |host: &HostKey| *host == named || named.same_host(host.as_str(), HostPart::Site);
        if !matched.iter().any(|(_, _, host, ..)| on(host)) {
            let (_, remote, host, ..) = &matched[0];
            return Err(usage(format!(
                "this checkout's remote {} is a repository on {host}, but {label} says {named}, \
                 and no remote is on {named}; they must agree. Pass -R owner/name for a \
                 repository on {named}, or drop {label}",
                remote.name
            )));
        }
        matched.retain(|(_, _, host, ..)| on(host));
    }

    let top = matched.iter().map(|(s, ..)| *s).max().unwrap_or(0);
    let at_top: Vec<&(u8, &Remote, &HostKey, RepoSlug, &str)> =
        matched.iter().filter(|(s, ..)| *s == top).collect();

    if at_top.len() > 1 {
        // Two equally-plausible remotes. Guessing would silently operate on the wrong
        // repository, so name them all and let `gea repo set-default` settle it.
        return Err(Error::new(ErrorKind::AmbiguousRemote {
            candidates: at_top
                .iter()
                .map(|(_, remote, host, slug, _)| RemoteCandidate {
                    remote: remote.name.clone(),
                    host: host.to_string(),
                    slug: slug.to_string(),
                })
                .collect(),
        }));
    }

    let (score, remote, host, slug, url) = at_top[0];
    // A remote written with https names the instance over TLS, which a plain-http entry is not.
    hosts.over_https_only(url, host)?;
    finish(
        hosts,
        explicit_or(hosts, &host_pref, host, &remote.name)?,
        login_pref.as_ref(),
        slug.clone(),
        RepoSource::Remote { remote: remote.name.clone(), score: *score },
    )
}

/// [`ErrorKind::RemoteHostUnknown`] for `remote`, whose `url` matched no configured host. An
/// SSH remote with exactly one host configured is most likely an `~/.ssh/config` alias for it,
/// so the error names that host for the `ssh_host` remedy.
fn remote_host_unknown(hosts: &Hosts, remote: &str, url: &RemoteUrl) -> Error {
    let ssh_alias_for = match hosts.hosts() {
        [only] if url.is_ssh_like() => Some(only.name.to_string()),
        _ => None,
    };
    Error::new(ErrorKind::RemoteHostUnknown {
        remote: remote.to_owned(),
        host: url.authority(),
        ssh_alias_for,
    })
}

/// `url`, a remote [`Resolution::Ambiguous`] among the saved instances `on`, resolved on
/// `named` (`--host`, or the environment's host) when that is one of them; `None` when nothing
/// names one of them.
fn settled_by<'a>(
    hosts: &'a Hosts,
    named: Option<&HostKey>,
    on: &[&HostKey],
    url: &str,
) -> Option<Resolution<'a>> {
    let named = named.filter(|n| on.contains(n))?;
    let target = hosts.remote_target(named)?;
    Some(remote_url::resolve(url, &[target]))
}

/// The refusal for `remote`, an SSH remote whose `url` is on a hostname the saved instances
/// `on` share ([`Resolution::Ambiguous`]), naming them and the ways to say which.
pub fn ambiguous_remote(remote: &str, url: &RemoteUrl, on: &[&HostKey]) -> Error {
    Error::new(ErrorKind::RemoteOnSeveralHosts {
        remote: remote.to_owned(),
        endpoint: url.authority(),
        hosts: on.iter().map(|k| k.to_string()).collect(),
    })
}

/// The host a remote's URL named, which an explicit `--host`/env preference must agree with.
///
/// The repository is the remote's, on the instance the remote is on. Reading its `owner/name` on
/// another instance `--host` named would act on whatever repository has that name there, and
/// leaving [`RepoContext::host`] at the remote's while the client talked to `--host`'s is the
/// disagreement this module exists to prevent: so the two must name one instance, or the
/// command is refused, naming both.
fn explicit_or(
    hosts: &Hosts,
    pref: &Option<(String, String)>,
    matched: &HostKey,
    remote: &str,
) -> Result<HostKey> {
    match pref {
        Some((h, label)) => {
            let named = hosts.lookup(h)?;
            if named == *matched || named.same_host(matched.as_str(), HostPart::Site) {
                return Ok(named);
            }
            Err(usage(format!(
                "this checkout's remote {remote} is a repository on {matched}, but {label} says \
                 {named}; they must agree. Pass -R owner/name for a repository on {named}, or \
                 drop {label}"
            )))
        }
        // Matched from a remote, which names the instance: refused when it is saved twice.
        None => hosts.lookup_seen(matched.as_str()),
    }
}

/// The saved host `named`, a host a repository value names (`$GEA_REPO`, a git config default),
/// which an explicit `--host`/env preference must agree with: one names the instance and the
/// other the repository, and reading the repository's `owner/name` on the other instance would
/// act on whatever repository has that name there. `what` names the value, for the refusal.
fn agreeing(
    hosts: &Hosts,
    named: &str,
    what: &str,
    pref: &Option<(String, String)>,
) -> Result<HostKey> {
    let theirs = hosts.lookup(named)?;
    match pref {
        Some((h, label)) => {
            let ours = hosts.lookup(h)?;
            if ours == theirs || ours.same_host(theirs.as_str(), HostPart::Site) {
                return Ok(ours);
            }
            Err(usage(format!(
                "{what} names a repository on {theirs}, but {label} says {ours}; they must \
                 agree, so drop one of them"
            )))
        }
        None => Ok(theirs),
    }
}

/// The host to use when the repository itself did not name one: the `--host`/env preference if
/// given, then the checkout's own remotes, and only then `active`.
///
/// The middle step is the one that is easy to leave out, and leaving it out is the bug this
/// module's docs describe: `gea pr list -R them/sibling` typed inside a clone of
/// `code.example/me/proj` means the sibling repository *on this server*, not the same path on
/// whichever host `gea auth switch` last made active.
fn host_from_pref(
    hosts: &Hosts,
    pref: &Option<(String, String)>,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Result<HostKey> {
    match pref {
        Some((h, _)) => hosts.lookup(h),
        None => match host_from_remotes(hosts, git)? {
            Some(key) => Ok(key),
            None => hosts.resolve_host(None, env),
        },
    }
}

/// The login a command asked for, as [`finish`] reads it.
#[derive(Debug, Clone)]
enum LoginPref {
    /// `--login`: one that does not exist is a usage error.
    Named(String),
    /// `GEA_USER`/`GITEA_USER`: selects among the host's saved logins, and leaves the host's own
    /// where it names none (a variable set for another instance, a CI job's token).
    FromEnv(String),
}

/// Validates the host and attaches a login.
fn finish(
    hosts: &Hosts,
    host: HostKey,
    login: Option<&LoginPref>,
    slug: RepoSlug,
    source: RepoSource,
) -> Result<RepoContext> {
    // The saved host, under the name its credentials are filed under, however `host` spells it.
    let host = hosts.lookup(host.as_str())?;
    // An explicitly requested login that does not exist is a usage error; an absent default
    // is not, because the auth layer reports that far better than we can here.
    let login = match login {
        Some(LoginPref::Named(u)) => Some(hosts.resolve_login(&host, Some(u))?),
        Some(LoginPref::FromEnv(u)) => {
            hosts.saved_login(&host, u).or_else(|| hosts.resolve_login(&host, None).ok())
        }
        None => hosts.resolve_login(&host, None).ok(),
    };
    Ok(RepoContext { host, login, slug, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `--debug` and `gea doctor` printing the password of a URL saved as the
    /// resolved repository, as they name where the repository came from.
    #[test]
    fn a_resolved_url_is_named_without_its_password() {
        let source = RepoSource::GitConfig {
            remote: "origin".into(),
            value: "https://ada:s3cret@forge.test/o/r".into(),
        };
        let shown = source.to_string();
        assert!(!shown.contains("s3cret"), "{shown}");
        assert!(shown.contains("forge.test/o/r"), "{shown}");
        let source = RepoSource::GitConfig {
            remote: "origin".into(),
            value: "ada:s3cret@forge.test/o/r".into(),
        };
        assert!(!source.to_string().contains("s3cret"), "{source}");
    }
    use crate::config::{InstanceKey, MapEnv};

    fn hosts_with(inputs: &[&str]) -> Hosts {
        let mut h = Hosts::empty_at(std::path::Path::new("/nonexistent/hosts.toml"));
        for i in inputs {
            let key = h.add_host(i).unwrap().name.clone();
            h.add_login(&key, "me", None, vec![], None).unwrap();
        }
        h
    }

    fn resolve(
        git: &dyn GitCtx,
        hosts: &Hosts,
        env: &MapEnv,
        opts: ResolveOptions<'_>,
    ) -> Result<RepoContext> {
        resolve_repo(&opts, hosts, git, env)
    }

    /// Bug this prevents: an SSH remote on a hostname two saved instances share refusing the
    /// whole resolution though another remote, the one that would be chosen, names its
    /// repository plainly; and `--host`, which says which instance, not settling it.
    #[test]
    fn an_ambiguous_remote_refuses_only_when_it_would_be_chosen() {
        let hosts = hosts_with(&["https://h.example:3000", "https://h.example:4000"]);
        // `upstream`, plain, outranks `origin`, ambiguous.
        let git = FakeGit::repo()
            .with_remote("origin", "git@h.example:me/r.git")
            .with_remote("upstream", "https://h.example:3000/o/r.git");
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!((ctx.host.as_str(), ctx.slug.to_string().as_str()), ("h.example:3000", "o/r"));
        // `origin`, ambiguous, outranks `mirror`: it would be chosen, and is refused.
        let git = FakeGit::repo()
            .with_remote("origin", "git@h.example:me/r.git")
            .with_remote("mirror", "https://h.example:3000/o/r.git");
        let e = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. }), "{e}");
        // `--host` says which instance the ambiguous one is on.
        let git = FakeGit::repo().with_remote("origin", "git@h.example:me/r.git");
        let opts = ResolveOptions { host: Some("h.example:4000"), ..Default::default() };
        let ctx = resolve(&git, &hosts, &MapEnv::new(), opts).unwrap();
        assert_eq!((ctx.host.as_str(), ctx.slug.to_string().as_str()), ("h.example:4000", "me/r"));
    }

    /// Bug this prevents: a remote whose fetch URL is on a hostname two instances share but
    /// whose push URL names one plainly refused as ambiguous, though the remote says which
    /// instance it is on. Its plain URL decides, for the repository and for the host alike.
    #[test]
    fn a_remote_with_one_plain_url_is_not_ambiguous() {
        let hosts = hosts_with(&["https://h.example:3000", "https://h.example:4000"]);
        let git = FakeGit::repo().with_split_remote(
            "origin",
            "git@h.example:o/r.git",
            "https://h.example:4000/o/r.git",
        );
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!((ctx.host.as_str(), ctx.slug.to_string().as_str()), ("h.example:4000", "o/r"));
        let host = host_from_remotes(&hosts, &git).unwrap();
        assert_eq!(host.as_ref().map(HostKey::as_str), Some("h.example:4000"));
    }

    /// Bug this prevents: `-R o/r`, a repository named without its host, in a checkout whose
    /// remote may be on either of two saved instances, looked up on the active one, a guess:
    /// `repo delete o/r` deleted that one's. It is refused as the remote is; `--host` settles
    /// it, and so does a host named in the repository.
    #[test]
    fn a_repository_named_without_its_host_is_not_guessed_onto_one() {
        let mut hosts = hosts_with(&["https://h.example:3000", "https://h.example:4000"]);
        hosts.set_active(&HostKey::parse("h.example:3000").unwrap()).unwrap();
        let git = FakeGit::repo().with_remote("origin", "git@h.example:o/r.git");
        let r: RepoRef = "o/r".parse().unwrap();
        let opts = ResolveOptions { repo: Some(&r), ..Default::default() };
        let e = resolve(&git, &hosts, &MapEnv::new(), opts).unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. }), "{e}");
        let opts =
            ResolveOptions { repo: Some(&r), host: Some("h.example:4000"), ..Default::default() };
        let ctx = resolve(&git, &hosts, &MapEnv::new(), opts).unwrap();
        assert_eq!(ctx.host.as_str(), "h.example:4000");
        let named: RepoRef = "h.example:4000/o/r".parse().unwrap();
        let opts = ResolveOptions { repo: Some(&named), ..Default::default() };
        assert_eq!(
            resolve(&git, &hosts, &MapEnv::new(), opts).unwrap().host.as_str(),
            "h.example:4000"
        );
        // Outside a checkout, the active host is no guess: nothing here says otherwise.
        let opts = ResolveOptions { repo: Some(&r), ..Default::default() };
        let ctx = resolve(&FakeGit::not_a_repo(), &hosts, &MapEnv::new(), opts).unwrap();
        assert_eq!(ctx.host.as_str(), "h.example:3000");
    }

    /// Bug this prevents: `--host` failing to settle a checkout whose SSH remote two saved
    /// instances share once a pin without a host was set, the way out the refusal names: the
    /// remote on either was taken for one on neither. And a `base` pin on such a remote, with
    /// `--host` naming a third instance, refused as ambiguous rather than passed over.
    #[test]
    fn host_settles_a_tied_checkout_with_a_pin() {
        let hosts =
            hosts_with(&["https://h.example:3000", "https://h.example:4000", "https://x.example"]);
        let git = FakeGit::repo()
            .with_remote("origin", "git@h.example:me/r.git")
            .with_config(&resolved_key("origin"), "o/r");
        let opts = ResolveOptions { host: Some("h.example:4000"), ..Default::default() };
        let ctx = resolve(&git, &hosts, &MapEnv::new(), opts).unwrap();
        assert_eq!((ctx.host.as_str(), ctx.slug.to_string().as_str()), ("h.example:4000", "o/r"));
        let git = FakeGit::repo()
            .with_remote("origin", "git@h.example:me/r.git")
            .with_config(&resolved_key("origin"), RESOLVED_BASE);
        let opts = ResolveOptions { host: Some("x.example"), ..Default::default() };
        let e = resolve(&git, &hosts, &MapEnv::new(), opts).unwrap_err();
        assert!(!matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. }), "{e}");
    }

    /// Bug this prevents: a pin written for a host saved under a name that holds credentials
    /// (`https://me:pw@h.example`) with the name as shown, masked, which names no host when read
    /// back, or as saved, which puts the password in git's config. Such a host is not pinned; the
    /// refusal says how to save it under a name without them.
    #[test]
    fn a_host_named_with_credentials_is_never_pinned() {
        // As an older gea saved such a name, kept as written.
        let key = HostKey::saved("https://me:s3/pw@h.example:3000");
        assert!(key.holds_credentials(), "{key:?}");
        let e = pin_value(&key, "o", "r").unwrap_err().to_string();
        assert!(!e.contains("s3/pw"), "{e}");
        assert!(e.contains("auth login"), "{e}");
        let plain = HostKey::parse("h.example:3000").unwrap();
        assert_eq!(pin_value(&plain, "o", "r").unwrap(), "h.example:3000/o/r");
    }

    /// Bug this prevents: a pin naming an instance installed under a path (`forge.test/gitea`)
    /// read back as the root instance on that host, so the checkout's writes went there. A pin
    /// names its instance whole, beside one at the root, and the host is found alike from the
    /// pin and from the remotes.
    #[test]
    fn a_pin_names_an_instance_under_a_path_whole() {
        let hosts = hosts_with(&["https://forge.test", "https://forge.test/gitea"]);
        for (pinned, at) in [("forge.test/gitea", "forge.test/gitea"), ("forge.test", "forge.test")]
        {
            let pin =
                crate::context::pin_value(&HostKey::parse(pinned).unwrap(), "o", "r").unwrap();
            let git = FakeGit::repo()
                .with_remote("origin", "git@forge.test:o/r.git")
                .with_config(&resolved_key("origin"), &pin);
            let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
            assert_eq!((ctx.host.as_str(), ctx.slug.to_string().as_str()), (at, "o/r"), "{pin}");
            let host = host_from_remotes(&hosts, &git).unwrap();
            assert_eq!(host.as_ref().map(HostKey::as_str), Some(at), "{pin}");
        }
        // A pin written as an older gea wrote it still reads.
        let git = FakeGit::repo()
            .with_remote("origin", "git@forge.test:o/r.git")
            .with_config(&resolved_key("origin"), "forge.test/gitea/o/r");
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "forge.test/gitea");
    }

    /// Bug this prevents: resolution reading the environment's user its own way: an empty
    /// `GEA_USER` taken for a name, and `gt`'s `GITEA_CLI_USER` not read, where the runtime reads
    /// both as its credential is chosen. One reading serves both.
    #[test]
    fn the_environment_user_is_read_as_the_runtime_reads_it() {
        let mut hosts = hosts_with(&["git.example.org"]);
        let key = HostKey::parse("git.example.org").unwrap();
        hosts.add_login(&key, "bob", None, vec![], None).unwrap();
        let git = FakeGit::repo().with_remote("origin", "https://git.example.org/o/r.git");
        let env = MapEnv::new().with("GEA_USER", "").with("GITEA_CLI_USER", "bob");
        let ctx = resolve(&git, &hosts, &env, ResolveOptions::default()).unwrap();
        assert_eq!(ctx.login.as_deref(), Some("bob"));
        // In any case, as Gitea's logins are, and as the runtime finds it.
        let env = MapEnv::new().with("GEA_USER", "BOB");
        let ctx = resolve(&git, &hosts, &env, ResolveOptions::default()).unwrap();
        assert_eq!(ctx.login.as_deref(), Some("bob"));
    }

    #[test]
    fn fork_checkout_defaults_to_upstream() {
        // The scoring rule's whole purpose: in a fork, a pull request belongs to the
        // upstream project, not to the contributor's own copy. Getting this backwards means
        // every `gea pr create` opens a PR against the fork.
        let git = FakeGit::repo()
            .with_remote("origin", "https://git.example.org/me/fork.git")
            .with_remote("upstream", "https://git.example.org/them/proj.git");
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "them/proj");
        assert_eq!(ctx.source, RepoSource::Remote { remote: "upstream".into(), score: 3 });
        assert_eq!(ctx.login.as_deref(), Some("me"));
    }

    #[test]
    fn origin_wins_over_an_unrecognised_name() {
        let git = FakeGit::repo()
            .with_remote("origin", "https://git.example.org/me/proj.git")
            .with_remote("mirror", "https://git.example.org/backup/proj.git");
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "me/proj");
    }

    #[test]
    fn a_tie_at_the_top_is_ambiguous() {
        // Two zero-score remotes: guessing would silently target the wrong repository.
        let git = FakeGit::repo()
            .with_remote("alpha", "https://git.example.org/a/x.git")
            .with_remote("beta", "https://git.example.org/b/x.git");
        let hosts = hosts_with(&["git.example.org"]);
        let err = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        match &*err.kind {
            ErrorKind::AmbiguousRemote { candidates } => {
                assert_eq!(candidates.len(), 2);
                assert_eq!(candidates[0].remote, "alpha");
                assert_eq!(candidates[1].slug, "b/x");
            }
            other => panic!("wrong kind: {other:?}"),
        }
    }

    /// Bug this prevents: the host taken from a plain remote that an equally ranked remote on
    /// a hostname two instances share ties with, which resolution refuses: the client went to
    /// one instance while every command was refused for the repository. The host is refused by
    /// the same rule.
    #[test]
    fn the_host_is_refused_where_the_repository_is_for_a_tie() {
        let hosts = hosts_with(&["https://h.example:3000", "https://h.example:4000"]);
        let git = FakeGit::repo()
            .with_remote("alpha", "https://h.example:3000/o/r.git")
            .with_remote("beta", "git@h.example:o/r.git");
        let e = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. }), "{e}");
        let e = host_from_remotes(&hosts, &git).unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. }), "{e}");
        // Outranked by the plain one, the ambiguous remote is passed over by both.
        let git = FakeGit::repo()
            .with_remote("upstream", "https://h.example:3000/o/r.git")
            .with_remote("beta", "git@h.example:o/r.git");
        assert!(resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).is_ok());
        assert!(host_from_remotes(&hosts, &git).unwrap().is_some());
        // Bug this prevents: a same-ranked remote after the plain one failing the command over
        // its own address (named over https for a host saved over http), though it is looked
        // at only for whether it ties: its host is never the answer.
        let mut hosts = hosts_with(&["https://h.example:3000"]);
        hosts.add_host("http://x.example").unwrap();
        let git = FakeGit::repo()
            .with_remote("alpha", "https://h.example:3000/o/r.git")
            .with_remote("beta", "https://x.example/o/r.git");
        let host = host_from_remotes(&hosts, &git).unwrap();
        assert_eq!(host.as_ref().map(HostKey::as_str), Some("h.example:3000"));
        // Bug this prevents: a same-ranked remote whose SSH fetch URL is on either instance but
        // whose push URL names one plainly taken for a tie: one plain URL makes it plain.
        let hosts = hosts_with(&["https://h.example:3000", "https://h.example:4000"]);
        let git = FakeGit::repo()
            .with_remote("alpha", "https://h.example:3000/o/r.git")
            .with_split_remote("beta", "git@h.example:o/r.git", "https://h.example:4000/o/r.git");
        let host = host_from_remotes(&hosts, &git).unwrap();
        assert_eq!(host.as_ref().map(HostKey::as_str), Some("h.example:3000"));
    }

    #[test]
    fn gea_resolved_base_uses_that_remotes_url() {
        let git = FakeGit::repo()
            .with_remote("origin", "https://git.example.org/me/fork.git")
            .with_remote("upstream", "https://git.example.org/them/proj.git")
            .with_config(&resolved_key("origin"), RESOLVED_BASE);
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        // `base` on origin beats upstream's higher score: the user said so explicitly.
        assert_eq!(ctx.slug.to_string(), "me/fork");
        assert_eq!(
            ctx.source,
            RepoSource::GitConfig { remote: "origin".into(), value: "base".into() }
        );
    }

    #[test]
    fn gea_resolved_owner_name_bypasses_url_parsing() {
        // The escape hatch for an SSH alias: the remote URL is unparseable, and set-default
        // still works because it never looks at the URL.
        let git = FakeGit::repo()
            .with_remote("origin", "git@work-forge:whatever/thing.git")
            .with_config(&resolved_key("origin"), "them/proj");
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "them/proj");
        assert_eq!(ctx.host.as_str(), "git.example.org");
    }

    #[test]
    fn gea_resolved_host_owner_name_picks_the_host() {
        let git = FakeGit::repo()
            .with_remote("origin", "git@work-forge:whatever/thing.git")
            .with_config(&resolved_key("origin"), "codeberg.org/them/proj");
        let hosts = hosts_with(&["git.example.org", "codeberg.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "codeberg.org");
        assert_eq!(ctx.slug.to_string(), "them/proj");
    }

    #[test]
    fn gea_resolved_none_stops_instead_of_prompting_forever() {
        let git = FakeGit::repo()
            .with_remote("origin", "https://git.example.org/me/proj.git")
            .with_config(&resolved_key("origin"), RESOLVED_NONE);
        let hosts = hosts_with(&["git.example.org"]);
        let err = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        match &*err.kind {
            ErrorKind::RepoNotResolved { tried } => {
                assert!(
                    tried.iter().any(|a| a.outcome.contains("NONE")),
                    "the attempts must say the user opted out: {tried:?}"
                );
            }
            other => panic!("wrong kind: {other:?}"),
        }
    }

    #[test]
    fn not_a_git_repo_reports_what_it_tried() {
        let hosts = hosts_with(&["git.example.org"]);
        let err =
            resolve(&FakeGit::not_a_repo(), &hosts, &MapEnv::new(), ResolveOptions::default())
                .unwrap_err();
        match &*err.kind {
            ErrorKind::RepoNotResolved { tried } => {
                let what: Vec<&str> = tried.iter().map(|a| a.what).collect();
                assert_eq!(what, ["-R/--repo", "$GEA_REPO", "$GITEA_REPO", "git work tree"]);
            }
            other => panic!("wrong kind: {other:?}"),
        }
        // ...while a command that truly needs a work tree gets the specific variant.
        assert!(matches!(
            *require_git_repo(&FakeGit::not_a_repo()).unwrap_err().kind,
            ErrorKind::NotAGitRepo
        ));
    }

    #[test]
    fn unconfigured_host_names_the_remote_and_the_host() {
        let git = FakeGit::repo().with_remote("origin", "https://other.example/me/proj.git");
        let hosts = hosts_with(&["git.example.org"]);
        let err = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        match &*err.kind {
            ErrorKind::RemoteHostUnknown { remote, host, ssh_alias_for } => {
                assert_eq!(remote, "origin");
                assert_eq!(host, "other.example");
                assert_eq!(ssh_alias_for, &None, "an HTTPS remote is no SSH alias");
            }
            other => panic!("wrong kind: {other:?}"),
        }
    }

    #[test]
    fn unparseable_remotes_are_skipped_not_fatal() {
        // A local mirror alongside a real remote must not break resolution.
        let git = FakeGit::repo()
            .with_remote("backup", "/srv/mirrors/proj.git")
            .with_remote("origin", "https://git.example.org/me/proj.git");
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "me/proj");
    }

    #[test]
    fn push_url_is_tried_when_the_fetch_url_is_not_a_forge() {
        let git = FakeGit::repo().with_split_remote(
            "origin",
            "/srv/cache/proj.git",
            "https://git.example.org/me/proj.git",
        );
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "me/proj");
    }

    #[test]
    fn fetch_url_wins_over_push_url() {
        // Triangular workflow: fetch from upstream, push to a fork. The command is about
        // what we fetch.
        let git = FakeGit::repo().with_split_remote(
            "origin",
            "https://git.example.org/them/proj.git",
            "https://git.example.org/me/fork.git",
        );
        let hosts = hosts_with(&["git.example.org"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "them/proj");
    }

    #[test]
    fn repo_flag_needs_no_git_repo() {
        let hosts = hosts_with(&["git.example.org"]);
        let r: RepoRef = "them/proj".parse().unwrap();
        let ctx = resolve(
            &FakeGit::not_a_repo(),
            &hosts,
            &MapEnv::new(),
            ResolveOptions { repo: Some(&r), ..Default::default() },
        )
        .unwrap();
        assert_eq!(ctx.slug.to_string(), "them/proj");
        assert_eq!(ctx.source, RepoSource::Flag);
    }

    #[test]
    fn repo_flag_host_conflicting_with_host_flag_is_a_usage_error() {
        let hosts = hosts_with(&["git.example.org", "codeberg.org"]);
        let r: RepoRef = "codeberg.org/them/proj".parse().unwrap();
        let err = resolve(
            &FakeGit::not_a_repo(),
            &hosts,
            &MapEnv::new(),
            ResolveOptions { repo: Some(&r), host: Some("git.example.org"), ..Default::default() },
        )
        .unwrap_err();
        match &*err.kind {
            // Both values must appear, or the user cannot tell which to change.
            ErrorKind::Usage(m) => {
                assert!(m.contains("codeberg.org"), "{m}");
                assert!(m.contains("git.example.org"), "{m}");
            }
            other => panic!("wrong kind: {other:?}"),
        }
        // The same conflict via the environment is caught too, and names the variable.
        let env = MapEnv::new().with("GITEA_HOST", "git.example.org");
        let err = resolve(
            &FakeGit::not_a_repo(),
            &hosts,
            &env,
            ResolveOptions { repo: Some(&r), ..Default::default() },
        )
        .unwrap_err();
        match &*err.kind {
            ErrorKind::Usage(m) => assert!(m.contains("GITEA_HOST"), "{m}"),
            other => panic!("wrong kind: {other:?}"),
        }
    }

    /// Bug this prevents: a repository set through an alias (`GITEA_CLI_REPO`) reported by
    /// `--debug` and `repo set-default --view` as coming from `$GEA_REPO`, a variable the user
    /// never set. The source names the variable that answered.
    #[test]
    fn the_env_source_names_the_variable_that_answered() {
        struct Aliased(MapEnv);
        impl Env for Aliased {
            fn presence(&self, key: &str) -> crate::config::Presence {
                self.0.presence(key)
            }
            fn lookup(&self, key: &str) -> Option<crate::config::EnvValue> {
                self.0.lookup(key).or_else(|| {
                    (key == "GEA_REPO").then(|| self.0.lookup("GITEA_CLI_REPO")).flatten()
                })
            }
        }
        let hosts = hosts_with(&["git.example.org"]);
        let git = FakeGit::repo().with_remote("origin", "https://git.example.org/me/proj.git");
        let env = Aliased(MapEnv::new().with("GITEA_CLI_REPO", "a/one"));
        let ctx = resolve_repo(&ResolveOptions::default(), &hosts, &git, &env).unwrap();
        assert_eq!(ctx.source, RepoSource::Env { var: "GITEA_CLI_REPO".to_owned() });
        assert_eq!(ctx.source.to_string(), "$GITEA_CLI_REPO");
    }

    #[test]
    fn env_repo_precedence_and_shape() {
        let hosts = hosts_with(&["git.example.org", "codeberg.org"]);
        let git = FakeGit::repo().with_remote("origin", "https://git.example.org/me/proj.git");

        // GEA_REPO beats GITEA_REPO...
        let env = MapEnv::new().with("GEA_REPO", "a/one").with("GITEA_REPO", "b/two");
        let ctx = resolve(&git, &hosts, &env, ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "a/one");
        assert_eq!(ctx.source, RepoSource::Env { var: "GEA_REPO".to_owned() });

        // ...and both beat the git remote.
        let env = MapEnv::new().with("GITEA_REPO", "codeberg.org/b/two");
        let ctx = resolve(&git, &hosts, &env, ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "codeberg.org");
        assert_eq!(ctx.slug.to_string(), "b/two");

        // A malformed value is a usage error naming the variable, not a silent fallthrough.
        let env = MapEnv::new().with("GEA_REPO", "justaname");
        match &*resolve(&git, &hosts, &env, ResolveOptions::default()).unwrap_err().kind {
            ErrorKind::Usage(m) => assert!(m.contains("GEA_REPO"), "{m}"),
            other => panic!("wrong kind: {other:?}"),
        }
    }

    #[test]
    fn subpath_install_resolves_through_a_remote() {
        let git = FakeGit::repo().with_remote("origin", "https://example.org/gitea/me/proj.git");
        let hosts = hosts_with(&["https://example.org/gitea"]);
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "example.org/gitea");
        assert_eq!(ctx.slug.to_string(), "me/proj");
    }

    /// Bug this prevents: `-R` or `$GEA_REPO` naming a repository on a subpath install by its
    /// URL (`https://example.org/gitea/o/r`) looked up on `example.org`, which is not saved, so
    /// the saved `example.org/gitea` was never found. The prefix is part of the host.
    #[test]
    fn a_subpath_install_resolves_through_the_repo_flag_and_variable() {
        let hosts = hosts_with(&["https://example.org/gitea", "example.org"]);
        let outside = FakeGit::not_a_repo();
        for typed in ["https://example.org/gitea/them/proj", "example.org/gitea/them/proj.git"] {
            let r: RepoRef = typed.parse().unwrap();
            let opts = ResolveOptions { repo: Some(&r), ..ResolveOptions::default() };
            let ctx = resolve(&outside, &hosts, &MapEnv::new(), opts).expect(typed);
            assert_eq!(
                (ctx.host.as_str(), ctx.slug.to_string().as_str()),
                ("example.org/gitea", "them/proj")
            );
            let env = MapEnv::new().with("GEA_REPO", typed);
            let ctx = resolve(&outside, &hosts, &env, ResolveOptions::default()).expect(typed);
            assert_eq!(ctx.host.as_str(), "example.org/gitea", "{typed}");
        }
        let r: RepoRef = "https://example.org/them/proj".parse().unwrap();
        let opts = ResolveOptions { repo: Some(&r), ..ResolveOptions::default() };
        let ctx = resolve(&outside, &hosts, &MapEnv::new(), opts).unwrap();
        assert_eq!(ctx.host.as_str(), "example.org", "a root install is its own host");
    }

    #[test]
    fn explicit_login_that_does_not_exist_is_a_usage_error() {
        let git = FakeGit::repo().with_remote("origin", "https://git.example.org/me/proj.git");
        let hosts = hosts_with(&["git.example.org"]);
        let err = resolve(
            &git,
            &hosts,
            &MapEnv::new(),
            ResolveOptions { login: Some("someone-else"), ..Default::default() },
        )
        .unwrap_err();
        assert!(
            matches!(&*err.kind, ErrorKind::UnknownLogin { login, .. } if login == "someone-else"),
            "{err:?}"
        );
        assert_eq!(err.exit_code(), 2, "still a usage error");
    }

    #[test]
    fn a_host_with_no_login_still_resolves() {
        // Repository resolution must not fail on an auth problem: the HTTP layer's
        // NotAuthenticated message is far more useful than one from here.
        let mut hosts = Hosts::empty_at(std::path::Path::new("/nonexistent/hosts.toml"));
        hosts.add_host("git.example.org").unwrap();
        let git = FakeGit::repo().with_remote("origin", "https://git.example.org/me/proj.git");
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.login, None);
    }

    // ---------------------------------------------------------------------------------
    // Host resolution must follow the remote, not `hosts.toml`'s `active`.
    //
    // The bug these cover, in one sentence: a clone of `code.example/them/proj` with
    // `active = "other.example"` resolved the *slug* from the remote and the *host* from
    // `active`, and sent the request to a server nobody named. A 404 is the lucky outcome;
    // when the other server happens to hold a repository of the same name, the answer comes
    // back green from the wrong instance.
    // ---------------------------------------------------------------------------------

    /// `active` is the *last* resort, so a repository flag with no host must take the host from
    /// the checkout it was typed in.
    #[test]
    fn the_repo_flag_without_a_host_uses_the_remotes_host_not_active() {
        let mut hosts = hosts_with(&["code.example", "other.example"]);
        hosts.set_active(&HostKey::parse("other.example").unwrap()).unwrap();
        let git = FakeGit::repo().with_remote("origin", "https://code.example/me/proj.git");

        let r: RepoRef = "them/sibling".parse().unwrap();
        let ctx = resolve(
            &git,
            &hosts,
            &MapEnv::new(),
            ResolveOptions { repo: Some(&r), ..Default::default() },
        )
        .unwrap();

        assert_eq!(ctx.host.as_str(), "code.example", "-R must not fall through to `active`");
        assert_eq!(ctx.slug.to_string(), "them/sibling");
    }

    /// The same for `$GEA_REPO`: the variable names a repository, not a server.
    #[test]
    fn an_env_repo_without_a_host_uses_the_remotes_host_not_active() {
        let mut hosts = hosts_with(&["code.example", "other.example"]);
        hosts.set_active(&HostKey::parse("other.example").unwrap()).unwrap();
        let git = FakeGit::repo().with_remote("origin", "https://code.example/me/proj.git");
        let env = MapEnv::new().with("GEA_REPO", "them/sibling");

        let ctx = resolve(&git, &hosts, &env, ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "code.example");
    }

    /// …and an explicit host still wins, or `--host` would have become unusable.
    #[test]
    fn an_explicit_host_still_outranks_the_remote() {
        let hosts = hosts_with(&["code.example", "other.example"]);
        let git = FakeGit::repo().with_remote("origin", "https://code.example/me/proj.git");
        let r: RepoRef = "them/sibling".parse().unwrap();

        for (opts, env, why) in [
            (
                ResolveOptions { repo: Some(&r), host: Some("other.example"), login: None },
                MapEnv::new(),
                "--host",
            ),
            (
                ResolveOptions { repo: Some(&r), ..Default::default() },
                MapEnv::new().with("GEA_HOST", "other.example"),
                "$GEA_HOST",
            ),
            (
                ResolveOptions { repo: Some(&r), ..Default::default() },
                MapEnv::new().with("GITEA_HOST", "other.example"),
                "$GITEA_HOST",
            ),
        ] {
            let ctx = resolve(&git, &hosts, &env, opts).unwrap();
            assert_eq!(ctx.host.as_str(), "other.example", "{why} must outrank the remote");
        }
    }

    /// Bug this prevents: `--host A` inside a checkout of a repository on B, or with
    /// `$GEA_REPO` or a `gea repo set-default` naming one on B, acting on B's `owner/name` on A,
    /// where it is whatever repository has that name. The host and the repository must name one
    /// instance, or the command is refused, naming both; naming it agreeing still works.
    #[test]
    fn an_explicit_host_and_a_repository_on_another_instance_are_refused() {
        let hosts = hosts_with(&["code.example", "other.example"]);
        let other = || ResolveOptions { host: Some("other.example"), ..Default::default() };
        let refused = |r: Result<RepoContext>, what: &str| {
            let e = r.expect_err(what).to_string();
            assert!(e.contains("code.example") && e.contains("other.example"), "{what}: {e}");
            assert!(e.contains("must agree"), "{what}: {e}");
        };
        // The remote, by scoring and through `set-default`'s `base`.
        let git = FakeGit::repo().with_remote("origin", "https://code.example/them/proj.git");
        refused(resolve(&git, &hosts, &MapEnv::new(), other()), "remote");
        let based = FakeGit::repo()
            .with_remote("origin", "https://code.example/them/proj.git")
            .with_config(&resolved_key("origin"), RESOLVED_BASE);
        refused(resolve(&based, &hosts, &MapEnv::new(), other()), "base");
        // A repository named with its host, in the environment or in git config.
        let none = FakeGit::not_a_repo();
        let env = MapEnv::new().with("GEA_REPO", "code.example/them/proj");
        refused(resolve(&none, &hosts, &env, other()), "$GEA_REPO");
        let env = MapEnv::new()
            .with("GEA_HOST", "other.example")
            .with("GITEA_REPO", "https://code.example/them/proj");
        refused(resolve(&none, &hosts, &env, ResolveOptions::default()), "$GEA_HOST");
        let set = FakeGit::repo()
            .with_remote("origin", "https://code.example/me/proj.git")
            .with_config(&resolved_key("origin"), "code.example/them/proj");
        refused(resolve(&set, &hosts, &MapEnv::new(), other()), "set-default");

        // Agreeing, or with the repository named without a host, they are one instance.
        let here = || ResolveOptions { host: Some("code.example"), ..Default::default() };
        let ctx = resolve(&git, &hosts, &MapEnv::new(), here()).unwrap();
        assert_eq!((ctx.host.as_str(), ctx.slug.to_string()), ("code.example", "them/proj".into()));
        let env = MapEnv::new().with("GEA_REPO", "them/proj");
        let ctx = resolve(&none, &hosts, &env, other()).unwrap();
        assert_eq!(ctx.host.as_str(), "other.example");
    }

    /// Bug this prevents: `--host B` in a fork whose `origin` is on A and whose `upstream` is
    /// on B refused (or worse, read on B with the higher-scoring remote's `owner/name` from A).
    /// `--host` picks among the remotes on its instance, and refuses only when none is there.
    #[test]
    fn an_explicit_host_picks_among_the_remotes_on_it() {
        let hosts = hosts_with(&["a.example", "b.example", "c.example"]);
        let git = FakeGit::repo()
            .with_remote("origin", "https://a.example/me/fork.git")
            .with_remote("upstream", "https://b.example/them/proj.git");
        let on = |h: &'static str| ResolveOptions { host: Some(h), ..Default::default() };
        let ctx = resolve(&git, &hosts, &MapEnv::new(), on("b.example")).unwrap();
        assert_eq!((ctx.host.as_str(), ctx.slug.to_string()), ("b.example", "them/proj".into()));
        let ctx = resolve(&git, &hosts, &MapEnv::new(), on("a.example")).unwrap();
        assert_eq!((ctx.host.as_str(), ctx.slug.to_string()), ("a.example", "me/fork".into()));
        let e = resolve(&git, &hosts, &MapEnv::new(), on("c.example")).unwrap_err().to_string();
        assert!(e.contains("c.example") && e.contains("must agree"), "{e}");
    }

    /// Bug this prevents: `--host B` in a fork whose `origin`, on A, was pinned with
    /// `gea repo set-default` refused, though `upstream` is on B. A pinned remote on another
    /// instance than `--host`'s is no answer for it, and the remotes on that one are scored.
    #[test]
    fn a_pinned_remote_on_another_instance_gives_way_to_the_remotes_on_the_named_one() {
        let hosts = hosts_with(&["a.example", "b.example"]);
        let git = FakeGit::repo()
            .with_remote("origin", "https://a.example/me/fork.git")
            .with_remote("upstream", "https://b.example/them/proj.git")
            .with_config(&resolved_key("origin"), RESOLVED_BASE);
        let on = ResolveOptions { host: Some("b.example"), ..Default::default() };
        let ctx = resolve(&git, &hosts, &MapEnv::new(), on).unwrap();
        assert_eq!((ctx.host.as_str(), ctx.slug.to_string()), ("b.example", "them/proj".into()));
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "me/fork", "without --host the pin stands");
    }

    /// Bug this prevents: `--host A` in a checkout on B with a bare pin `o/r` acting on A's
    /// `o/r`, a repository the checkout has nothing to do with. A pin with no host is read on
    /// `--host`'s instance only when some remote is there.
    #[test]
    fn a_bare_pin_needs_a_remote_on_the_named_instance() {
        let hosts = hosts_with(&["a.example", "b.example"]);
        let git = FakeGit::repo()
            .with_remote("origin", "https://b.example/me/r.git")
            .with_config(&resolved_key("origin"), "o/r");
        let on = |h: &'static str| ResolveOptions { host: Some(h), ..Default::default() };
        let e = resolve(&git, &hosts, &MapEnv::new(), on("a.example")).unwrap_err().to_string();
        assert!(e.contains("must agree") && e.contains("a.example"), "{e}");
        let ctx = resolve(&git, &hosts, &MapEnv::new(), on("b.example")).unwrap();
        assert_eq!((ctx.host.as_str(), ctx.slug.to_string()), ("b.example", "o/r".into()));
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.slug.to_string(), "o/r");
    }

    /// What names a repository outright, read with no remote resolved: `-R`, the environment, a
    /// `set-default` value. `set-default`'s `base` picks a remote and names nothing, and a
    /// checkout that would not resolve is no failure.
    #[test]
    fn a_named_repository_is_read_without_resolving_the_checkout() {
        let unknown = FakeGit::repo().with_remote("origin", "https://github.com/me/proj.git");
        let none = named_repo(None, &unknown, &MapEnv::new()).unwrap();
        assert_eq!(none, None);
        let based = FakeGit::repo()
            .with_remote("origin", "https://github.com/me/proj.git")
            .with_config(&resolved_key("origin"), RESOLVED_BASE);
        assert_eq!(named_repo(None, &based, &MapEnv::new()).unwrap(), None);
        let pinned = FakeGit::repo()
            .with_remote("origin", "https://github.com/me/proj.git")
            .with_config(&resolved_key("origin"), "them/proj");
        let (slug, source) = named_repo(None, &pinned, &MapEnv::new()).unwrap().unwrap();
        assert_eq!(slug.to_string(), "them/proj");
        // A pin is a default, which a URL overrides.
        assert!(!source.is_named());
        let env = MapEnv::new().with("GEA_REPO", "x/y");
        let (slug, source) = named_repo(None, &pinned, &env).unwrap().unwrap();
        assert_eq!((slug.to_string(), source.is_named()), ("x/y".into(), true));
        let flag: RepoRef = "f/g".parse().unwrap();
        let (slug, _) = named_repo(Some(&flag), &pinned, &env).unwrap().unwrap();
        assert_eq!(slug.to_string(), "f/g");
        let base = RepoSource::GitConfig { remote: "origin".into(), value: RESOLVED_BASE.into() };
        assert!(!base.is_named());
    }

    /// Bug this prevents: a checkout whose remote is written with https matched to a host
    /// saved over plain http, and the command then sending its token there in the clear.
    #[test]
    fn an_https_remote_never_selects_a_plain_http_host() {
        let hosts = hosts_with(&["http://plain.example"]);
        let git = FakeGit::repo().with_remote("origin", "https://plain.example/o/r.git");
        let e = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        assert!(e.to_string().contains("over plain http"), "{e}");
        let based = FakeGit::repo()
            .with_remote("origin", "https://plain.example/o/r.git")
            .with_config(&resolved_key("origin"), RESOLVED_BASE);
        let e = resolve(&based, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        assert!(e.to_string().contains("over plain http"), "{e}");
        let plain = FakeGit::repo().with_remote("origin", "http://plain.example/o/r.git");
        assert!(resolve(&plain, &hosts, &MapEnv::new(), ResolveOptions::default()).is_ok());
        let ssh = FakeGit::repo().with_remote("origin", "git@plain.example:o/r.git");
        assert!(resolve(&ssh, &hosts, &MapEnv::new(), ResolveOptions::default()).is_ok());
    }

    /// A remote this configuration knows nothing about must not become an error on a path that
    /// never asked about the remote: `gea issue list -R a/b` inside a GitHub clone still works,
    /// and `active` is the right answer there.
    #[test]
    fn a_remote_on_an_unconfigured_host_falls_back_to_active() {
        let mut hosts = hosts_with(&["code.example", "other.example"]);
        hosts.set_active(&HostKey::parse("other.example").unwrap()).unwrap();
        let git = FakeGit::repo().with_remote("origin", "https://github.com/me/proj.git");

        let r: RepoRef = "them/sibling".parse().unwrap();
        let ctx = resolve(
            &git,
            &hosts,
            &MapEnv::new(),
            ResolveOptions { repo: Some(&r), ..Default::default() },
        )
        .unwrap();
        assert_eq!(ctx.host.as_str(), "other.example");
    }

    /// Outside a work tree there is no remote to read, so `active` stands.
    #[test]
    fn outside_a_work_tree_the_repo_flag_uses_active() {
        let mut hosts = hosts_with(&["code.example", "other.example"]);
        hosts.set_active(&HostKey::parse("other.example").unwrap()).unwrap();
        let r: RepoRef = "them/sibling".parse().unwrap();
        let ctx = resolve(
            &FakeGit::not_a_repo(),
            &hosts,
            &MapEnv::new(),
            ResolveOptions { repo: Some(&r), ..Default::default() },
        )
        .unwrap();
        assert_eq!(ctx.host.as_str(), "other.example");
    }

    /// `host_from_remotes` must read the tree the same way [`resolve_repo`] does, or the host
    /// and the repository could still be decided by two different remotes. `upstream` outranks
    /// `origin` in both.
    #[test]
    fn host_from_remotes_walks_the_same_order_as_repo_resolution() {
        let hosts = hosts_with(&["code.example", "other.example"]);
        let git = FakeGit::repo()
            .with_remote("origin", "https://other.example/me/fork.git")
            .with_remote("upstream", "https://code.example/them/proj.git");

        assert_eq!(
            host_from_remotes(&hosts, &git).unwrap().map(|h| h.to_string()),
            Some("code.example".to_owned())
        );
        // …and the full resolution agrees, which is the property that matters.
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!(ctx.host.as_str(), "code.example");
    }

    /// `gea repo set-default` is the documented override, so it has to move the host too.
    #[test]
    fn host_from_remotes_honours_gea_resolved() {
        let hosts = hosts_with(&["code.example", "other.example"]);
        // `base` points at the remote whose URL is authoritative, beating `upstream`'s score.
        let git = FakeGit::repo()
            .with_remote("origin", "https://other.example/me/fork.git")
            .with_remote("upstream", "https://code.example/them/proj.git")
            .with_config(&resolved_key("origin"), RESOLVED_BASE);
        assert_eq!(
            host_from_remotes(&hosts, &git).unwrap().map(|h| h.to_string()),
            Some("other.example".to_owned())
        );

        // An explicit `host/owner/name` names the host outright.
        let git = FakeGit::repo()
            .with_remote("origin", "git@work-forge:whatever/thing.git")
            .with_config(&resolved_key("origin"), "code.example/them/proj");
        assert_eq!(
            host_from_remotes(&hosts, &git).unwrap().map(|h| h.to_string()),
            Some("code.example".to_owned())
        );
    }

    /// An SSH remote on an `~/.ssh/config` alias picks the host whose `ssh_host` names it, and
    /// the whole resolution agrees.
    #[test]
    fn host_from_remotes_uses_ssh_host() {
        let mut hosts = hosts_with(&["code.example", "other.example"]);
        let git = FakeGit::repo().with_remote("origin", "git@work-forge:them/proj.git");
        assert_eq!(host_from_remotes(&hosts, &git).unwrap(), None, "unnamed, no opinion");

        let other = HostKey::parse("other.example").unwrap();
        let cwd = std::path::Path::new("/");
        hosts.instance_set(&other, InstanceKey::SshHost, "work-forge", cwd).unwrap();
        assert_eq!(host_from_remotes(&hosts, &git).unwrap(), Some(other.clone()));
        let ctx = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap();
        assert_eq!((ctx.host, ctx.slug.to_string()), (other, "them/proj".to_owned()));
    }

    /// With one host configured, an SSH remote nobody named is most likely an alias for it, and
    /// the error says which host to name it on. An HTTPS remote is not.
    #[test]
    fn an_unknown_ssh_host_with_one_configured_host_names_it() {
        let hosts = hosts_with(&["code.example"]);
        let git = FakeGit::repo().with_remote("origin", "git@work-forge:them/proj.git");
        let err = resolve(&git, &hosts, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        match &*err.kind {
            ErrorKind::RemoteHostUnknown { host, ssh_alias_for, .. } => {
                assert_eq!(host, "work-forge");
                assert_eq!(ssh_alias_for.as_deref(), Some("code.example"));
            }
            other => panic!("wrong kind: {other:?}"),
        }
        let two = hosts_with(&["code.example", "other.example"]);
        let err = resolve(&git, &two, &MapEnv::new(), ResolveOptions::default()).unwrap_err();
        assert!(
            matches!(&*err.kind, ErrorKind::RemoteHostUnknown { ssh_alias_for: None, .. }),
            "{err:?}"
        );
    }

    /// No remotes, no work tree, and an unparseable remote all mean "no opinion" — never an
    /// error, because every caller has a fallback and a hard failure here would break
    /// commands that need no repository at all.
    #[test]
    fn host_from_remotes_has_no_opinion_rather_than_an_error() {
        let hosts = hosts_with(&["code.example"]);
        assert_eq!(host_from_remotes(&hosts, &FakeGit::not_a_repo()).unwrap(), None);
        assert_eq!(host_from_remotes(&hosts, &FakeGit::repo()).unwrap(), None);
        let git = FakeGit::repo().with_remote("backup", "/srv/mirrors/proj.git");
        assert_eq!(host_from_remotes(&hosts, &git).unwrap(), None);
        let git = FakeGit::repo().with_remote("origin", "https://github.com/me/proj.git");
        assert_eq!(host_from_remotes(&hosts, &git).unwrap(), None);
    }

    /// Bug this prevents: a host inside `-R`, `$GEA_REPO` or `gea repo set-default`'s value read
    /// into its normal spelling before it was looked up, so it selected whichever of two names
    /// saved for one instance was spelled that way, where the same host typed in `--host` is
    /// refused naming both. Each is looked up as typed: exactly a saved name selects that entry,
    /// any other spelling of a host saved twice is refused.
    #[test]
    fn a_host_inside_a_repository_is_looked_up_as_typed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let mut text = String::new();
        for n in ["bücher.example", "xn--bcher-kva.example"] {
            text.push_str(&format!(
                "[[hosts]]\nname = \"{n}\"\nurl = \"https://{n}\"\nactive_login = \"me\"\n\
                 [[hosts.logins]]\nuser = \"me\"\n\n"
            ));
        }
        std::fs::write(&path, text).unwrap();
        let hosts = Hosts::load_at(&path).unwrap();
        let none = MapEnv::new();
        let outside = FakeGit::not_a_repo();
        let refused = |r: Result<RepoContext>, what: &str| {
            let e = r.expect_err(what).to_string();
            assert!(e.contains("hosts.toml has both"), "{what}: {e}");
        };

        let r: RepoRef = "BÜCHER.example/them/proj".parse().unwrap();
        let opts = ResolveOptions { repo: Some(&r), ..ResolveOptions::default() };
        refused(resolve(&outside, &hosts, &none, opts), "-R");
        let env = MapEnv::new().with("GEA_REPO", "https://BÜCHER.example/them/proj");
        refused(resolve(&outside, &hosts, &env, ResolveOptions::default()), "$GEA_REPO");
        let git = FakeGit::repo()
            .with_remote("origin", "https://elsewhere.example/me/proj.git")
            .with_config(&resolved_key("origin"), "BÜCHER.example/them/proj");
        refused(resolve(&git, &hosts, &none, ResolveOptions::default()), "gea-resolved");

        for name in ["bücher.example", "xn--bcher-kva.example"] {
            let r: RepoRef = format!("{name}/them/proj").parse().unwrap();
            let opts = ResolveOptions { repo: Some(&r), ..ResolveOptions::default() };
            let ctx = resolve(&outside, &hosts, &none, opts).expect(name);
            assert_eq!(ctx.host.as_str(), name);
            let env = MapEnv::new().with("GEA_REPO", &format!("https://{name}/them/proj"));
            let ctx = resolve(&outside, &hosts, &env, ResolveOptions::default()).expect(name);
            assert_eq!(ctx.host.as_str(), name);
        }
    }

    /// Bug this prevents: `-R host/o/r` with `--host` (or `$GITEA_HOST`) naming the same
    /// instance under its other saved name looking the host up as `-R` spelled it, so the
    /// repository was resolved on the entry `-R` named while the client was built for the one
    /// `--host` named, each with its own credentials. The two agree on the instance, and the
    /// entry is the one `--host` names, as the runtime that builds the client reads it.
    #[test]
    fn with_both_the_host_flag_spells_the_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        let mut text = String::new();
        for n in ["bücher.example", "xn--bcher-kva.example"] {
            text.push_str(&format!(
                "[[hosts]]\nname = \"{n}\"\nurl = \"https://{n}\"\nactive_login = \"me\"\n\
                 [[hosts.logins]]\nuser = \"me\"\n\n"
            ));
        }
        std::fs::write(&path, text).unwrap();
        let hosts = Hosts::load_at(&path).unwrap();
        let outside = FakeGit::not_a_repo();
        let r: RepoRef = "xn--bcher-kva.example/them/proj".parse().unwrap();
        let opts =
            ResolveOptions { repo: Some(&r), host: Some("bücher.example"), ..Default::default() };
        let ctx = resolve(&outside, &hosts, &MapEnv::new(), opts).unwrap();
        assert_eq!(ctx.host.as_str(), "bücher.example");
        let env = MapEnv::new().with("GITEA_HOST", "bücher.example");
        let opts = ResolveOptions { repo: Some(&r), ..Default::default() };
        let ctx = resolve(&outside, &hosts, &env, opts).unwrap();
        assert_eq!(ctx.host.as_str(), "bücher.example");
    }

    /// The unit tests that run a real git, run with git's repository variables set, as
    /// `git rebase --exec` and a hook set them. Bug this prevents: they changed the repository
    /// the variables name.
    #[test]
    fn the_callers_repository_is_left_alone() {
        gea_testenv::assert_tests_leave_the_callers_repository_alone(&[
            "context::git::",
            "dry_run::tests::",
        ]);
    }
}
