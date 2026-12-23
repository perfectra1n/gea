//! The checks that need no network: each a small function over what was read from disk, the
//! environment and git, so a test hands it exactly the state it is about.

use std::path::{Path, PathBuf};

use gitea_core::config::{
    Config, ConfigDirSource, Env, GitProtocol, HostEntry, HostPart, Hosts, Origin,
};
use gitea_core::context::GitCtx;
use gitea_core::context::remote_url::{self, Resolution};
use gitea_core::error::render::{self, Command};
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_core::http::TlsPolicy;

use super::check::{Check, CheckName, Fix};
use crate::global::GlobalOpts;
use crate::runtime::Selection;

/// Everything the local checks read, read once.
pub struct Local<'a> {
    pub env: &'a dyn Env,
    /// The configuration directory and what chose it.
    pub dir: Result<(PathBuf, ConfigDirSource)>,
    pub config: Result<Config>,
    /// `hosts.toml`, once `config.toml` loaded (it names the directory).
    pub hosts: Option<Result<Hosts>>,
    /// What loading `hosts.toml` warned about.
    pub hosts_warnings: Vec<Error>,
    /// The host and repository a command here would use, once both files loaded.
    pub selection: Option<Result<Selection>>,
    /// git in `--cwd` or here, withholding any write.
    pub git: Box<dyn GitCtx>,
    /// The remote repository resolution would read the repository from, when it names a host
    /// no saved host is: what a command needing the repository here would stop on.
    pub unresolved_remote: Option<String>,
}

impl<'a> Local<'a> {
    /// Whether a repository was resolved here, from the checkout or the flags.
    pub fn resolved_repo(&self) -> bool {
        self.selection.as_ref().and_then(|s| s.as_ref().ok()).is_some_and(|s| s.repo.is_some())
    }

    /// Read the configuration and work out the selection, as `Runtime::new` would, without a
    /// credential.
    pub fn load(globals: &GlobalOpts, env: &'a dyn Env) -> Self {
        let git = crate::runtime::work_dir_git();
        let dir = gitea_core::config::config_dir_from(env);
        let config = load_config(env);
        let mut hosts = config.as_ref().ok().map(load_hosts);
        let hosts_warnings = match &mut hosts {
            Some(Ok(h)) => h.take_warnings().into_iter().map(Error::new).collect(),
            Some(Err(_)) | None => Vec::new(),
        };
        let selection = match &mut hosts {
            Some(Ok(h)) => Some(crate::runtime::locate(globals, h, git.as_ref(), env)),
            Some(Err(_)) | None => None,
        };
        let resolved =
            selection.as_ref().and_then(|s| s.as_ref().ok()).is_some_and(|s| s.repo.is_some());
        let unresolved_remote = match (&hosts, resolved) {
            (Some(Ok(h)), false) => unresolved_remote(globals, h, git.as_ref(), env),
            _ => None,
        };
        Self { env, dir, config, hosts, hosts_warnings, selection, git, unresolved_remote }
    }

    /// `hosts.toml`, when it loaded.
    pub fn hosts(&self) -> Option<&Hosts> {
        self.hosts.as_ref().and_then(|h| h.as_ref().ok())
    }

    /// The selection, when there is one.
    pub fn selected(&self) -> Option<&Selection> {
        self.selection.as_ref().and_then(|s| s.as_ref().ok())
    }

    /// The selected host's entry, when it has one.
    pub fn entry(&self) -> Option<&HostEntry> {
        self.hosts()?.get(&self.selected()?.host)
    }
}

/// The remote repository resolution stops on because its host is no saved host's, if it does.
fn unresolved_remote(
    globals: &GlobalOpts,
    hosts: &Hosts,
    git: &dyn GitCtx,
    env: &dyn Env,
) -> Option<String> {
    let options = crate::runtime::resolve_options(globals);
    match gitea_core::context::resolve_repo(&options, hosts, git, env) {
        Err(e) => match e.kind() {
            ErrorKind::RemoteHostUnknown { remote, .. }
            | ErrorKind::RemoteOnSeveralHosts { remote, .. } => Some(remote.clone()),
            _ => None,
        },
        Ok(_) => None,
    }
}

fn load_config(env: &dyn Env) -> Result<Config> {
    #[cfg(test)]
    if crate::runtime::testing::active() {
        return crate::runtime::testing::config().map(|(c, _)| c);
    }
    Config::load(env)
}

fn load_hosts(config: &Config) -> Result<Hosts> {
    #[cfg(test)]
    if crate::runtime::testing::active() {
        return crate::runtime::testing::config().map(|(_, h)| h);
    }
    Hosts::load_at(&config.hosts_path())
}

// ---------------------------------------------------------------------------------------- gea

/// This executable, and whether `gea` on `PATH` is this one: completion scripts and the git
/// credential helper call `gea` by name (or by the path `auth setup-git` wrote).
pub fn gea(exe: Option<&Path>, on_path: Option<&Path>) -> Check {
    let version =
        format!("gea {} (gitea-api {})", env!("CARGO_PKG_VERSION"), crate::spec_version());
    let Some(exe) = exe else {
        return Check::ok(CheckName::Gea, version);
    };
    let detail = format!("{version} at {}", exe.display());
    match on_path {
        Some(found) if same_file(found, exe) => Check::ok(CheckName::Gea, detail),
        // No command fixes the order of PATH; the detail names both files, the one shell
        // completion and git run first.
        Some(found) => Check::warning(
            CheckName::Gea,
            format!("`gea` on PATH is {}, not this one ({detail})", found.display()),
            None,
        ),
        None => Check::warning(
            CheckName::Gea,
            format!("no `gea` on PATH, which shell completion runs ({detail})"),
            None,
        ),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The first `gea` on `path` a shell would run: a file that is executable (the execute bit on
/// Unix), tried on Windows with each of `pathext`'s extensions (`PATHEXT`, or cmd.exe's default
/// when it is unset), as cmd.exe and PowerShell look a command up.
pub fn find_on_path(path: Option<std::ffi::OsString>, pathext: Option<String>) -> Option<PathBuf> {
    use is_executable::IsExecutable;
    let names = command_names(cfg!(windows), pathext.as_deref());
    std::env::split_paths(&path?)
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)).collect::<Vec<_>>())
        .find(|p| p.is_file() && p.is_executable())
}

/// The file names `gea` is looked up as: `gea` itself, and on Windows `gea` with each extension
/// of `pathext` (`.COM;.EXE;.BAT;.CMD` when unset or empty).
fn command_names(windows: bool, pathext: Option<&str>) -> Vec<String> {
    if !windows {
        return vec!["gea".to_owned()];
    }
    let exts = pathext.filter(|p| !p.trim().is_empty()).unwrap_or(".COM;.EXE;.BAT;.CMD");
    exts.split(';')
        .map(str::trim)
        .filter(|e| e.starts_with('.') && e.len() > 1)
        .map(|e| format!("gea{}", e.to_ascii_lowercase()))
        .collect()
}

// ------------------------------------------------------------------------------------- config

