//! `gea config` — read and write preferences (`config.toml`) and instance settings (on the
//! host's entry in `hosts.toml`).
//!
//! The key set is [`gitea_core::config::Key`], not a list maintained here. That matters twice:
//! an unknown key is rejected with the real list rather than a guess, and a key added to
//! `gitea-core` becomes settable with no edit to this file.
//!
//! `--host` selects a per-host preference override, and names the instance an instance setting
//! belongs to. Reads of a preference prefer the override and fall back to the top-level value,
//! which is what makes `editor` global while `pager` differs for one slow instance.

use crate::output::table::Cell;
use std::path::PathBuf;

use clap::{Args as ClapArgs, Subcommand};
use gitea_core::config::{
    CONFIG_FILE, Config, Env, HOSTS_FILE, HostKey, Hosts, InstanceKey, Key, PrefKey,
};
use gitea_core::error::{ErrorKind, Result, WarningFix};
use serde_json::{Value, json};

use super::auth::common::{self, Setup};
use crate::args::Refusal;
use crate::cmd::support;
use crate::cmd::support::{Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;
use crate::output::{Term, project::FieldKind, project::FieldSpec};

/// `--json` selectable fields for `config list`.
pub(crate) const FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "key", kind: FieldKind::Str, doc: "setting name" },
    FieldSpec { name: "value", kind: FieldKind::Str, doc: "effective value, default included" },
    FieldSpec {
        name: "source",
        kind: FieldKind::Enum(&["host", "config", "instance", "default"]),
        doc: "where the effective value came from",
    },
];

/// `--json` selectable fields for `config path`.
pub(crate) const PATH_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "config", kind: FieldKind::Str, doc: "path of config.toml" },
    FieldSpec { name: "hosts", kind: FieldKind::Str, doc: "path of hosts.toml" },
];

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_HELP: &str = "\
Read and write gea configuration.

Preferences live in config.toml: api_completion, browser, color,
credential_store, editor, git_protocol, http_timeout, oauth_client_id, pager,
prompt. Each may be set globally or, with --host, for one instance only.

Instance settings live on the host's entry in hosts.toml and always need --host:
  ca_file      PEM CA certificate(s) to trust for the instance, beside the system's
               CAs; git trusts it alone, so for git it must hold every CA needed
  client_cert  PEM client certificate, for an instance that requires one; setting
               another, or one the stored key no longer fits (renewed in place),
               clears client_key
  client_key   unencrypted PEM key for client_cert (default: inside client_cert)
  headers      \"Name: value\" sent with every request; \"Name:\" removes one, and a
               value of $NAME is read from the environment each time
  insecure     true skips certificate checks for the instance (prefer ca_file)
  ssh_host     the host[:port] or ~/.ssh/config alias the instance goes by in SSH
               remotes, so git@ALIAS:owner/repo remotes resolve to it; remotes gea
               writes keep the instance's SSH port unless it names one (ALIAS:22)
Files are checked when set and stored as absolute paths. Header values are
never printed: `config get headers` shows <set>, or the $NAME they come from.

git_protocol (https or ssh, default https) is the URL repo clone, repo fork
and repo create give the remotes they add; --ssh or --https overrides it.

api_completion (enabled or disabled, default enabled) is whether shell completion
may ask the instance for values such as issue numbers and labels.

http_timeout is how long a request may go with nothing moving in either
direction before it fails: 30s, 2m, or 0 for no limit (the default). An upload
or download that keeps moving is never cut off; the wait for an answer, which
starts when the whole request is sent, is, so leave time for the server's
slowest work, such as a migration.

`config get` prints the stored value, or nothing if unset; --show-source
prints the value in effect (default included) and where it comes from: host,
config, instance or default. `config list` includes defaults, and with --host
the instance settings too. `config path` prints where config.toml and
hosts.toml live.

