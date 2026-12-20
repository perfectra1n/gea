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

use clap::{Args as ClapArgs, Subcommand};
use gitea_core::config::{Config, HostKey, Hosts, InstanceKey, Key};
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

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_HELP: &str = "\
Read and write gea configuration.

Preferences live in config.toml: browser, color, credential_store, editor,
http_timeout, oauth_client_id, pager, prompt. Each may be set globally or, with
--host, for one instance only.

Instance settings live on the host's entry in hosts.toml and always need --host:
  ca_file      PEM CA certificate(s) to trust for the instance
  client_cert  PEM client certificate, for an instance that requires one; setting
               it clears client_key, which belonged to the old certificate
  client_key   unencrypted PEM key for client_cert (default: inside client_cert)
  headers      \"Name: value\" sent with every request; \"Name:\" removes one, and a
               value of $NAME is read from the environment each time
  insecure     true skips certificate checks for the instance (prefer ca_file)
Files are checked when set and stored as absolute paths. Header values are
never printed: `config get headers` shows <set>, or the $NAME they come from.

http_timeout is how long a connection may stall, waiting for the next byte,
before a request fails: 30s, 2m, or 0 for no limit (the default). A transfer
that keeps moving is never cut off.

`config get` prints the stored value, or nothing if unset. `config list`
includes defaults, and with --host the instance settings too.

Manage aliases with `gea alias`. Tokens are stored separately in the keyring
or hosts.toml, not config.toml.

  gea config list
  gea config get editor
  gea config set editor 'code --wait'
  gea config set pager cat --host git.example.org     # only for that host
  gea config unset pager --host git.example.org
  gea config set ca_file ./corp-ca.pem --host git.internal
  gea config set headers 'CF-Access-Client-Secret: $CF_SECRET' --host git.example.org
  gea config set http_timeout 2m";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Print one key's stored value (--json adds where it comes from)
    Get(GetArgs),
    /// Set one key
    Set(SetArgs),
    /// Remove one key
    Unset(UnsetArgs),
    /// Print every recognized key with its effective value
    List(ListArgs),
}

#[derive(Debug, ClapArgs)]
pub struct GetArgs {
    #[arg(value_name = "KEY", value_parser = KeyParser, hide_possible_values = true)]
    pub key: Key,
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
            return Ok(Self { config: Setup::load_config()?, host: None });
        };
        let Setup { config, hosts } = Setup::load()?;
        let host = hosts.config_key(typed)?;
        Ok(Self { config, host: Some((hosts, host)) })
    }

    /// The per-host section `--host` selects, or `None`.
    fn section(&self) -> Option<&HostKey> {
        self.host.as_ref().map(|(_, key)| key)
    }

    /// The configured host an instance setting `key` belongs to, with the saved hosts:
    /// `--host` is required, and must name a host `hosts.toml` has.
    fn instance(&mut self, key: InstanceKey) -> Result<(&mut Hosts, HostKey)> {
        match &mut self.host {
            Some((hosts, section)) => {
                // A saved host's section is under its saved name; anything else is refused,
                // listing the saved hosts.
                let host = hosts.lookup(section.as_str())?;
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
    let (value, source) = match args.key {
        Key::Pref(k) => {
            let host = loaded.section().map(HostKey::as_str);
            let value = loaded.config.get(host, k.as_str());
            (value, pref_source(&loaded.config, host, k.as_str()))
        }
        Key::Instance(k) => {
            let (hosts, host) = loaded.instance(k)?;
            let value = hosts.instance_get(&host, k);
            let source = if value.is_some() { Source::Instance } else { Source::Default };
            (value, source)
        }
    };
    // An unset key prints an empty line, not the default: see the group's `--help`. The JSON
    // view says so through `source`.
    let value = value.unwrap_or_default();
    let doc = json!({ "key": args.key.as_str(), "value": value, "source": source.as_str() });
    emit.bind(&Term::detect()).one_text(&doc, |_| format!("{value}\n"))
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
            let (hosts, host) = loaded.instance(k)?;
            // Files the user names resolve against the shell's directory, not `--cwd`.
            let cwd = std::env::current_dir()?;
            let cleared = hosts.instance_set(&host, k, &args.value, &cwd)?;
            hosts.save()?;
            support::note(&term, &format!("{k} set for {host}"));
            // A new `client_cert` takes the old one's `client_key` with it: said on stderr
            // always, since a script that set the pair must learn half of it is gone.
            for gone in cleared {
                support::warn(&format!(
                    "note: {gone} cleared for {host}: it belonged to the old {k}; set the new \
                     one's if it is not inside {k}"
                ));
            }
        }
    }
    Ok(())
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
            let (hosts, host) = loaded.instance(k)?;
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
            table.row([k.as_str(), v.as_str(), s.as_str()]);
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
    use gitea_core::config::PrefKey;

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
