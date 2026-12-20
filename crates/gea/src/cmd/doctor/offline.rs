//! The checks that need no network: each a small function over what was read from disk, the
//! environment and git, so a test hands it exactly the state it is about.

use std::path::{Path, PathBuf};

use gitea_core::config::{Config, ConfigDirSource, Env, GitProtocol, HostEntry, Hosts, Origin};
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
}

impl<'a> Local<'a> {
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
        Self { env, dir, config, hosts, hosts_warnings, selection, git }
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

/// The first `gea` (or `gea.exe`) on `path`, as a shell would find it.
pub fn find_on_path(path: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) { &["gea.exe", "gea"] } else { &["gea"] };
    std::env::split_paths(&path?)
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
        .find(|p| p.is_file())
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
        c.fix = c.fix.or_else(|| Some(Fix::gea(Command::new("config path"))));
        c
    };
    if let Err(e) = &local.config {
        return broken(e);
    }
    if let Some(Err(e)) = &local.hosts {
        return broken(e);
    }
    let detail = format!("{} (from {})", dir.display(), source.describe());
    match local.hosts_warnings.as_slice() {
        [] => Check::ok(CheckName::Config, detail),
        [first, rest @ ..] => {
            let more = match rest.len() {
                0 => String::new(),
                n => format!(" (and {n} more)"),
            };
            Check::warning(
                CheckName::Config,
                format!("{detail}: {}{more}", render::error_headline(first)),
                Fix::from_error(first),
            )
        }
    }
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

/// The variables that are set (names only; a proxy's address without its credentials), and the
/// combinations that will not do what they look like.
pub fn environment(env: &dyn Env, hosts: Option<&Hosts>) -> Check {
    let mut set: Vec<String> = READ.iter().filter_map(|k| env.lookup(k)).map(|v| v.name).collect();
    set.dedup();
    let proxies: Vec<String> = PROXIES
        .iter()
        .filter_map(|k| {
            env.get(k).map(|v| format!("{k}={}", gitea_core::http::redact::without_credentials(&v)))
        })
        .collect();
    let mut detail = match set.as_slice() {
        [] => "none of the variables gea reads are set".to_owned(),
        names => format!("set: {}", names.join(", ")),
    };
    if !proxies.is_empty() {
        detail.push_str(&format!("; proxy: {}", proxies.join(", ")));
    }

    if let (Some(a), Some(b)) = (env.get("GEA_TOKEN"), env.get("GITEA_TOKEN"))
        && a != b
    {
        return Check::warning(
            CheckName::Environment,
            format!("{detail}; GEA_TOKEN and GITEA_TOKEN differ, and gea sends GEA_TOKEN's"),
            Some(Fix::shell(&["unset", "GITEA_TOKEN"])),
        );
    }
    if let Some(found) = ["GEA_HOST", "GITEA_HOST"].iter().find_map(|k| env.lookup(k)) {
        let saved = hosts.is_some_and(|h| matches!(h.resolve(&found.value), Ok(Some(_))));
        let token = gitea_core::config::secrets::TOKEN_VARS.iter().any(|v| env.get(v).is_some());
        if !saved && !token {
            let fix = render::command_with("auth login", &[], Some(&found.value), None);
            return Check::warning(
                CheckName::Environment,
                format!(
                    "{detail}; ${} names a host hosts.toml does not save, and no token is set",
                    found.name
                ),
                Some(Fix::gea(fix)),
            );
        }
    }
    if let Some(value) = env.lookup("GEA_ERROR_FORMAT")
        && value.value.parse::<crate::exit::ErrorFormat>().is_err()
    {
        return Check::warning(
            CheckName::Environment,
            format!("{detail}; ${} is neither text nor json", value.name),
            Some(Fix::shell(&["unset", &value.name])),
        );
    }
    Check::ok(CheckName::Environment, detail)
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
    let helper = git.try_run(&["config", "--get-urlmatch", "credential.helper", &entry.url]);
    match helper {
        Ok(out) if out.ok => {
            if crate::cmd::auth::setup_git::is_gea_helper(out.stdout.trim()) {
                Check::ok(
                    CheckName::Git,
                    format!("{version}; gea is the credential helper for {}", entry.url),
                )
            } else {
                // Never the value: a helper written inline can carry a password.
                Check::warning(
                    CheckName::Git,
                    format!("{version}; another credential helper answers for {}", entry.url),
                    Some(setup()),
                )
            }
        }
        Ok(_) => Check::warning(
            CheckName::Git,
            format!("{version}; no credential helper is set for {}", entry.url),
            Some(setup()),
        ),
        Err(e) => Check::from_error(CheckName::Git, Some(&version), &e),
    }
}

// ---------------------------------------------------------------------------------------- ssh