Manage aliases with `gea alias`. Tokens are stored separately in the keyring
or hosts.toml, not config.toml.

  gea config list
  gea config get editor
  gea config get pager --show-source --host git.example.org
  gea config path
  gea config set editor 'code --wait'
  gea config set pager cat --host git.example.org     # only for that host
  gea config unset pager --host git.example.org
  gea config set ca_file ./corp-ca.pem --host git.internal
  gea config set ssh_host work-forge --host git.example.org
  gea config set headers 'CF-Access-Client-Secret: $CF_SECRET' --host git.example.org
  gea config set http_timeout 2m
  gea config set git_protocol ssh";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Print one key's stored value (--show-source adds where it comes from)
    Get(GetArgs),
    /// Set one key
    Set(SetArgs),
    /// Remove one key
    Unset(UnsetArgs),
    /// Print every recognized key with its effective value
    List(ListArgs),
    /// Print where config.toml and hosts.toml live
    Path(PathArgs),
}

#[derive(Debug, ClapArgs)]
pub struct GetArgs {
    #[arg(value_name = "KEY", value_parser = KeyParser, hide_possible_values = true)]
    pub key: Key,
    /// Print the effective value and where it comes from (host, config, instance, default)
    #[arg(long)]
    pub show_source: bool,
}

#[derive(Debug, ClapArgs)]
pub struct SetArgs {
    #[arg(value_name = "KEY", value_parser = KeyParser, hide_possible_values = true)]
    pub key: Key,
    #[arg(value_name = "VALUE")]
    pub value: String,
}

#[derive(Debug, ClapArgs)]
pub struct UnsetArgs {
    #[arg(value_name = "KEY", value_parser = KeyParser, hide_possible_values = true)]
    pub key: Key,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {}

#[derive(Debug, ClapArgs)]
pub struct PathArgs {}

/// The KEY parser: [`Key`]'s refusal, which lists every key, as gea's usage error.
fn key(s: &str) -> std::result::Result<Key, Refusal> {
    s.parse().map_err(|e: gitea_core::Error| Refusal::new(e.to_string()))
}

/// [`key`], offering every key's name for completion. The help describes them in prose, so the
/// list is hidden there.
#[derive(Debug, Clone, Copy)]
struct KeyParser;

impl clap::builder::TypedValueParser for KeyParser {
    type Value = Key;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> std::result::Result<Key, clap::Error> {
        let parse: fn(&str) -> std::result::Result<Key, Refusal> = key;
        parse.parse_ref(cmd, arg, value)
    }

    fn possible_values(
        &self,
    ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
        Some(Box::new(Key::all().map(|k| clap::builder::PossibleValue::new(k.as_str()))))
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    match &args.command {
        Cmd::Get(a) => get(globals, a),
        Cmd::Set(a) => set(globals, a),
        Cmd::Unset(a) => unset(globals, a),
        Cmd::List(a) => list(globals, a),
        Cmd::Path(a) => path(globals, a),
    }
}

/// Where a value came from: the `source` field of `config list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// A per-host preference override in `config.toml`.
    Host,
    /// A top-level preference in `config.toml`.
    Config,
    /// An instance setting in `hosts.toml`.
    Instance,
    /// Nothing is stored; the documented default applies.
    Default,
}

impl Source {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Config => "config",
            Self::Instance => "instance",
            Self::Default => "default",
        }
    }
}

/// What a `config` command reads: `config.toml`, and with `--host`, `hosts.toml` and the name of
/// the per-host section `--host` selects.
struct Loaded {
    config: Config,
    /// `None` without `--host`: `hosts.toml` is then not read at all, so one that does not load
    /// does not stand in the way of a preference.
    host: Option<(Hosts, HostKey)>,
    /// `--host` as typed: named with `https://`, an instance setting written for a host saved
    /// over http moves it to https, as `auth login --host https://…` does.
    typed: Option<String>,
    /// The saved address [`Loaded::instance`] moved to https, before and after, said once saved.
    moved: Option<(String, String)>,
}