/// `config.toml` and `hosts.toml`: where they are, that they parse, and what loading them warned.
pub fn config(local: &Local<'_>) -> Check {
    let (dir, source) = match &local.dir {
        Ok(d) => d,
        Err(e) => return Check::from_error(CheckName::Config, None, e),
    };
    let broken = |e: &Error| {
        let mut c = Check::from_error(CheckName::Config, None, e);
        // A command to run: the remedy's, or, when it has only advice, where the files are,
        // beside that advice.
        if c.fix.as_ref().and_then(Fix::command_text).is_none() {
            let path = Fix::gea(Command::new("config path"));
            c.fix = Fix::all(c.fix.take().into_iter().chain([path]));
        }
        c
    };
    if let Err(e) = &local.config {
        return broken(e);
    }
    if let Some(Err(e)) = &local.hosts {
        return broken(e);
    }
    let detail = format!("{} (from {})", dir.display(), source.describe());
    // An alias a command of the same name now hides never runs: said with the rest, its fix
    // both steps (save it under a free name, then remove it).
    let aliases = local.config.as_ref().map(Config::aliases).unwrap_or_default();
    let hidden: Vec<(Error, Option<Fix>)> = local
        .config
        .as_ref()
        .map(crate::cmd::alias::shadowed)
        .unwrap_or_default()
        .iter()
        .map(|(name, expansion)| {
            let fix = Fix::all([
                Fix::gea(
                    Command::new("alias set")
                        .operand(&crate::cmd::alias::free_name(&aliases, name))
                        .operand(expansion),
                ),
                Fix::gea(Command::new("alias delete").operand(name)),
            ]);
            (crate::cmd::alias::shadow_warning(&aliases, name, expansion), fix)
        })
        .collect();
    let warnings: Vec<(&Error, Option<Fix>)> = local
        .hosts_warnings
        .iter()
        .map(|e| (e, Fix::from_error(e)))
        .chain(hidden.iter().map(|(e, f)| (e, f.clone())))
        .collect();
    // Every problem, with every fix, as the other checks report them.
    if warnings.is_empty() {
        return Check::ok(CheckName::Config, detail);
    }
    let said: Vec<String> = warnings.iter().map(|(e, _)| render::error_headline(e)).collect();
    let fix = Fix::all(warnings.iter().filter_map(|(_, f)| f.clone()));
    Check::warning(CheckName::Config, format!("{detail}: {}", said.join("; ")), fix)
}

// -------------------------------------------------------------------------------- environment

/// The variables gea reads for a host, a token, a repository, a login and its configuration, in
/// the order a report lists them. `gt`'s spellings are found through the environment's own
/// fallback, and named as found.
const READ: &[&str] = &[
    "GEA_HOST",
    "GITEA_HOST",
    "GEA_TOKEN",
    "GITEA_TOKEN",
    "GEA_REPO",
    "GITEA_REPO",
    "GEA_USER",
    "GITEA_USER",
    "GEA_CONFIG_DIR",
    "GEA_CREDENTIAL_STORE",
    "GEA_ERROR_FORMAT",
    "GEA_PROMPT_DISABLED",
    "GITEA_INSTANCE_URL",
];

/// Proxy variables, reported with any password removed.
const PROXIES: &[&str] =
    &["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"];

/// The variables that are set (names only; a proxy's address masked), and the
/// combinations that will not do what they look like.
pub fn environment(env: &dyn Env, hosts: Option<&Hosts>) -> Check {
    let mut set: Vec<String> = READ.iter().filter_map(|k| env.lookup(k)).map(|v| v.name).collect();
    set.dedup();
    let proxies: Vec<String> = PROXIES
        .iter()
        .filter_map(|k| env.get(k).map(|v| format!("{k}={}", gitea_core::http::redact::typed(&v))))
        .collect();
    let mut detail = match set.as_slice() {
        [] => "none of the variables gea reads are set".to_owned(),
        names => format!("set: {}", names.join(", ")),
    };
    if !proxies.is_empty() {
        detail.push_str(&format!("; proxy: {}", proxies.join(", ")));
    }

    // Every problem, each with its fix where it has one: fixing the first only to meet the
    // second on the next run is a slower way to the same place.
    let mut problems: Vec<(String, Option<Fix>)> = Vec::new();
    if let (Some(a), Some(b)) = (env.get("GEA_TOKEN"), env.get("GITEA_TOKEN"))
        && a != b
    {
        problems.push((
            "GEA_TOKEN and GITEA_TOKEN differ, and gea sends GEA_TOKEN's".to_owned(),
            Some(Fix::unset("GITEA_TOKEN")),
        ));
    }
    if let Some(found) = ["GEA_HOST", "GITEA_HOST"].iter().find_map(|k| env.lookup(k)) {
        let saved = hosts.is_some_and(|h| matches!(h.resolve(&found.value), Ok(Some(_))));
        let token = gitea_core::config::secrets::TOKEN_VARS.iter().any(|v| env.get(v).is_some());
        if !saved && !token {
            // The command names the host without credentials, as a later run reads it.
            let host = gitea_core::config::hosts::login_spelling(&found.value)
                .unwrap_or_else(|| gitea_core::http::redact::typed(&found.value));
            let fix = render::command_with("auth login", &[], Some(&host), None);
            problems.push((
                // raw on purpose: the name of an environment variable
                format!(
                    "${} names a host hosts.toml does not save, and no token is set",
                    found.name
                ),
                Some(Fix::gea(fix)),
            ));
        }
    }
    if let Some(value) = env.lookup("GEA_ERROR_FORMAT")
        && value.value.parse::<crate::exit::ErrorFormat>().is_err()
    {
        problems.push((
            // raw on purpose: the name of an environment variable
            format!("${} is neither text nor json", value.name),
            Some(Fix::unset(&value.name)),
        ));
    }
    if problems.is_empty() {
        return Check::ok(CheckName::Environment, detail);
    }
    let said: Vec<&str> = problems.iter().map(|(p, _)| p.as_str()).collect();
    let fix = Fix::all(problems.iter().filter_map(|(_, f)| f.clone()));
    Check::warning(CheckName::Environment, format!("{detail}; {}", said.join("; ")), fix)
}

// ------------------------------------------------------------------------------------- host

/// Which host a command here would use, and why.
pub fn host(local: &Local<'_>) -> Check {
    match &local.selection {
        Some(Ok(s)) => Check::ok(CheckName::Host, format!("{} ({})", s.host, s.source.describe())),
        Some(Err(e)) => Check::from_error(CheckName::Host, None, e),
        // `config` already failed, and said why.
        None => Check::skipped(CheckName::Host, "the configuration did not load"),
    }
}

// ------------------------------------------------------------------------------- connection