/// Where SSH remotes connect: each SSH remote of the checkout, matched as repository resolution
/// matches it, and, with `git_protocol = ssh`, how the remotes gea writes will connect. `None`
/// when SSH plays no part here.
pub fn ssh(git: &dyn GitCtx, local: &Local<'_>) -> Option<Check> {
    let hosts = local.hosts()?;
    let targets = hosts.remote_targets();
    let remotes = git.remotes().unwrap_or_default();
    let mut matched: Vec<String> = Vec::new();
    for remote in &remotes {
        let Some(url) = remote.fetch.as_deref() else { continue };
        if !remote_url::parse(url).is_some_and(|u| u.is_ssh_like()) {
            continue;
        }
        match remote_url::resolve(url, &targets) {
            Resolution::Matched { host, .. } | Resolution::NotARepoPath { host, .. } => {
                matched.push(format!("remote {:?} reaches {host}", remote.name));
            }
            Resolution::UnknownHost { url } => {
                let endpoint = url.authority();
                let fix = local.selected().map(|s| {
                    Fix::gea(
                        render::command_with("config set ssh_host", &[&endpoint], None, None)
                            .with_host(s.host.as_str()),
                    )
                });
                return Some(Check::warning(
                    CheckName::Ssh,
                    format!(
                        "remote {:?} connects over SSH to {endpoint}, which no saved host's \
                         ssh_host names",
                        remote.name
                    ),
                    fix,
                ));
            }
            Resolution::Unparseable => {}
        }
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

// --------------------------------------------------------------------------------- completion

/// The installed completion scripts, each judged by the marker on its last line: one this
/// version wrote is current, anything else describes another command tree.
pub fn completion(files: &[(String, PathBuf, Option<String>)]) -> Check {
    if files.is_empty() {
        return Check::skipped(
            CheckName::Completion,
            "no completion script where the installers put one; see gea completion --help",
        );
    }
    for (shell, path, text) in files {
        let current = text.as_deref().is_some_and(crate::cmd::completion::is_current);
        if !current {
            return Check::warning(
                CheckName::Completion,
                format!("{} was written by another version of gea", path.display()),
                Some(Fix::shell(&["gea", "completion", shell]).to_file(path)),
            );
        }
    }
    let listed: Vec<String> = files.iter().map(|(_, p, _)| p.display().to_string()).collect();
    Check::ok(CheckName::Completion, format!("current: {}", listed.join(", ")))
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
        };
        let c = config(&l);
        assert_eq!(c.status, super::super::check::Status::Failed);
        assert!(c.detail.contains("line 1"), "{}", c.detail);
        assert!(c.fix.is_some(), "{c:?}");
        // The checks after it still run: the host one says why it has nothing to say.
        assert_eq!(host(&l).status, super::super::check::Status::Skipped);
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
        assert!(h.fix.unwrap().to_string().contains("gea auth login"));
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

    fn git_check(l: &Local<'_>) -> Check {
        git(l.git.as_ref(), l)
    }

    #[test]
    fn ssh_remote_on_an_unknown_endpoint_suggests_ssh_host() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo().with_remote("origin", "git@ssh.elsewhere.example:o/r.git");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        let c = ssh(l.git.as_ref(), &l).expect("an SSH remote is reported");
        assert_eq!(c.status, super::super::check::Status::Warning, "{c:?}");
        let fix = c.fix.unwrap().to_string();
        assert!(fix.contains("config set ssh_host ssh.elsewhere.example"), "{fix}");
        assert!(fix.contains("--host forge.test"), "{fix}");
    }

    #[test]
    fn no_ssh_remote_and_https_protocol_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let env = MapEnv::new();
        let git = FakeGit::repo().with_remote("origin", "https://forge.test/o/r.git");
        let l = local(&env, hosts_file(dir.path(), ONE), git, &GlobalOpts::default());
        assert!(ssh(l.git.as_ref(), &l).is_none());
    }

    #[test]
    fn a_completion_file_from_an_older_version_warns_with_the_regenerate_command() {
        let path = PathBuf::from("/home/u/.local/share/bash-completion/completions/gea");
        let old = Some("complete -F _gea gea\n# gea 0.0.1 dynamic completion\n".to_owned());
        let c = completion(&[("bash".to_owned(), path.clone(), old)]);
        assert_eq!(c.status, super::super::check::Status::Warning);
        let fix = c.fix.unwrap().to_string();
        assert!(fix.contains("gea completion bash >"), "{fix}");
        let now = Some(format!(
            "script\n{}\n",
            crate::cmd::completion::marker(crate::cmd::completion::Kind::Dynamic)
        ));
        assert_eq!(
            completion(&[("bash".to_owned(), path, now)]).status,
            super::super::check::Status::Ok
        );
        assert_eq!(completion(&[]).status, super::super::check::Status::Skipped);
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