impl Loaded {
    /// The section is named by [`Hosts::config_key`] rather than as typed: a saved host's section
    /// is under its name as saved, and any other host's under the parser's spelling, so
    /// `--host https://Git.Example.ORG/` addresses the same override table as
    /// `--host git.example.org`, and a host saved under an earlier spelling keeps one section. An
    /// override written under one spelling and read under another is a setting that silently does
    /// nothing.
    fn of(globals: &GlobalOpts) -> Result<Self> {
        let Some(typed) = globals.host.as_deref() else {
            return Ok(Self {
                config: Setup::load_config()?,
                host: None,
                typed: None,
                moved: None,
            });
        };
        let Setup { config, hosts } = Setup::load()?;
        let host = hosts.config_key(typed)?;
        Ok(Self { config, host: Some((hosts, host)), typed: Some(typed.to_owned()), moved: None })
    }

    /// The per-host section `--host` selects, or `None`.
    fn section(&self) -> Option<&HostKey> {
        self.host.as_ref().map(|(_, key)| key)
    }

    /// The configured host an instance setting `key` belongs to, with the saved hosts:
    /// `--host` is required, and must name a host `hosts.toml` has.
    ///
    /// Only a write (`upgrade`) moves a host saved over http to https when `--host` names it
    /// over https: reading or removing a setting changes nothing else.
    fn instance(&mut self, key: InstanceKey, upgrade: bool) -> Result<(&mut Hosts, HostKey)> {
        match &mut self.host {
            Some((hosts, section)) => {
                // A saved host's section is under its saved name; anything else is refused,
                // listing the saved hosts.
                let host = hosts.lookup(section.as_str())?;
                if let Some(typed) = self.typed.as_deref().filter(|t| {
                    upgrade && t.trim().get(..8).is_some_and(|s| s.eq_ignore_ascii_case("https://"))
                }) {
                    // Only the entry `section` names, and only its address: never `active`.
                    self.moved = hosts.move_to_https(typed)?;
                }
                Ok((hosts, host))
            }
            None => Err(no_instance_named(key, &Setup::load()?.hosts)),
        }
    }
}

/// The refusal for instance setting `key` without `--host`, listing the hosts it could name.
fn no_instance_named(key: InstanceKey, hosts: &Hosts) -> gitea_core::Error {
    let known = hosts.known();
    let configured = if known.is_empty() { "none yet".to_owned() } else { known.join(", ") };
    support::usage(format!(
        "{key} is an instance setting; name the instance with --host <HOST> (configured: \
         {configured})"
    ))
}

fn get(globals: &GlobalOpts, args: &GetArgs) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Local(FIELDS))? else {
        return Ok(());
    };
    let mut loaded = Loaded::of(globals)?;
    let found = match args.key {
        Key::Pref(k) => pref_value(&loaded.config, loaded.section().map(HostKey::as_str), k),
        Key::Instance(k) => {
            let (hosts, host) = loaded.instance(k, false)?;
            instance_value(hosts, &host, k)
        }
    };
    let doc = json!({
        "key": args.key.as_str(),
        "value": found.effective,
        "source": found.source.as_str(),
    });
    let human = found.human(args.show_source);
    emit.bind(&Term::detect()).one_text(&doc, |_| human)
}

/// One key's value, as `config get` reports it.
#[derive(Debug, PartialEq, Eq)]
struct Found {
    /// The value stored, or `None` when the key is unset.
    stored: Option<String>,
    /// The value in effect: the stored one, else the documented default (empty when there is
    /// none).
    effective: String,
    source: Source,
}

impl Found {
    /// The human line. Bare `get` prints the *stored* value, so an unset key is an empty line and
    /// a script can tell "unset" from "set to the default" (see the group's `--help`).
    /// `--show-source` answers the other question, "what is in effect, and why": the effective
    /// value and its source, a tab apart.
    fn human(&self, show_source: bool) -> String {
        if show_source {
            format!("{}\t{}\n", self.effective, self.source.as_str())
        } else {
            format!("{}\n", self.stored.as_deref().unwrap_or_default())
        }
    }
}