/// The selected host's connection settings, read as a command would read them, through the one
/// constructor every client uses ([`crate::runtime::connection_for`]).
pub fn connection(globals: &GlobalOpts, local: &Local<'_>) -> Check {
    let (Some(selected), Ok(config)) = (local.selected(), &local.config) else {
        return Check::skipped(CheckName::Connection, "no host selected");
    };
    let entry = local.entry();
    let host = selected.host.as_str();
    let timeout = config.http_timeout(Some(host)).get();
    let settings = entry.map(|e| &e.settings);
    let mut said: Vec<String> = Vec::new();
    if let Some(s) = settings {
        if let Some(ca) = &s.ca_file {
            said.push(format!("ca_file {}", ca.as_path().display()));
        }
        if let Some(cert) = &s.client_cert {
            said.push(format!("client_cert {}", cert.as_path().display()));
        }
        let headers: Vec<String> = s.headers.iter().map(|(k, _)| k.to_string()).collect();
        if !headers.is_empty() {
            said.push(format!("headers {}", headers.join(", ")));
        }
    }
    if let Some(t) = timeout {
        said.push(format!("http_timeout {}s", t.as_secs()));
    }
    let insecure = globals.insecure_skip_tls_verify
        || settings.is_some_and(|s| s.insecure == gitea_core::config::Insecure::SkipVerification);
    if said.is_empty() && !insecure {
        return Check::skipped(CheckName::Connection, format!("no connection settings for {host}"));
    }

    let (conn, warnings) = match crate::runtime::connection_for(globals, config, entry, local.env) {
        Ok(found) => found,
        Err(e) => return Check::from_error(CheckName::Connection, None, &e),
    };
    let detail = match said.as_slice() {
        [] => host.to_owned(),
        parts => format!("{host}: {}", parts.join("; ")),
    };
    if let Some(w) = warnings.into_iter().next() {
        let e = Error::new(ErrorKind::from(w));
        return Check::warning(
            CheckName::Connection,
            format!("{detail}; {}", render::error_headline(&e)),
            Fix::from_error(&e),
        );
    }
    if let TlsPolicy::AcceptInvalidCerts(source) = conn.tls() {
        let e = Error::new(ErrorKind::TlsVerificationDisabled { source: source.clone() });
        return Check::warning(
            CheckName::Connection,
            format!("{detail}; {}", render::error_headline(&e)),
            Fix::from_error(&e),
        );
    }
    Check::ok(CheckName::Connection, detail)
}

// ---------------------------------------------------------------------------------------- git

/// git itself, and whether it calls gea for the selected host's credentials.
pub fn git(git: &dyn GitCtx, local: &Local<'_>) -> Check {
    let version = match git.stdout_of(&["version"]) {
        Ok(v) => v.trim().to_owned(),
        Err(e) => {
            return Check::failed(
                CheckName::Git,
                format!("git could not be run: {}", render::error_headline(&e)),
                None,
            );
        }
    };
    let Some(entry) = local.entry().filter(|e| e.origin == Origin::File) else {
        return Check::ok(CheckName::Git, version);
    };
    let setup =
        || Fix::gea(render::command_with("auth setup-git", &[], Some(entry.name.as_str()), None));
    // Every helper git runs for the instance, gea's among them wherever it stands.
    let helpers = match crate::cmd::auth::setup_git::helpers_for(git, &entry.url) {
        Ok(helpers) => helpers,
        Err(e) => return Check::from_error(CheckName::Git, Some(&version), &e),
    };
    if helpers.is_empty() {
        return Check::warning(
            CheckName::Git,
            format!(
                "{version}; no credential helper is set for {}",
                gitea_core::http::redact::url(&entry.url)
            ),
            Some(setup()),
        );
    }
    let gea = helpers.iter().find_map(|(_, v)| crate::cmd::auth::setup_git::gea_helper_path(v));
    let Some(path) = gea else {
        // Never the value: a helper written inline can carry a password.
        return Check::warning(
            CheckName::Git,
            format!(
                "{version}; another credential helper answers for {}",
                gitea_core::http::redact::url(&entry.url)
            ),
            Some(setup()),
        );
    };
    let check = helper_check(&version, &entry.url, &path, setup());
    let unsent = match &local.hosts {
        Some(Ok(hosts)) => crate::cmd::auth::setup_git::paths_missing(git, hosts),
        _ => Vec::new(),
    };
    // An instance on this one's address, this one included, whose requests git sends without
    // the path, which `auth setup-git` for that one fixes: this one's own first.
    let own = entry.url.trim_end_matches('/');
    let mut on_this_address: Vec<&str> = unsent
        .iter()
        .filter(|m| entry.name.same_host(&m.url, HostPart::Authority))
        .map(|m| m.url.as_str())
        .collect();
    on_this_address.sort_by_key(|u| *u != own);
    let Some(first) = on_this_address.first().copied() else { return check };
    // Said beside what the helper check found, which it does not replace.
    // raw on purpose: saved addresses, masked, and a saved host's authority, none the server's.
    let note = format!(
        "git asks gea about {} without the repository's path, which gea needs to tell apart the \
         instances on {}",
        on_this_address
            .iter()
            .map(|u| gitea_core::http::redact::url(u))
            .collect::<Vec<_>>()
            .join(", "),
        entry.name.as_read().authority()
    );
    let fixed_by = if first == own { entry.name.to_string() } else { first.to_owned() };
    let fix = check.fix.clone().or_else(|| {
        Some(Fix::gea(render::command_with(
            "auth setup-git",
            &[],
            Some(&gitea_core::http::redact::without_sensitive_params(&fixed_by)),
            None,
        )))
    });
    Check::warning(CheckName::Git, format!("{}; {note}", check.detail), fix)
}

/// gea is git's credential helper for `url`, by way of `path`: fine while `path` is an
/// executable file, and a warning when it has gone (gea moved, an old build deleted), since git
/// would then fail every clone, fetch and push of the instance's repositories.
fn helper_check(version: &str, url: &str, path: &Path, setup: Fix) -> Check {
    let url = gitea_core::http::redact::url(url);
    use is_executable::IsExecutable;
    if path.is_file() && path.is_executable() {
        return Check::ok(
            CheckName::Git,
            format!("{version}; gea is the credential helper for {url}"),
        );
    }
    Check::warning(
        CheckName::Git,
        format!(
            "{version}; git's credential helper for {url} runs {}, which is not an executable \
             file",
            path.display()
        ),
        Some(setup),
    )
}

// ---------------------------------------------------------------------------------------- ssh