/// Preference `key` for `host`: stored, effective and source. The source comes from
/// [`pref_source`], which `list` uses too.
fn pref_value(config: &Config, host: Option<&str>, key: PrefKey) -> Found {
    Found {
        stored: config.get(host, key.as_str()),
        effective: config.effective(host, key),
        source: pref_source(config, host, key.as_str()),
    }
}

/// Instance setting `key` of `host`. An unset one has no default value to show.
fn instance_value(hosts: &Hosts, host: &HostKey, key: InstanceKey) -> Found {
    let stored = hosts.instance_get(host, key);
    let source = if stored.is_some() { Source::Instance } else { Source::Default };
    Found { effective: stored.clone().unwrap_or_default(), stored, source }
}

/// `config path`: where the two files live. Reads neither, so it answers on a machine with no
/// configuration at all, which is when the question is usually asked.
fn path(globals: &GlobalOpts, _args: &PathArgs) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Local(PATH_FIELDS))? else {
        return Ok(());
    };
    let files = Files::of(common::env())?;
    emit.bind(&Term::detect()).one_text(&files.doc(), |_| files.human())
}

/// The two configuration files, under [`gitea_core::config::config_dir`].
#[derive(Debug, PartialEq, Eq)]
struct Files {
    config: PathBuf,
    hosts: PathBuf,
}

impl Files {
    fn of(env: &dyn Env) -> Result<Self> {
        let dir = gitea_core::config::config_dir(env)?;
        Ok(Self { config: dir.join(CONFIG_FILE), hosts: dir.join(HOSTS_FILE) })
    }

    /// The `--json` object: exactly [`PATH_FIELDS`].
    fn doc(&self) -> Value {
        json!({ "config": self.config.display().to_string(), "hosts": self.hosts.display().to_string() })
    }

    /// One `name<TAB>path` line per file, the shape `gt config path` prints.
    fn human(&self) -> String {
        format!("config\t{}\nhosts\t{}\n", self.config.display(), self.hosts.display())
    }
}

fn set(globals: &GlobalOpts, args: &SetArgs) -> Result<()> {
    let mut loaded = Loaded::of(globals)?;
    let term = Term::detect();
    match args.key {
        Key::Pref(k) => {
            let host = loaded.section().cloned();
            // `Config::set` owns the value vocabulary, so `config set prompt off` fails naming
            // `enabled`/`disabled` instead of being silently ignored forever.
            loaded.config.set(host.as_ref(), k.as_str(), args.value.trim())?;
            loaded.config.save()?;
            match &host {
                Some(h) => support::note(&term, &format!("{k} set for {h}")),
                None => support::note(&term, &format!("{k} set")),
            }
        }
        Key::Instance(k) => {
            let (hosts, host) = loaded.instance(k, true)?;
            // Files the user names resolve against the shell's directory, not `--cwd`.
            let cwd = std::env::current_dir()?;
            let cleared = hosts.instance_set(&host, k, &args.value, &cwd)?;
            hosts.save()?;
            if let Some((was, now)) = loaded.moved.take() {
                support::warn(&format!(
                    "note: the saved address of {host} changed from {} to {}",
                    gitea_core::http::redact::url(&was),
                    gitea_core::http::redact::url(&now)
                ));
                // git's entries for the old address follow it, where `setup-git` wrote them.
                if let Ok(saved) = Setup::load()
                    && let Some(entry) = saved.hosts.get(&host)
                {
                    crate::cmd::auth::setup_git::move_helpers(
                        crate::runtime::work_dir_git().as_ref(),
                        entry,
                        &was,
                    );
                }
            }
            support::note(&term, &format!("{k} set for {host}"));
            if k == InstanceKey::CaFile {
                support::warn(&gitea_core::context::git::GitTls::ca_file_note(host.as_str()));
            }
            say_cleared(&host, k, &cleared);
        }
    }
    Ok(())
}

/// Say each setting setting `k` cleared for `host`: a new `client_cert` takes the old one's
/// `client_key` with it. On stderr always, since a script that set the pair must learn half of
/// it is gone. The one wording, for `config set` and `auth login --client-cert`.
pub(crate) fn say_cleared(host: &HostKey, k: InstanceKey, cleared: &[InstanceKey]) {
    for gone in cleared {
        support::warn(&format!(
            "note: {gone} cleared for {host}: it belonged to the old {k}; set the new one's if \
             it is not inside {k}"
        ));
    }
}

fn unset(globals: &GlobalOpts, args: &UnsetArgs) -> Result<()> {
    let mut loaded = Loaded::of(globals)?;
    let term = Term::detect();
    let removed: Vec<&'static str> = match args.key {
        Key::Pref(k) => {
            let host = loaded.section().cloned();
            let removed = loaded.config.unset(host.as_ref(), k.as_str())?;
            if removed {
                loaded.config.save()?;
            }
            if removed { vec![k.as_str()] } else { Vec::new() }
        }
        Key::Instance(k) => {
            let (hosts, host) = loaded.instance(k, false)?;
            let removed = hosts.instance_unset(&host, k)?;
            hosts.save_if_dirty()?;
            removed.iter().map(|k| k.as_str()).collect()
        }
    };
    if removed.is_empty() {
        // Not an error: `config unset` in a provisioning script must be idempotent.
        support::note(&term, &format!("{} is not set", args.key));
    } else {
        // `client_cert` takes `client_key` with it; say so rather than leave it to be found.
        support::note(&term, &format!("{} unset", removed.join(" and ")));
    }
    Ok(())
}

fn list(globals: &GlobalOpts, _args: &ListArgs) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Local(FIELDS))? else {
        return Ok(());
    };
    let loaded = Loaded::of(globals)?;
    let config = &loaded.config;
    let term = Term::detect();

    // Keys the file holds that this build does not know. Reported rather than dropped, because
    // `Config` preserves them on save and a user running an older gea must not think a newer
    // one's settings vanished.
    let unknown = config.unknown_keys();
    if !unknown.is_empty() {
        common::warn(&gitea_core::Error::new(unknown_keys(config.path(), &unknown)));
    }

    let mut rows = rows(config, loaded.section().map(HostKey::as_str));
    // Instance settings have no meaning without an instance, so they are listed only for one
    // that is configured; per-host preferences may be listed for any host.
    if let Some((hosts, key)) = &loaded.host
        && hosts.contains(key)
    {
        rows.extend(instance_rows(hosts, key));
    }
    let payload = Value::Array(
        rows.iter()
            .map(|(k, v, s)| json!({ "key": k, "value": v, "source": s.as_str() }))
            .collect(),
    );
    emit.bind(&term).value(payload, |table| {
        table.headers(["KEY", "VALUE", "SOURCE"]);
        for (k, v, s) in &rows {
            table.row([Cell::name(k.as_str()), Cell::name(v.as_str()), Cell::name(s.as_str())]);
        }
    })
}

/// Every preference with its effective value and where that value came from.
///
/// `source` is the part `Config::list` cannot tell you and the part a user actually wants: "why is
/// my pager `cat`?" is answered by `host`, and "why is my editor `vi` when I set it?" by
/// `default`.
fn rows(config: &Config, host: Option<&str>) -> Vec<(String, String, Source)> {
    config
        .list(host)
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value, pref_source(config, host, key)))
        .collect()
}

/// Where preference `key`'s effective value comes from. Shared by `get` and `list`, so the two
/// cannot disagree.
fn pref_source(config: &Config, host: Option<&str>, key: &str) -> Source {
    if host.is_some_and(|h| config.get(Some(h), key) != config.get(None, key)) {
        Source::Host
    } else if config.get(None, key).is_some() {
        Source::Config
    } else {
        Source::Default
    }
}

/// Every instance setting of `host`: `instance` when set, else `default` with an empty value.
fn instance_rows(hosts: &Hosts, host: &HostKey) -> Vec<(String, String, Source)> {
    InstanceKey::ALL
        .iter()
        .map(|&k| match hosts.instance_get(host, k) {
            Some(v) => (k.as_str().to_owned(), v, Source::Instance),
            None => (k.as_str().to_owned(), String::new(), Source::Default),
        })
        .collect()
}