/// Where SSH remotes connect: each SSH remote of the checkout, matched as repository resolution
/// matches it, and, with `git_protocol = ssh`, how the remotes gea writes will connect. `None`
/// when SSH plays no part here.
///
/// An SSH remote on a host gea does not know (a GitHub upstream beside the instance's origin) is
/// no problem in itself: it is a warning only when no SSH remote reaches a saved host, or when it
/// is the remote repository resolution would read the repository from.
pub fn ssh(git: &dyn GitCtx, local: &Local<'_>) -> Option<Check> {
    let hosts = local.hosts()?;
    let targets = hosts.remote_targets();
    let remotes = git.remotes().unwrap_or_default();
    let mut matched: Vec<String> = Vec::new();
    let mut unknown: Vec<(String, String)> = Vec::new();
    let mut ambiguous: Vec<(String, String, Vec<String>, String)> = Vec::new();
    for remote in &remotes {
        let Some(url) = remote.fetch.as_deref() else { continue };
        if !remote_url::parse(url).is_some_and(|u| u.is_ssh_like()) {
            continue;
        }
        match remote_url::resolve(url, &targets) {
            Resolution::Matched { host, .. } | Resolution::NotARepoPath { host, .. } => {
                matched.push(format!(
                    "remote {} reaches {host}",
                    crate::output::table::defang_quoted(&remote.name)
                ));
            }
            Resolution::UnknownHost { url } => unknown.push((remote.name.clone(), url.authority())),
            // On a hostname several saved instances share, the remote reaches none of them until
            // something says which.
            Resolution::Ambiguous { url, hosts: on } => ambiguous.push((
                remote.name.clone(),
                url.authority(),
                on.iter().map(|k| k.to_string()).collect(),
                url.path.clone(),
            )),
            Resolution::Unparseable => {}
        }
    }
    let resolving = |name: &str| local.unresolved_remote.as_deref() == Some(name);
    if let Some((name, endpoint, on, path)) = ambiguous
        .iter()
        .find(|(name, ..)| resolving(name))
        // Not where resolution settled the repository (a pin naming its host): nothing to fix.
        .or_else(|| ambiguous.first().filter(|_| matched.is_empty() && !local.resolved_repo()))
    {
        let pin = render::command_with("repo set-default", &[&format!("HOST/{path}")], None, None);
        // raw on purpose: a git remote of this checkout and saved instances, none the server's.
        let detail = format!(
            "remote {name:?} connects over SSH to {endpoint}, a hostname several saved instances \
             share ({}), and does not say which it is on; pin the repository with the instance \
             (HOST one of them), or write the remote through an SSH alias set as that \
             instance's ssh_host",
            on.join(", ")
        );
        return Some(Check::warning(CheckName::Ssh, detail, Some(Fix::gea(pin))));
    }
    let blocking = unknown
        .iter()
        .find(|(name, _)| local.unresolved_remote.as_deref() == Some(name.as_str()))
        .or_else(|| unknown.first().filter(|_| matched.is_empty()));
    if let Some((name, endpoint)) = blocking {
        let fix = local.selected().filter(|s| same_site(endpoint, s.host.host())).map(|s| {
            Fix::gea(
                render::command_with("config set ssh_host", &[endpoint], None, None)
                    .with_host(s.host.as_str()),
            )
        });
        let mut detail = format!(
            "remote {} connects over SSH to {endpoint}, which no saved host's ssh_host names",
            crate::output::table::defang_quoted(name)
        );
        if !matched.is_empty() {
            detail.push_str(&format!("; {}", matched.join("; ")));
        }
        return Some(Check::warning(CheckName::Ssh, detail, fix));
    }
    if !matched.is_empty() {
        return Some(Check::ok(CheckName::Ssh, matched.join("; ")));
    }
    let selected = local.selected()?;
    let config = local.config.as_ref().ok()?;
    if config.git_protocol(Some(selected.host.as_str())) != GitProtocol::Ssh {
        return None;
    }
    let to = local
        .entry()
        .and_then(|e| e.settings.ssh_host.as_ref())
        .map_or_else(|| format!("{} on port 22", selected.host), |a| format!("{a} (ssh_host)"));
    Some(Check::ok(
        CheckName::Ssh,
        format!("remotes gea writes for {} connect to {to}", selected.host),
    ))
}

/// Whether the SSH endpoint `endpoint` (`host[:port]`) plausibly belongs to the instance at
/// `host`: the same host, or a single-label name (an `~/.ssh/config` alias, `work-forge`), which
/// is nobody else's. Names merely sharing a domain are not taken for it: without the public
/// suffix list, `a.co.uk` and `b.co.uk` would look like one site, and pointing the instance's
/// `ssh_host` at another site would break it.
fn same_site(endpoint: &str, host: &str) -> bool {
    let name = match endpoint.strip_prefix('[') {
        // An IPv6 literal, `[::1]:22`: the address is what the brackets hold.
        Some(rest) => rest.split_once(']').map_or(rest, |(addr, _)| addr),
        None => endpoint.rsplit_once(':').map_or(endpoint, |(h, _)| h),
    };
    let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    if name.eq_ignore_ascii_case(host) {
        return true;
    }
    // An alias is one plain label: `localhost`, an address, anything with `:` or brackets is a
    // machine of its own, not a name the instance goes by.
    let plain = !name.is_empty() && !name.contains(['.', ':', '[', ']']);
    plain && !name.eq_ignore_ascii_case("localhost") && name.parse::<std::net::IpAddr>().is_err()
}

// --------------------------------------------------------------------------------- completion

/// `completion_with` with no `gea` on `PATH`, for the tests that do not care.
#[cfg(test)]
pub fn completion(files: &[(String, PathBuf, Option<String>)], program: &str) -> Check {
    completion_with(files, program, None, None)
}

/// The installed completion scripts, each judged by its marker: one this version wrote is
/// current, anything else describes another command tree. A PowerShell script that names a gea
/// by its path is also said when that file is gone; `exe` (this binary) and `on_path` (the `gea`
/// on `PATH`) decide what writing it again would name instead.
pub fn completion_with(
    files: &[(String, PathBuf, Option<String>)],
    program: &str,
    exe: Option<&Path>,
    on_path: Option<&Path>,
) -> Check {
    if files.is_empty() {
        return Check::skipped(
            CheckName::Completion,
            "no completion script where the installers put one; see gea completion --help",
        );
    }
    // Every script that needs writing again: one gea cannot read (it is written as the default
    // kind), and every stale one, each with the command that writes it.
    let mut problems: Vec<String> = Vec::new();
    let mut fixes: Vec<Fix> = Vec::new();
    for (shell, path, text) in files {
        // Someone's own lines are in it: whatever else is said, no command that writes over it.
        let edited = text.as_deref().is_some_and(crate::cmd::completion::edited);
        // A PowerShell script naming a gea that is gone, and what writing it again would name
        // instead: said, with a fix only when that is something else.
        let gone = text
            .as_deref()
            .filter(|_| shell == "powershell")
            .and_then(crate::cmd::completion::embedded_program)
            .filter(|named| !Path::new(named).is_file());
        let (problem, write_again) = match (text.as_deref(), gone) {
            (_, Some(named)) => {
                let instead = crate::cmd::completion::program_for(exe, on_path);
                (
                    format!("{} calls {named}, which is not there any more", path.display()),
                    instead != named,
                )
            }
            (None, None) => (format!("cannot read {}", path.display()), true),
            (Some(t), None) if crate::cmd::completion::is_current(t) => continue,
            (Some(_), None) if edited => {
                (format!("{} was changed after gea wrote it", path.display()), false)
            }
            (Some(_), None) => {
                (format!("{} was written by another version of gea", path.display()), true)
            }
        };
        let command = write_script(program, shell, text.as_deref(), path);
        // The one place a fix is offered, and never for an edited script: the command that
        // writes it again is said, for the reader to run and add their lines back.
        match (write_again, edited) {
            (true, false) => {
                problems.push(problem);
                fixes.push(command);
            }
            (write_again, true) => {
                // Only the edit to say (it would not be written again otherwise): said once.
                let lead = if write_again {
                    format!("{problem}; it was changed after gea wrote it, so")
                } else {
                    format!("{problem};")
                };
                problems.push(format!(
                    "{lead} write it again with `{command}` and add your lines back to bring it \
                     up to date"
                ));
            }
            (false, false) => problems.push(problem),
        }
    }
    if !problems.is_empty() {
        return Check::warning(CheckName::Completion, problems.join("; "), Fix::all(fixes));
    }
    let listed: Vec<String> = files.iter().map(|(_, p, _)| p.display().to_string()).collect();
    Check::ok(CheckName::Completion, format!("current: {}", listed.join(", ")))
}

/// The command that writes the completion script at `path` again for `shell`, as its installed
/// text says it was written (`--static` kept): run with `program`, in that shell's own quoting,
/// and saved as that shell needs (`| Set-Content -LiteralPath … -Encoding utf8` for PowerShell, whose `>` writes
/// UTF-16 in 5.1). The one place it is built, for doctor and `gea upgrade` alike.
pub fn write_script(program: &str, shell: &str, installed: Option<&str>, path: &Path) -> Fix {
    let command = regenerate_fix(program, shell, installed);
    match shell {
        "powershell" => command.to_file_powershell(path),
        _ => command.to_file(path),
    }
}

/// [`regenerate`] as a command for the shell the script is for: PowerShell's own quoting, with
/// `&` for a program named by a path, for a PowerShell script; a POSIX shell's otherwise.
fn regenerate_fix(program: &str, shell: &str, installed: Option<&str>) -> Fix {
    let words = regenerate(program, shell, installed);
    match shell {
        "powershell" => Fix::powershell(&words),
        _ => Fix::shell(&words),
    }
}

/// `<program> completion <shell>`, with `--static` when the installed script is a static one (or
/// one with no marker, which only a gea writing static scripts left).
fn regenerate<'a>(program: &'a str, shell: &'a str, installed: Option<&str>) -> Vec<&'a str> {
    // A script that cannot be read is written as the default kind.
    let kind =
        installed.map_or(crate::cmd::completion::Kind::Dynamic, crate::cmd::completion::kind_of);
    let mut words = vec![program];
    words.extend(crate::cmd::completion::regenerate_args(shell, kind));
    words
}