/// The warning for `keys` in the `config.toml` at `path` that this build does not know: kept,
/// not applied, until a newer gea applies them or they are deleted.
pub(crate) fn unknown_keys(path: &std::path::Path, keys: &[String]) -> ErrorKind {
    ErrorKind::Warning {
        problem: format!(
            "{} has {} key(s) this build does not recognise ({}); they are preserved, not applied",
            path.display(),
            keys.len(),
            keys.join(", ")
        ),
        fix: WarningFix::UpgradeOrDelete { path: path.to_owned() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: rejecting a mistyped key without saying what the real ones are, which
    /// leaves the user guessing between `credential_store`, `credentials_store` and
    /// `credential-store`.
    #[test]
    fn an_unknown_key_is_refused_with_the_whole_list() {
        let e = gitea_core::Error::from(key("credentials_store").unwrap_err());
        assert_eq!(e.exit_code(), 2);
        for k in Key::all() {
            assert!(e.to_string().contains(k.as_str()), "{k} missing from: {e}");
        }
        assert_eq!(key("credential_store").unwrap(), Key::Pref(PrefKey::CredentialStore));
    }

    /// Bug this prevents: writing a per-host override under the spelling the user typed, so
    /// `--host https://Git.Example.ORG/` sets a key that `--host git.example.org` cannot read.
    #[test]
    fn a_host_override_is_normalised_before_use() {
        let hosts =
            gitea_core::config::Hosts::empty_at(std::path::Path::new("/nonexistent/hosts.toml"));
        let section = hosts.config_key("https://Git.Example.ORG/").unwrap();
        assert_eq!(section.as_str(), "git.example.org");
    }

    /// `list` must show where a value came from, or a per-host override is invisible and the user
    /// cannot tell it from a global one.
    #[test]
    fn list_attributes_each_value_to_host_config_or_default() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::empty_at(dir.path());
        config.set(None, "editor", "hx").unwrap();
        config.set(Some(&HostKey::parse("git.example.org").unwrap()), "pager", "cat").unwrap();

        let by_key = |host: Option<&str>, want: &str| -> (String, Source) {
            rows(&config, host)
                .into_iter()
                .find(|(k, _, _)| k == want)
                .map(|(_, v, s)| (v, s))
                .expect("every recognized key is listed")
        };
        assert_eq!(by_key(None, "editor"), ("hx".to_owned(), Source::Config));
        assert_eq!(by_key(Some("git.example.org"), "pager"), ("cat".to_owned(), Source::Host));
        // Not set anywhere: `prompt` still lists, with its documented default.
        assert_eq!(by_key(None, "prompt"), ("enabled".to_owned(), Source::Default));
    }

    #[test]
    fn list_with_host_shows_instance_rows_with_source_instance() {
        let dir = tempfile::tempdir().unwrap();
        let mut hosts = Hosts::empty_at(&dir.path().join("hosts.toml"));
        let key = hosts.add_host("git.example.org").unwrap().name.clone();
        hosts.instance_set(&key, InstanceKey::Headers, "X-A: secret", dir.path()).unwrap();
        let rows = instance_rows(&hosts, &key);
        assert_eq!(rows.len(), InstanceKey::ALL.len());
        let headers = rows.iter().find(|(k, _, _)| k == "headers").unwrap();
        assert_eq!((headers.1.as_str(), headers.2), ("x-a: <set>", Source::Instance));
        let ca = rows.iter().find(|(k, _, _)| k == "ca_file").unwrap();
        assert_eq!((ca.1.as_str(), ca.2), ("", Source::Default));
    }

    #[test]
    fn an_instance_key_without_host_names_host() {
        let dir = tempfile::tempdir().unwrap();
        let mut hosts = Hosts::empty_at(&dir.path().join("hosts.toml"));
        hosts.add_host("a.example").unwrap();
        let e = no_instance_named(InstanceKey::CaFile, &hosts);
        assert_eq!(e.exit_code(), 2);
        let msg = e.to_string();
        assert!(msg.contains("--host") && msg.contains("a.example"), "{msg}");
    }

    #[test]
    fn path_prints_both_files_under_gea_config_dir() {
        let env = gitea_core::config::MapEnv::new()
            .with("GEA_CONFIG_DIR", "/etc/gea-test")
            .with("XDG_CONFIG_HOME", "/elsewhere");
        let files = Files::of(&env).unwrap();
        assert_eq!(files.config, PathBuf::from("/etc/gea-test/config.toml"));
        assert_eq!(files.hosts, PathBuf::from("/etc/gea-test/hosts.toml"));
        assert_eq!(
            files.human(),
            "config\t/etc/gea-test/config.toml\nhosts\t/etc/gea-test/hosts.toml\n"
        );
    }

    /// Bug this prevents: the `config path` field table drifting from the object it emits.
    #[test]
    fn path_json_has_exactly_the_declared_fields() {
        let env = gitea_core::config::MapEnv::new().with("GEA_CONFIG_DIR", "/d");
        let doc = Files::of(&env).unwrap().doc();
        let keys: Vec<&str> = doc.as_object().unwrap().keys().map(String::as_str).collect();
        let declared: Vec<&str> = PATH_FIELDS.iter().map(|f| f.name).collect();
        assert_eq!(keys, declared);
        assert_eq!(doc["hosts"], "/d/hosts.toml");
    }

    /// `--show-source` names each of the four places a value can come from, and shows the
    /// default for an unset preference rather than an empty value.
    #[test]
    fn show_source_attributes_host_override_config_instance_and_default() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::empty_at(dir.path());
        config.set(None, "editor", "hx").unwrap();
        config.set(Some(&HostKey::parse("git.example.org").unwrap()), "pager", "cat").unwrap();
        let mut hosts = Hosts::empty_at(&dir.path().join("hosts.toml"));
        let key = hosts.add_host("git.example.org").unwrap().name.clone();
        hosts.instance_set(&key, InstanceKey::Insecure, "true", dir.path()).unwrap();

        let shown = |found: Found| found.human(true);
        let host = Some("git.example.org");
        assert_eq!(shown(pref_value(&config, host, PrefKey::Pager)), "cat\thost\n");
        assert_eq!(shown(pref_value(&config, host, PrefKey::Editor)), "hx\tconfig\n");
        assert_eq!(shown(pref_value(&config, None, PrefKey::Prompt)), "enabled\tdefault\n");
        assert_eq!(shown(pref_value(&config, None, PrefKey::Pager)), "\tdefault\n");
        assert_eq!(shown(instance_value(&hosts, &key, InstanceKey::Insecure)), "true\tinstance\n");
        assert_eq!(shown(instance_value(&hosts, &key, InstanceKey::CaFile)), "\tdefault\n");
    }

    /// Bug this prevents: `--show-source`'s default leaking into bare `get`, whose documented
    /// contract is an empty line for an unset key.
    #[test]
    fn get_without_show_source_is_unchanged_for_unset_keys() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::empty_at(dir.path());
        let prompt = pref_value(&config, None, PrefKey::Prompt);
        assert_eq!(prompt.human(false), "\n");
        assert_eq!(prompt.effective, "enabled", "--json value keeps the effective value");
        let mut config = config;
        config.set(None, "prompt", "disabled").unwrap();
        assert_eq!(pref_value(&config, None, PrefKey::Prompt).human(false), "disabled\n");
    }

    /// Bug this prevents: `config list`'s `--json` field table drifting from the object it emits,
    /// so `--json source` rejects a field the payload has.
    #[test]
    fn the_json_row_emits_exactly_the_declared_fields() {
        let v = json!({ "key": "editor", "value": "hx", "source": Source::Config.as_str() });
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        let declared: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
        assert_eq!(keys, declared);
    }
}