/// The program a completion script is written with: `gea`, or this executable's path when the
/// `gea` on `PATH` is another file (or there is none), so the fix writes this version's script.
pub fn program(exe: Option<&Path>, on_path: Option<&Path>) -> String {
    match (exe, on_path) {
        (Some(exe), Some(found)) if same_file(found, exe) => "gea".to_owned(),
        (Some(exe), _) => exe.to_string_lossy().into_owned(),
        (None, _) => "gea".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitea_core::config::MapEnv;
    use gitea_core::context::git::FakeGit;

    fn hosts_file(dir: &Path, text: &str) -> Hosts {
        let path = dir.join("hosts.toml");
        std::fs::write(&path, text).unwrap();
        Hosts::load_at(&path).unwrap()
    }

    fn local<'a>(env: &'a dyn Env, hosts: Hosts, git: FakeGit, globals: &GlobalOpts) -> Local<'a> {
        let mut hosts = hosts;
        let selection = Some(crate::runtime::locate(globals, &mut hosts, &git, env));
        Local {
            env,
            dir: Ok((PathBuf::from("/cfg"), ConfigDirSource::GeaConfigDir)),
            config: Ok(Config::empty_at(Path::new("/nonexistent/gea-test"))),
            hosts: Some(Ok(hosts)),
            hosts_warnings: Vec::new(),
            selection,
            git: Box::new(git),
            unresolved_remote: None,
        }
    }

    const ONE: &str =
        "active = \"forge.test\"\n[[hosts]]\nname = \"forge.test\"\nurl = \"https://forge.test\"\n";

    #[test]
    fn config_reports_a_parse_error_with_its_line_and_keeps_going() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.toml"), "pager = \n").unwrap();
        let env = MapEnv::new();
        let l = Local {
            env: &env,
            dir: Ok((dir.path().to_owned(), ConfigDirSource::GeaConfigDir)),
            config: Config::load_from_dir(dir.path()),
            hosts: None,
            hosts_warnings: Vec::new(),
            selection: None,
            git: Box::new(FakeGit::repo()),
            unresolved_remote: None,
        };
        let c = config(&l);
        assert_eq!(c.status, super::super::check::Status::Failed);
        assert!(c.detail.contains("line 1"), "{}", c.detail);
        assert!(c.fix.is_some(), "{c:?}");
        // The checks after it still run: the host one says why it has nothing to say.
        assert_eq!(host(&l).status, super::super::check::Status::Skipped);
    }

    /// Bug this prevents: a configuration that will not load, whose remedy is advice to fill in,
    /// left with no command at all: `gea config path` is offered beside the advice.
    #[test]
    fn a_broken_config_with_only_advice_still_offers_config_path() {
        let env = MapEnv::new();
        let l = Local {
            env: &env,
            dir: Ok((PathBuf::from("/c"), ConfigDirSource::GeaConfigDir)),
            // An error whose remedy is only a template, as some configuration errors' are.
            config: Err(Error::new(gitea_core::error::ErrorKind::NotAGitRepo)),
            hosts: None,
            hosts_warnings: Vec::new(),
            selection: None,
            git: Box::new(FakeGit::repo()),
            unresolved_remote: None,
        };
        let c = config(&l);
        let fix = c.fix.expect("a fix");
        assert_eq!(fix.command_text(), Some("gea config path"));
        assert!(fix.advice_text().is_some(), "{fix:?}");
    }

    #[cfg(unix)]
    #[test]
    fn hosts_toml_readable_by_others_is_a_warning_with_chmod_fix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        std::fs::write(&path, ONE).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut hosts = Hosts::load_at(&path).unwrap();
        let env = MapEnv::new();
        let mut l =
            local(&env, Hosts::empty_at(&path), FakeGit::not_a_repo(), &GlobalOpts::default());
        l.hosts_warnings = hosts.take_warnings().into_iter().map(Error::new).collect();
        let c = config(&l);
        assert_eq!(c.status, super::super::check::Status::Warning, "{c:?}");
        let fix = c.fix.expect("a fix").to_string();
        assert!(fix.starts_with("chmod 600"), "{fix}");
    }

    #[test]
    fn two_disagreeing_token_variables_warn_without_showing_either() {
        let env = MapEnv::new().with("GEA_TOKEN", "secret-one").with("GITEA_TOKEN", "secret-two");
        let c = environment(&env, None);
        assert_eq!(c.status, super::super::check::Status::Warning);
        assert!(c.detail.contains("GEA_TOKEN") && c.detail.contains("GITEA_TOKEN"), "{}", c.detail);
        assert!(!c.detail.contains("secret"), "{}", c.detail);
        assert_eq!(c.fix.unwrap().to_string(), "unset GITEA_TOKEN");
    }

    /// Every problem is reported, with every fix, not only the first.
    #[test]
    fn every_environment_problem_is_reported() {
        let env = MapEnv::new()
            .with("GEA_TOKEN", "one")
            .with("GITEA_TOKEN", "two")
            .with("GEA_ERROR_FORMAT", "yaml");
        let c = environment(&env, None);
        assert_eq!(c.status, super::super::check::Status::Warning);
        assert!(
            c.detail.contains("differ") && c.detail.contains("neither text nor json"),
            "{}",
            c.detail
        );
        assert_eq!(c.fix.unwrap().to_string(), "unset GITEA_TOKEN; unset GEA_ERROR_FORMAT");
    }

    #[test]
    fn a_proxy_is_named_without_its_password() {
        let env = MapEnv::new().with("HTTPS_PROXY", "http://user:hunter2@proxy.example:3128");
        let c = environment(&env, None);
        assert!(c.detail.contains("proxy.example:3128"), "{}", c.detail);
        assert!(!c.detail.contains("hunter2"), "{}", c.detail);
    }

    #[test]
    fn an_unknown_gea_host_with_no_token_suggests_logging_in() {
        let env = MapEnv::new().with("GEA_HOST", "other.example");
        let c = environment(&env, None);
        assert_eq!(c.status, super::super::check::Status::Warning);
        assert!(c.fix.unwrap().to_string().contains("auth login --host other.example"));
    }

    #[test]
    fn no_host_skips_the_host_checks_but_still_checks_git() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let hosts = Hosts::empty_at(&dir.path().join("hosts.toml"));
        let git = FakeGit::not_a_repo().with_version("git version 2.45.1");
        let l = local(&env, hosts, git, &GlobalOpts::default());
        let h = host(&l);
        assert_eq!(h.status, super::super::check::Status::Failed);
        assert!(h.shown_detail().contains("gea auth login"), "{}", h.shown_detail());
        assert_eq!(
            connection(&GlobalOpts::default(), &l).status,
            super::super::check::Status::Skipped
        );
        let g = git_check(&l);
        assert_eq!(g.status, super::super::check::Status::Ok, "{g:?}");
    }

    #[test]
    fn an_unset_header_variable_warns_and_names_only_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("{ONE}headers = {{ \"X-Proxy-Auth\" = \"$PROXY_SECRET\" }}\n");
        let env = MapEnv::new();
        let l = local(
            &env,
            hosts_file(dir.path(), &text),
            FakeGit::not_a_repo(),
            &GlobalOpts::default(),
        );
        let c = connection(&GlobalOpts::default(), &l);
        assert_eq!(c.status, super::super::check::Status::Warning, "{c:?}");
        assert!(c.detail.to_lowercase().contains("x-proxy-auth"), "{}", c.detail);
        assert!(c.fix.is_some());
    }

    #[test]
    fn a_header_value_never_reaches_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("{ONE}headers = {{ \"X-Token\" = \"literal-secret-value\" }}\n");
        let env = MapEnv::new();
        let l = local(
            &env,
            hosts_file(dir.path(), &text),
            FakeGit::not_a_repo(),
            &GlobalOpts::default(),
        );
        let c = connection(&GlobalOpts::default(), &l);
        assert_eq!(c.status, super::super::check::Status::Ok, "{c:?}");
        assert!(!c.detail.contains("literal-secret-value"), "{}", c.detail);
    }

    #[test]
    fn git_without_gea_as_helper_suggests_setup_git() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::not_a_repo().with_version("git version 2.45.1");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        let c = git_check(&l);
        assert_eq!(c.status, super::super::check::Status::Warning, "{c:?}");
        assert!(c.fix.unwrap().to_string().contains("gea auth setup-git --host forge.test"));
    }

    /// Bug this prevents: a helper entry naming a gea that has since moved or been deleted
    /// reported as fine, while git fails every push to the instance.
    #[test]
    fn a_helper_naming_a_missing_gea_warns_with_setup_git() {
        let setup = Fix::shell(&["gea", "auth", "setup-git", "--host", "forge.test"]);
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone/gea");
        let c = helper_check("git version 2.45", "https://forge.test", &gone, setup.clone());
        assert_eq!(c.status, super::super::check::Status::Warning, "{c:?}");
        assert!(c.detail.contains("gone/gea"), "{}", c.detail);
        assert_eq!(c.fix, Some(setup.clone()));
        let exe = std::env::current_exe().unwrap();
        let c = helper_check("git version 2.45", "https://forge.test", &exe, setup);
        assert_eq!(c.status, super::super::check::Status::Ok, "{c:?}");
    }

    fn git_check(l: &Local<'_>) -> Check {
        git(l.git.as_ref(), l)
    }

    /// Bug this prevents: an SSH remote on a hostname two saved instances share reported as
    /// one on a host no saved host names, with a fix that sets the selected one's `ssh_host`
    /// whatever instance the remote is on. It is said for what it is, with the pin that says.
    #[test]
    fn an_ssh_remote_two_instances_share_is_said_to_be_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let two = "active = \"forge.test:3000\"\n[[hosts]]\nname = \"forge.test:3000\"\n\
                   url = \"https://forge.test:3000\"\n[[hosts]]\nname = \"forge.test:4000\"\n\
                   url = \"https://forge.test:4000\"\n";
        let git = FakeGit::repo().with_remote("origin", "git@forge.test:o/r.git");
        let l = local(&env, hosts_file(dir.path(), two), git, &GlobalOpts::default());
        let c = ssh(l.git.as_ref(), &l).expect("an SSH remote is reported");
        assert_eq!(c.status, super::super::check::Status::Warning, "{c:?}");
        assert!(c.detail.contains("forge.test:3000") && c.detail.contains("forge.test:4000"));
        assert!(!c.detail.contains("no saved host"), "{}", c.detail);
        let fix = c.fix.expect("a fix").to_string();
        assert!(fix.contains("repo set-default"), "{fix}");
    }

    /// Bug this prevents: doctor warning that an SSH remote two saved instances share says
    /// nothing of which, in a checkout whose `set-default` pin names the instance: resolution
    /// is settled, and there is nothing to fix.
    #[test]
    fn a_tied_remote_settled_by_a_pin_is_not_warned_about() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let two = "active = \"forge.test:3000\"\n[[hosts]]\nname = \"forge.test:3000\"\n\
                   url = \"https://forge.test:3000\"\n[[hosts]]\nname = \"forge.test:4000\"\n\
                   url = \"https://forge.test:4000\"\n";
        let git = FakeGit::repo()
            .with_remote("origin", "git@forge.test:o/r.git")
            .with_config("remote.origin.gea-resolved", "forge.test:4000/o/r");
        let l = local(&env, hosts_file(dir.path(), two), git, &GlobalOpts::default());
        let c = ssh(l.git.as_ref(), &l);
        assert!(
            c.as_ref().is_none_or(|c| c.status != super::super::check::Status::Warning),
            "{c:?}"
        );
    }

    #[test]
    fn ssh_remote_on_an_unknown_endpoint_suggests_ssh_host() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo().with_remote("origin", "git@work-forge:o/r.git");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        let c = ssh(l.git.as_ref(), &l).expect("an SSH remote is reported");
        assert_eq!(c.status, super::super::check::Status::Warning, "{c:?}");
        let fix = c.fix.unwrap().to_string();
        assert!(fix.contains("config set ssh_host work-forge"), "{fix}");
        assert!(fix.contains("--host forge.test"), "{fix}");
    }

    /// Bug this prevents: a GitHub upstream beside the instance's origin reported as a problem,
    /// with a fix that would point the instance's `ssh_host` at github.com.
    #[test]
    fn an_ssh_remote_on_another_site_beside_one_that_matches_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo()
            .with_remote("origin", "git@forge.test:o/r.git")
            .with_remote("upstream", "git@github.com:them/r.git");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        let c = ssh(l.git.as_ref(), &l).expect("SSH remotes are reported");
        assert_eq!(c.status, super::super::check::Status::Ok, "{c:?}");
        assert!(c.detail.contains("\"origin\" reaches forge.test"), "{}", c.detail);
    }

    /// The unknown remote is the one resolution would use: a warning, naming the matched ones
    /// too, and no fix that would send the instance's SSH traffic to another site.
    #[test]
    fn the_remote_resolution_would_use_warns_and_offers_no_fix_for_another_site() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo()
            .with_remote("origin", "git@github.com:them/r.git")
            .with_remote("mirror", "git@forge.test:o/r.git");
        let mut l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        l.unresolved_remote = Some("origin".to_owned());
        let c = ssh(l.git.as_ref(), &l).expect("reported");
        assert_eq!(c.status, super::super::check::Status::Warning, "{c:?}");
        assert!(c.detail.contains("github.com") && c.detail.contains("\"mirror\""), "{}", c.detail);
        assert!(c.fix.is_none(), "{c:?}");
    }

    /// An endpoint on a neighbouring name is still reported, but given no fix: it may be the
    /// instance's, and it may as well be someone else's.
    #[test]
    fn a_neighbouring_endpoint_warns_with_no_fix() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo().with_remote("origin", "git@ssh.forge.test:o/r.git");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        let c = ssh(l.git.as_ref(), &l).expect("reported");
        assert_eq!(c.status, super::super::check::Status::Warning, "{c:?}");
        assert!(c.fix.is_none(), "{c:?}");
    }

    #[test]
    fn an_endpoint_is_the_instances_only_when_it_plausibly_is() {
        assert!(same_site("forge.test:2222", "forge.test"));
        assert!(same_site("work-forge", "git.example.org"));
        assert!(same_site("[::1]:22", "[::1]"));
        // Not aliases: a machine of their own.
        assert!(!same_site("localhost", "git.example.org"));
        assert!(!same_site("[::1]:22", "git.example.org"));
        assert!(!same_site("[fe80::1]", "git.example.org"));
        // A shared domain is not enough: a public suffix makes strangers look like neighbours.
        assert!(!same_site("ssh.example.org", "git.example.org"));
        assert!(!same_site("evil.co.uk", "forge.co.uk"));
        assert!(!same_site("github.com", "git.example.org"));
        assert!(!same_site("ssh.elsewhere.example", "forge.test"));
    }

    #[test]
    fn no_ssh_remote_and_https_protocol_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo().with_remote("origin", "https://forge.test/o/r.git");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        assert!(ssh(l.git.as_ref(), &l).is_none());
    }

    /// Bug this prevents: doctor's fix for a completion script someone added a line to
    /// overwriting it with a fresh one, losing their line. Such a script is said to be changed
    /// by hand, with no command that writes over it.
    #[test]
    fn a_completion_script_changed_by_hand_gets_no_overwrite() {
        let path = PathBuf::from("/c/gea.fish");
        let edited = Some("complete -c gea\n# gea 0.0.1 dynamic completion\nmine\n".to_owned());
        let c = completion(&[("fish".to_owned(), path, edited)], "gea");
        assert!(c.detail.contains("changed"), "{}", c.detail);
        assert!(c.fix.is_none(), "{:?}", c.fix);
    }

    /// Bug this prevents: an edited `--static` script told to be written again with plain
    /// `gea completion zsh`, which writes the dynamic kind.
    #[test]
    fn an_edited_static_script_is_told_to_use_static() {
        let path = PathBuf::from("/c/_gea");
        let edited = Some("#compdef gea\n# gea 0.0.1 static completion\nmine\n".to_owned());
        let c = completion(&[("zsh".to_owned(), path, edited)], "gea");
        assert!(c.detail.contains("gea completion zsh --static"), "{}", c.detail);
        // A program on a path with a space in it is quoted, as every command doctor names is.
        let path = PathBuf::from("/c/_gea");
        let edited = Some("#compdef gea\n# gea 0.0.1 static completion\nmine\n".to_owned());
        let c = completion(&[("zsh".to_owned(), path, edited)], "/opt/my gea/gea");
        let said = "`'/opt/my gea/gea' completion zsh --static > /c/_gea`";
        assert!(c.detail.contains(said), "{}", c.detail);
    }

    /// A current PowerShell script, as `gea completion powershell` writes it naming `program`.
    fn powershell_naming(program: &str) -> Option<String> {
        let mut text = Vec::new();
        crate::cmd::completion::write_dynamic_for(
            crate::cmd::completion::Shell::PowerShell,
            program,
            &mut text,
        )
        .unwrap();
        Some(String::from_utf8(text).unwrap())
    }

    /// Bug this prevents: doctor warning about a PowerShell script that names a gea's path for
    /// as long as `PATH` held another gea (a shim) or none, with a fix that wrote the same script
    /// back, so the warning never cleared. A script naming a file that is there is fine,
    /// whatever `PATH` holds.
    #[test]
    fn a_powershell_script_naming_a_gea_that_is_there_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let named = dir.path().join("gea");
        let shim = dir.path().join("shim-gea");
        std::fs::write(&named, "").unwrap();
        std::fs::write(&shim, "").unwrap();
        let text = powershell_naming(&named.to_string_lossy());
        let path = PathBuf::from("/c/gea.ps1");
        for on_path in [Some(shim.as_path()), None] {
            let files = [("powershell".to_owned(), path.clone(), text.clone())];
            let c = completion_with(&files, "gea", Some(&named), on_path);
            assert_eq!(c.status, super::super::check::Status::Ok, "{on_path:?}: {}", c.detail);
        }
    }

    /// Bug this prevents: a PowerShell script naming a gea that has since gone (moved, or an old
    /// version removed) going unremarked, though its TAB falls back to whatever `PATH` finds.
    /// Doctor says so, and its fix writes a different script: `gea` when `PATH` has one, this
    /// binary's path when it has none.
    #[test]
    fn a_powershell_script_naming_a_gea_that_is_gone_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("current-gea");
        let on_path = dir.path().join("gea");
        std::fs::write(&exe, "").unwrap();
        std::fs::write(&on_path, "").unwrap();
        let text = powershell_naming("/old/1.0/gea");
        let path = PathBuf::from("/c/gea.ps1");
        let files = [("powershell".to_owned(), path, text)];
        let c = completion_with(&files, "gea", Some(&exe), Some(&on_path));
        assert_eq!(c.status, super::super::check::Status::Warning, "{}", c.detail);
        assert!(c.detail.contains("/old/1.0/gea"), "{}", c.detail);
        let fix = c.fix.expect("a fix").to_string();
        assert!(fix.starts_with("gea completion powershell"), "{fix}");
        let exe_s = exe.to_string_lossy().into_owned();
        let c = completion_with(&files, &exe_s, Some(&exe), None);
        let fix = c.fix.expect("a fix").to_string();
        let words = [exe_s.as_str(), "completion", "powershell"];
        assert!(fix.starts_with(&super::super::check::powershell_line(&words)), "{fix}");
        assert!(fix.starts_with("& "), "{fix}");
    }

    /// Bug this prevents: a PowerShell script that names a gea that has gone, and that the user
    /// has added lines to, offered a fix that wrote over it, losing those lines. Gone or not, an
    /// edited script is never offered a command that writes over it.
    #[test]
    fn an_edited_script_naming_a_gea_that_is_gone_gets_no_overwrite() {
        let text = powershell_naming("/old/1.0/gea").map(|t| format!("{t}my own line\n"));
        let files = [("powershell".to_owned(), PathBuf::from("/c/gea.ps1"), text)];
        let c = completion_with(&files, "gea", None, Some(Path::new("/usr/bin/gea")));
        assert_eq!(c.status, super::super::check::Status::Warning, "{}", c.detail);
        assert!(c.detail.contains("/old/1.0/gea"), "{}", c.detail);
        assert!(c.fix.is_none(), "{:?}", c.fix);
    }

    /// Bug this prevents: a script this version wrote, with the user's own line added after it,
    /// reported as needing attention though it is up to date.
    #[test]
    fn a_current_script_someone_added_to_is_current() {
        let path = PathBuf::from("/c/gea.fish");
        let marker = crate::cmd::completion::marker(crate::cmd::completion::Kind::Dynamic);
        let edited = Some(format!("complete -c gea\n{marker}\ncomplete -c g -w gea\n"));
        let c = completion(&[("fish".to_owned(), path, edited)], "gea");
        assert_eq!(c.status, super::super::check::Status::Ok, "{}", c.detail);
    }

    #[test]
    fn a_completion_file_from_an_older_version_warns_with_the_regenerate_command() {
        let path = PathBuf::from("/home/u/.local/share/bash-completion/completions/gea");
        let old = Some("complete -F _gea gea\n# gea 0.0.1 dynamic completion\n".to_owned());
        let c = completion(&[("bash".to_owned(), path.clone(), old)], "gea");
        assert_eq!(c.status, super::super::check::Status::Warning);
        let fix = c.fix.unwrap().to_string();
        assert!(fix.contains("gea completion bash >"), "{fix}");
        let now = Some(format!(
            "script\n{}\n",
            crate::cmd::completion::marker(crate::cmd::completion::Kind::Dynamic)
        ));
        assert_eq!(
            completion(&[("bash".to_owned(), path, now)], "gea").status,
            super::super::check::Status::Ok
        );
        assert_eq!(completion(&[], "gea").status, super::super::check::Status::Skipped);
        let old = || Some("x\n# gea 0.0.1 dynamic completion\n".to_owned());
        let both = completion(
            &[
                ("bash".to_owned(), PathBuf::from("/b/gea"), old()),
                ("fish".to_owned(), PathBuf::from("/f/gea.fish"), old()),
            ],
            "gea",
        );
        assert!(
            both.detail.contains("/b/gea") && both.detail.contains("/f/gea.fish"),
            "{}",
            both.detail
        );
        assert_eq!(
            both.fix.unwrap().to_string(),
            "gea completion bash > /b/gea; gea completion fish > /f/gea.fish"
        );
        // PowerShell 5.1 has no `&&`, and its `>` writes UTF-16: the fix pipes to Set-Content.
        let ps = completion(
            &[("powershell".to_owned(), PathBuf::from("C:/gea/gea.completion.ps1"), old())],
            "gea",
        );
        assert_eq!(
            ps.fix.unwrap().to_string(),
            "gea completion powershell | Set-Content -LiteralPath 'C:/gea/gea.completion.ps1' -Encoding utf8"
        );
        // Bug this prevents: a gea on a path with a space named in POSIX quoting, which
        // PowerShell reads as a string, not a command to run: it is run with `&`, in
        // PowerShell's own quoting, in the fix and in the advice for an edited script.
        let exe = r"C:\Program Files\gea's\gea.exe";
        let ps = completion(
            &[("powershell".to_owned(), PathBuf::from("C:/gea/gea.completion.ps1"), old())],
            exe,
        );
        assert_eq!(
            ps.fix.unwrap().to_string(),
            r"& 'C:\Program Files\gea''s\gea.exe' completion powershell | Set-Content -LiteralPath 'C:/gea/gea.completion.ps1' -Encoding utf8"
        );
        let edited = Some("x\n# gea 0.0.1 dynamic completion\nmine\n".to_owned());
        let ps = completion(&[("powershell".to_owned(), PathBuf::from("C:/p.ps1"), edited)], exe);
        assert!(
            ps.detail.contains(
                r"`& 'C:\Program Files\gea''s\gea.exe' completion powershell | Set-Content"
            ),
            "{}",
            ps.detail
        );
        // No marker: written by a gea that wrote only static scripts, regenerated as one.
        let unmarked = completion(
            &[(
                "bash".to_owned(),
                PathBuf::from("/b/gea"),
                Some("complete -F _gea gea\n".to_owned()),
            )],
            "gea",
        );
        assert_eq!(unmarked.fix.unwrap().to_string(), "gea completion bash --static > /b/gea");
        let static_old = Some("x\n# gea 0.0.1 static completion\n".to_owned());
        let c = completion(&[("zsh".to_owned(), PathBuf::from("/f/_gea"), static_old)], "gea");
        assert_eq!(c.fix.unwrap().to_string(), "gea completion zsh --static > /f/_gea");
        // A script gea cannot read is its own problem, written again as the default kind.
        let c = completion(&[("bash".to_owned(), PathBuf::from("/b/gea"), None)], "gea");
        assert_eq!(c.detail, "cannot read /b/gea");
        assert_eq!(c.fix.unwrap().to_string(), "gea completion bash > /b/gea");
        // When `gea` on PATH is another file, the fix runs this one, by its quoted path.
        let c =
            completion(&[("bash".to_owned(), PathBuf::from("/b/gea"), None)], "/opt/my gea/gea");
        assert_eq!(c.fix.unwrap().to_string(), "'/opt/my gea/gea' completion bash > /b/gea");
    }

    #[test]
    fn the_completion_fix_runs_this_gea_when_path_has_another() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        assert_eq!(program(Some(&a), Some(&a)), "gea");
        assert_eq!(program(Some(&a), Some(&b)), a.to_string_lossy());
        assert_eq!(program(Some(&a), None), a.to_string_lossy());
        assert_eq!(program(None, None), "gea");
    }

    #[test]
    fn windows_looks_gea_up_with_each_pathext_extension() {
        assert_eq!(command_names(false, Some(".EXE")), ["gea"]);
        assert_eq!(command_names(true, Some(".EXE;.CMD")), ["gea.exe", "gea.cmd"]);
        assert_eq!(command_names(true, None), ["gea.com", "gea.exe", "gea.bat", "gea.cmd"]);
        assert_eq!(command_names(true, Some(" ")).len(), 4);
    }

    /// Bug this prevents: a stray non-executable file named `gea` (a download, a note) taken
    /// for the `gea` a shell would run.
    #[cfg(unix)]
    #[test]
    fn a_file_on_path_without_the_execute_bit_is_not_gea() {
        use std::os::unix::fs::PermissionsExt;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let plain = first.path().join("gea");
        std::fs::write(&plain, "").unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        let exe = second.path().join("gea");
        std::fs::write(&exe, "").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(find_on_path(Some(path), None), Some(exe));
        let only_plain = std::env::join_paths([first.path()]).unwrap();
        assert_eq!(find_on_path(Some(only_plain), None), None);
    }

    #[test]
    fn gea_on_path_that_is_another_file_warns() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        assert_eq!(gea(Some(&a), Some(&a)).status, super::super::check::Status::Ok);
        assert_eq!(gea(Some(&a), Some(&b)).status, super::super::check::Status::Warning);
        assert_eq!(gea(Some(&a), None).status, super::super::check::Status::Warning);
    }
}
