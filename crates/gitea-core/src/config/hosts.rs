//! `hosts.toml` — which Gitea instances we know about and who we are on each.
//!
//! **A host holds a named list of logins, not a single entry.** This follows `tea` rather
//! than `gh`, and it is the one place where `gh`'s data model is simply not expressive
//! enough: `gh`'s `hosts.yml` is a map keyed by hostname, so a second account on the same
//! host is unrepresentable. That is not an exotic case — a maintainer with a personal
//! account and a bot/CI account on the same Codeberg, or a work and a personal identity on
//! one self-hosted instance, hits it immediately.
//!
//! ```toml
//! active = "git.example.org"
//!
//! [[hosts]]
//! name = "git.example.org"
//! url = "https://git.example.org"
//! active_login = "perf3ct"
//! credential_store = "keyring"   # cached probe result, see `super::secrets`
//!
//!   [[hosts.logins]]
//!   user = "perf3ct"
//!   # the token lives in the credential store, NOT here — unless that store is `file`
//! ```

use std::path::{Path, PathBuf};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::instance::{
    HeaderSpec, Insecure, InstanceKey, InstanceSettings, PemPath, SshHost, holds_private_key,
};
use super::secrets::CredentialStore;
use super::{Env, HOSTS_FILE, invalid_toml, write_atomic};
use crate::context::remote_url::RemoteTarget;
use crate::dry_run::shell_word;
use crate::error::{Error, ErrorKind, Result, WarningFix, local_failure, usage};
use crate::http::connection::{IdentityError, IdentityFault, load_identity, load_roots};
use crate::types::Scope;
use crate::types::TypedUrl;

// ------------------------------------------------------------------------------ HostKey

/// A host's identity: `host[:port][/subpath]`, normalized.
///
/// The subpath is part of the identity, not decoration. Gitea's `ROOT_URL` may carry a
/// path prefix (`https://example.org/gitea/`), and two Gitea instances behind one
/// reverse proxy at different prefixes are genuinely different hosts. Dropping the prefix
/// would make them collide and send requests to the wrong instance.
///
/// Normalization, and why each rule exists:
///
/// * scheme and credentials are stripped — `https://u:t@h/o/r` and `h` are the same host,
///   and retaining the credentials would risk them turning up in an error message;
/// * the authority is lowercased (DNS is case-insensitive) but the subpath is **not**
///   (URL paths are case-sensitive);
/// * ports 80 and 443 are dropped, since `host:443` and `host` are the same instance, while
///   `host:3000` is a different one and must be kept;
/// * a trailing `api/v1` is dropped, because pasting the API base URL into
///   `gea auth login --host` is the single most common way to get this wrong.
///
/// **A saved host's name is the exception.** [`HostEntry::name`] is the name as `hosts.toml`
/// saves it, kept as written for good: it is what the host's keyring entries and file tokens are
/// filed under, and a host saved before the parser spelled internationalised names and IP
/// addresses as it does now (`bücher.example`, `0x7f.1`) keeps its earlier spelling. Such a name
/// is compared as it is only with a name typed exactly so; [`HostKey::same_host`] reads it
/// first, [`Hosts::resolve`] is how anything typed is matched to a saved host, and
/// [`Hosts::find`] how anything seen (a remote, git's `host=`) is. Everything kept per host
/// (credentials, `active`, a `config.toml` section) is kept under the saved name.
///
/// **No name is printed with credentials**: its [`Display`](std::fmt::Display) (and `Debug`) —
/// what every message, hint and listing prints a host by — never shows one. A saved name written
/// with them (`https://me:TOKEN@git.example.org`, by hand: gea never saves one) is used as
/// [`HostKey::parse`] reads it, `git.example.org` — the name gea used for it, and filed its
/// credentials under, before saved names were kept as written, so they are still found —
/// and [`Hosts::load_at`] warns, once, to remove them from the file; any write saves it so. One
/// that does not read as a host, where nothing can say where the credentials end, or that without
/// them names an instance another entry is saved for (renamed, the two would be one name), is
/// kept as written and printed masked, and [`Hosts::resolve`] selects it by that masked form.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HostKey(String);

impl std::fmt::Debug for HostKey {
    /// As [`Display`](std::fmt::Display) prints it: a `--debug` transcript never shows a
    /// credential a saved name was written with either.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("HostKey").field(&self.to_string()).finish()
    }
}

impl HostKey {
    /// Parses and normalizes user input: a bare host, `host:port`, `host/subpath`, or a
    /// full URL.
    pub fn parse(input: &str) -> Result<Self> {
        let t = input.trim();
        // Quoted masked: a host typed as a URL may carry a password, and a malformed one is
        // exactly the case that is quoted back.
        let bad = |why: &str| {
            let shown = crate::http::redact::typed(input);
            usage(format!("{shown:?} is not a usable host: {why}"))
        };

        // Read by the WHATWG standard, as the request will be; a value it reads otherwise than
        // it was evidently meant (an `@` in the path, a `/` in a password) is refused. Beyond
        // that the standard is permissive: a bare intranet name, an IP literal and a `.local`
        // mDNS name are all hosts, and an unreachable one reports a DNS error, a far clearer
        // diagnosis than a validation message from here.
        let parsed = TypedUrl::parse_site(t).map_err(bad)?;
        let (host, port, path) = (parsed.host(), parsed.port(), parsed.path());

        let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.len() >= 2 && segments[segments.len() - 2..] == ["api", "v1"] {
            segments.truncate(segments.len() - 2);
        }

        let mut out = String::from(host);
        if let Some(p) = port
            && p != 80
            && p != 443
        {
            out.push(':');
            out.push_str(&p.to_string());
        }
        for s in segments {
            out.push('/');
            out.push_str(s);
        }
        Ok(Self(out))
    }

    /// A name as `hosts.toml`, or a `config.toml` section, saves it: kept as written, unread,
    /// unless it holds credentials ([`HostKey::without_credentials`]).
    pub(crate) fn saved(name: &str) -> Self {
        let written = Self(name.to_owned());
        written.without_credentials().unwrap_or(written)
    }

    /// The name a saved one written with credentials in it is used under: as [`HostKey::parse`]
    /// reads it, which leaves them out. `None` for a name without credentials, and for one that
    /// does not read as a host, where no reading can say where they end: that one is kept as
    /// written, and printed masked.
    fn without_credentials(&self) -> Option<Self> {
        if !self.holds_credentials() {
            return None;
        }
        Self::parse(&self.0).ok()
    }

    /// Whether the name, as written, holds credentials: a userinfo, or, in a name that does not
    /// read as a host, an `@`, which no host name has.
    pub fn holds_credentials(&self) -> bool {
        match TypedUrl::parse(&self.0) {
            Ok(read) => read.has_credentials(),
            Err(_) => self.0.contains('@'),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `host[:port]`, without the subpath.
    pub fn authority(&self) -> &str {
        self.0.split('/').next().unwrap_or(&self.0)
    }

    /// The hostname alone, without port or subpath.
    pub fn host(&self) -> &str {
        let a = self.authority();
        match a.strip_prefix('[') {
            // IPv6 literal: the port, if any, follows the closing bracket.
            Some(_) => a.split_once("]:").map_or(a, |(h, _)| &a[..h.len() + 1]),
            None => a.split_once(':').map_or(a, |(h, _)| h),
        }
    }

    pub fn port(&self) -> Option<u16> {
        split_port(self.authority()).ok().and_then(|(_, p)| p)
    }

    /// This name read as a host, by [`HostKey::parse`]: a saved name as the parser spells it now
    /// (`https://Bücher.Example/gitea/` is `xn--bcher-kva.example/gitea`), or the name as it is
    /// when it no longer reads as a host. What to take a saved name's parts from.
    pub fn as_read(&self) -> HostKey {
        Self::parse(&self.0).unwrap_or_else(|_| self.clone())
    }

    /// The path prefix, without leading or trailing slashes. Empty for a root install.
    ///
    /// Of the name as it is; a saved one's is [`HostKey::as_read`]'s.
    pub fn subpath(&self) -> &str {
        self.0.split_once('/').map_or("", |(_, p)| p)
    }

    /// Whether `seen`, a host as some other source spells it (a git remote's, git's `host=`, a
    /// typed URL's), names this host, compared by `part`.
    ///
    /// The one comparison of two hosts. Both sides are read by [`HostKey::parse`], the one
    /// reading of a host (the WHATWG standard's: case-folded, IDNA-mapped, an IP address in its
    /// usual form, a default port dropped): `seen` because nothing has read it yet, and `self`
    /// again because a name kept as `hosts.toml` saves it was never read. So `bücher.example` is
    /// `xn--bcher-kva.example`, and `0x7f.1` is `127.0.0.1`. A saved name that no longer reads
    /// as a host is the same host only as `seen` spelled exactly as it is saved.
    pub fn same_host(&self, seen: &str, part: HostPart) -> bool {
        let (Ok(saved), Ok(seen)) = (Self::parse(&self.0), Self::parse(seen)) else {
            return self.0 == seen.trim();
        };
        match part {
            HostPart::Hostname => saved.host() == seen.host(),
            HostPart::Authority => saved.authority() == seen.authority(),
            HostPart::Site => saved == seen,
        }
    }
}

/// `url` with the credentials it may hold left out, for an address a remedy names: read around
/// as [`without_userinfo`] reads it, and where it cannot be (a `/` in the password), everything
/// up to the last `@` of the address dropped, never a `<redacted>` that names no host.
fn without_credentials(url: &str) -> String {
    match without_userinfo(url) {
        Some(Ok(clean)) => clean,
        Some(Err(())) => match url.split_once("://") {
            Some((scheme, rest)) => {
                format!("{scheme}://{}", rest.rsplit_once('@').map_or(rest, |(_, host)| host))
            }
            None => crate::http::redact::url(url).into_owned(),
        },
        None => url.to_owned(),
    }
}

/// Has `merged`'s `active` name a host it saves: this run's choice of a host another gea removed
/// meanwhile (`auth switch b` racing `auth logout --host b`) would leave a file naming a host it
/// does not have. The host the other gea left active (`theirs`) is kept when it is saved, else
/// none is, and the note saying so returned, for the caller to say once the file is written.
fn keep_active_saved(merged: &mut toml::Table, theirs: Option<&str>) -> Option<String> {
    let names: Vec<String> = merged
        .get("hosts")
        .and_then(toml::Value::as_array)
        .map(|hosts| {
            hosts
                .iter()
                .filter_map(|h| h.get("name").and_then(toml::Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let saved = |active: &str| {
        names.iter().any(|n| n == active || HostKey::saved(n).same_host(active, HostPart::Site))
    };
    let active = merged.get("active").and_then(toml::Value::as_str).map(str::to_owned)?;
    if saved(&active) {
        return None;
    }
    // Never one nobody chose: where the other gea left none it saves, none is active.
    let instead = theirs.filter(|t| saved(t)).map(str::to_owned);
    let now = match &instead {
        Some(name) => {
            merged.insert("active".to_owned(), toml::Value::String(name.clone()));
            format!("the active host stays {name}")
        }
        None => {
            merged.remove("active");
            "no host is active".to_owned()
        }
    };
    // raw on purpose: the names hosts.toml saves, which the user gave
    Some(format!(
        "warning: {active} was not made the active host: another gea removed it meanwhile; {now}"
    ))
}

/// Each host's `active_login` in `table`, by the host's name.
fn active_logins(table: &toml::Table) -> Vec<(String, String)> {
    hosts_in(table)
        .filter_map(|h| {
            let name = h.get("name").and_then(toml::Value::as_str)?;
            let active = h.get("active_login").and_then(toml::Value::as_str)?;
            Some((name.to_owned(), active.to_owned()))
        })
        .collect()
}

/// Has each host's `active_login` in `merged` name one of its logins: this run's choice of a
/// login another gea logged out meanwhile (`auth switch --login bob` racing `auth logout --login
/// bob`) would leave a host whose active login is nobody. The one the other gea left active
/// (`theirs`) is kept where it is a login there, else none is; the notes saying so returned,
/// for the caller to say once the file is written.
fn keep_active_logins_saved(merged: &mut toml::Table, theirs: &[(String, String)]) -> Vec<String> {
    let mut notes = Vec::new();
    let Some(toml::Value::Array(hosts)) = merged.get_mut("hosts") else { return notes };
    for host in hosts.iter_mut().filter_map(toml::Value::as_table_mut) {
        let users: Vec<String> = host
            .get("logins")
            .and_then(toml::Value::as_array)
            .map(|ls| {
                ls.iter()
                    .filter_map(|l| l.get("user").and_then(toml::Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let Some(active) = host.get("active_login").and_then(toml::Value::as_str) else { continue };
        if users.iter().any(|u| u == active) {
            continue;
        }
        let active = active.to_owned();
        let name = host.get("name").and_then(toml::Value::as_str).unwrap_or_default().to_owned();
        let theirs = theirs.iter().find(|(n, _)| *n == name).map(|(_, a)| a.clone());
        // As the file already had it: not the merge's doing, and no business of this save.
        if theirs.as_deref() == Some(active.as_str()) {
            continue;
        }
        let instead = theirs.filter(|a| users.contains(a));
        let now = match &instead {
            Some(login) => {
                host.insert("active_login".to_owned(), toml::Value::String(login.clone()));
                format!("{login} stays the active login there")
            }
            None => {
                host.remove("active_login");
                "no login is active there".to_owned()
            }
        };
        // raw on purpose: the names hosts.toml saves, which the user gave
        notes.push(format!(
            "warning: {active} was not made the active login on {name}: another gea logged it \
             out meanwhile; {now}"
        ));
    }
    notes
}

/// Two entries of `hosts.toml` breaking a rule every change keeps alone, for
/// [`Hosts::keeps_its_rules`].
enum Clash {
    /// Both saved at `url`.
    Address { a: HostKey, b: HostKey, url: String },
    /// `alias`, `a`'s `ssh_host`, overlapping `b`'s.
    Alias { a: HostKey, b: HostKey, alias: String },
}

impl Clash {
    /// Whether `other` is this clash, of the same kind between the same two entries, in either
    /// order.
    fn same(&self, other: &Clash) -> bool {
        let pair = |a: &HostKey, b: &HostKey, c: &HostKey, d: &HostKey| {
            (a == c && b == d) || (a == d && b == c)
        };
        match (self, other) {
            (Clash::Address { a, b, .. }, Clash::Address { a: c, b: d, .. })
            | (Clash::Alias { a, b, .. }, Clash::Alias { a: c, b: d, .. }) => pair(a, b, c, d),
            _ => false,
        }
    }
}

/// What two spellings of a host must share to name the same one, for [`HostKey::same_host`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPart {
    /// The hostname alone: an ssh remote's port is not the port the API listens on.
    Hostname,
    /// `host[:port]`: the server, whatever subpath it serves an instance under. A subpath is
    /// matched afterwards, by [`longest_subpath_prefix`].
    Authority,
    /// `host[:port][/subpath]`: the instance.
    Site,
}

impl std::fmt::Display for HostKey {
    /// The one way a host is printed, in a message, a hint or a listing: the name, masked
    /// ([`redact::typed`](crate::http::redact::typed)) when a saved one is kept with credentials
    /// in it (see [`HostKey`]). [`Hosts::resolve`] selects a saved host by this form too, so a
    /// command printed with it runs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.holds_credentials() {
            f.write_str(&crate::http::redact::typed(&self.0))
        } else {
            f.write_str(&self.0)
        }
    }
}

impl std::str::FromStr for HostKey {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for HostKey {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

/// A saved name, as written: see [`HostKey`]. A hand-edited `name = "https://Git.Example.Org/"`
/// is still found by `git.example.org`, through [`Hosts::resolve`]. Credentials in it are left
/// out by [`Hosts::load_at`], the one place a name is read from the file, which warns about them.
fn saved_name<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<HostKey, D::Error> {
    String::deserialize(d).map(HostKey)
}

fn saved_active<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<HostKey>, D::Error> {
    Option::<String>::deserialize(d).map(|o| o.map(HostKey))
}

/// Splits `host[:port]`, handling bracketed IPv6 literals.
pub(crate) fn split_port(
    authority: &str,
) -> std::result::Result<(&str, Option<u16>), &'static str> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']').ok_or("unterminated IPv6 literal")?;
        let after = &rest[end + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p),
            None if after.is_empty() => None,
            None => return Err("junk after IPv6 literal"),
        };
        (&authority[..end + 2], port)
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    let port = match port {
        None => None,
        Some("") => return Err("empty port"),
        Some(p) => Some(p.parse::<u16>().map_err(|_| "port is not a number")?),
    };
    Ok((host, port))
}

// -------------------------------------------------------------------------------- Login

/// One identity on a host.
///
/// `token` is populated **only** when the file credential store is in use. With the keyring
/// or an environment variable, this field stays `None` and the secret never touches disk.
#[derive(Serialize, Deserialize, Default)]
pub struct Login {
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_secret")]
    pub token: Option<SecretString>,
    /// The scopes the token was created with, recorded at login time.
    ///
    /// Gitea does not report a token's scopes over the API, so this is the only way an
    /// `InsufficientScope` error can say `token has: read:repository` instead of
    /// `unknown`. It is advisory: a token created outside `gea` has no record here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<Scope>,
    /// Which kind of credential is filed for this login: `"pat"` or `"oauth2"`.
    ///
    /// **Advisory, and never load-bearing.** The credential store is the single source of truth;
    /// whatever reads a credential parses it and decides. This exists so `auth status` can say
    /// "OAuth session" while the keyring is locked, and so someone reading this file can see why
    /// a login has no token line.
    ///
    /// Nothing may depend on it, because a `gea` older than the catch-all on `Login` (0.2.x)
    /// silently drops it when it saves the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The web-session credential document, when the file store holds it.
    ///
    /// Separate from `token` because the two authenticate different things and neither can
    /// substitute for the other: `token` is sent as `Authorization` to `/api/v1`, and this is a
    /// cookie sent to the web root, which is the only way to reach a route Gitea never gave an
    /// API (see `gitea_core::web`). A login may hold one, both, or neither.
    ///
    /// Carries the same caveat as `kind`: a `gea` older than the catch-all on `Login` **drops
    /// this field** when it saves the file. The consequence is one re-login, not a corrupt file,
    /// and `auth status` reports the slot as empty rather than broken.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opt_secret")]
    pub web_session: Option<SecretString>,
    /// For a login that signs with an SSH key, the key's `SHA256:` fingerprint: public, so kept
    /// here, where `auth login` can see which other hosts sign with the same key without reading
    /// their credentials. Advisory, as `kind` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_key: Option<String>,
    /// Keys this build does not know, written by a newer gea, kept so a save does not drop
    /// them. See [`HostEntry::unknown_keys`].
    #[serde(flatten)]
    extra: toml::Table,
}

impl Login {
    pub fn new(user: impl Into<String>) -> Self {
        Self { user: user.into(), ..Self::default() }
    }
}

/// Hand-written so a token can never reach a log line, a panic message, or `--debug`
/// output through a derived `Debug`. `SecretString` already redacts itself, but a derive
/// here would still be one `#[derive(Debug)]` away from leaking if the field type changed.
impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("user", &self.user)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("web_session", &self.web_session.as_ref().map(|_| "<redacted>"))
            .field("scopes", &self.scopes)
            .field("kind", &self.kind)
            .field("ssh_key", &self.ssh_key)
            .finish()
    }
}

/// `secrecy` 0.10's serde support is behind a feature we do not enable, and enabling it
/// would make *every* `SecretString` in the crate silently serializable. Doing it by hand
/// here keeps the blast radius to this one field.
mod opt_secret {
    use super::{ExposeSecret, SecretString};
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(
        v: &Option<SecretString>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match v {
            Some(t) => s.serialize_str(t.expose_secret()),
            None => s.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<SecretString>, D::Error> {
        // serde hands us a plain `String`. Copy it into a `SecretString` and then wipe the
        // original: `String::into_boxed_str` may reallocate, which would leave the token
        // sitting in freed heap memory for the rest of the process's life.
        let mut plain = Option::<String>::deserialize(d)?;
        let out = plain.as_deref().filter(|s| !s.is_empty()).map(SecretString::from);
        if let Some(s) = plain.as_mut() {
            zeroize::Zeroize::zeroize(s);
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------- HostEntry

/// A configured Gitea instance.
#[derive(Debug, Serialize, Deserialize)]
pub struct HostEntry {
    /// The name as saved, for good: see [`HostKey`].
    #[serde(deserialize_with = "saved_name")]
    pub name: HostKey,
    /// The instance base URL including scheme, e.g. `https://example.org/gitea`. Stored
    /// rather than derived because the scheme is not recoverable from [`HostKey`], and
    /// guessing `https` for a `http://localhost:3000` dev instance would break it.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_login: Option<String>,
    /// The credential store that last worked for this host — a cached probe result, not a
    /// preference. See [`super::secrets`] for why caching it matters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_store: Option<CredentialStore>,
    /// How to reach the instance: CA, client certificate, headers, certificate checks. See
    /// [`super::instance`].
    #[serde(flatten)]
    pub settings: InstanceSettings,
    /// Keys this build does not know, written by a newer gea, kept so a save does not drop
    /// them. Declared after `settings` so serde hands this only what nothing else claimed.
    #[serde(flatten)]
    extra: toml::Table,
    /// Serialized last so the TOML emitter puts the `[[hosts.logins]]` sub-tables after
    /// this host's scalar keys; TOML has no way to express a value after a sub-table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub logins: Vec<Login>,
    /// Where the entry came from, never itself saved: `hosts.toml`, or the environment, for this
    /// run only ([`Hosts::adopt_env_host`]).
    #[serde(skip)]
    pub origin: Origin,
}

/// Where a [`HostEntry`] came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Origin {
    /// Loaded from `hosts.toml`, or added to it by this run (a login).
    #[default]
    File,
    /// Adopted for this run from a host and a token in the environment, and never saved: there
    /// is nothing on disk to remove.
    Env,
}

impl HostEntry {
    fn remote_target(&self) -> RemoteTarget<'_> {
        RemoteTarget { key: &self.name, ssh_host: self.settings.ssh_host.as_ref() }
    }

    /// Builds an entry from anything the user might type for `--host`: `git.example.org`,
    /// `localhost:3000`, `https://example.org/gitea`.
    pub fn from_input(input: &str) -> Result<Self> {
        let name = HostKey::parse(input)?;
        let scheme = scheme_for(input, &name);
        let url = format!("{scheme}://{name}");
        Ok(Self {
            name,
            url,
            active_login: None,
            credential_store: None,
            settings: InstanceSettings::default(),
            extra: toml::Table::new(),
            logins: Vec::new(),
            origin: Origin::File,
        })
    }

    /// What a printed `--host` must say for this host, when its saved name will not do: the
    /// whole address, for a host whose name alone a later run would read with another scheme —
    /// a plain-http one off localhost, as `GEA_HOST=http://…` adopts or `http://` saves. `None`
    /// when the name reads back to this scheme, which is every https host and a local one.
    pub fn host_flag(&self) -> Option<String> {
        let scheme = |url: &str| url.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
        let named = scheme_for(self.name.as_str(), &self.name);
        (scheme(&self.url).as_deref() != Some(named)).then(|| self.url.clone())
    }

    /// Keys in this host's table, and its logins', that this build does not recognise. They
    /// are kept on save; the caller may warn about them.
    pub fn unknown_keys(&self) -> impl Iterator<Item = &str> {
        self.extra.keys().chain(self.logins.iter().flat_map(|l| l.extra.keys())).map(String::as_str)
    }

    /// Whether a request over `protocol` to `authority` (git's credential `protocol=` and
    /// `host=`) goes where this instance is saved as being: the same scheme, `http` or `https`
    /// only, and the same effective port (443 is https's when none is written, 80 http's), or the
    /// safe upgrade, https to an instance saved as http, by the rule the transport follows a
    /// redirect there by (`same_port_upgraded`): both on the schemes'
    /// default ports (`http://h` and `https://h`), or the same port written out
    /// (`http://h:3000` and `https://h:3000`). The host itself is matched by
    /// [`Hosts::match_prefix`]. So a token saved for `https://h` is never handed to `http://h`
    /// or to `https://h:80`, one saved for `http://h:3000` never to `https://h`, and one goes
    /// over plain http only to an instance saved as `http://`.
    pub fn serves_origin(&self, protocol: &str, authority: &str) -> bool {
        let protocol = protocol.to_ascii_lowercase();
        let asked = format!("{protocol}://{authority}/");
        match protocol.as_str() {
            "http" | "https" if same_origin(&self.url, &asked) => true,
            // The one step allowed: an instance saved as http reached over https, a safer road to
            // the same host. On the same port written out, or both on the schemes' defaults.
            // Never the other way: a token saved for https never travels over http.
            "https" => upgraded(&self.url, &asked),
            _ => false,
        }
    }

    /// Whether a URL that names this instance with a scheme (`GEA_HOST=https://h`) names it as
    /// it is saved: the same scheme and effective port, as [`HostEntry::serves_origin`] matches
    /// git's request. A name with no scheme is the saved host's, whatever its scheme.
    pub fn named_by(&self, named: &str) -> bool {
        !named.contains("://") || same_origin(&self.url, named)
    }

    /// The REST base, e.g. `https://example.org/gitea/api/v1`.
    pub fn api_base(&self) -> String {
        format!("{}/api/v1", self.url.trim_end_matches('/'))
    }

    /// Where a user creates a token. Named in `TokenRejected` and `InsufficientScope`
    /// remedies, so it has to be a URL that can be pasted into a browser.
    pub fn token_settings_url(&self) -> String {
        format!("{}/user/settings/applications", self.url.trim_end_matches('/'))
    }

    pub fn login(&self, user: &str) -> Option<&Login> {
        self.logins.iter().find(|l| l.user == user)
    }

    pub fn login_mut(&mut self, user: &str) -> Option<&mut Login> {
        self.logins.iter_mut().find(|l| l.user == user)
    }
}

/// Picks a scheme when the input did not carry one.
///
/// `https` everywhere except loopback, where a bare `localhost:3000` is overwhelmingly a
/// development or test instance served over plain HTTP; guessing `https` there produces a
/// TLS handshake error that reads like a broken server.
fn scheme_for(input: &str, key: &HostKey) -> &'static str {
    if let Some((scheme, _)) = input.trim().split_once("://")
        && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
    {
        return if scheme.eq_ignore_ascii_case("http") { "http" } else { "https" };
    }
    match key.host() {
        "localhost" | "127.0.0.1" | "[::1]" => "http",
        _ => "https",
    }
}

// -------------------------------------------------------------------------------- Hosts

/// The `[[hosts]]` tables of a `hosts.toml` read as a table.
fn hosts_in(file: &toml::Table) -> impl Iterator<Item = &toml::Table> {
    file.get("hosts")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table)
}

/// Whether the `[[hosts]]` table `t` is the one saved under `key`.
fn named(t: &toml::Table, key: &HostKey) -> bool {
    t.get("name").and_then(toml::Value::as_str) == Some(key.as_str())
}

#[derive(Default, Deserialize)]
struct HostsFile {
    #[serde(default, deserialize_with = "saved_active")]
    active: Option<HostKey>,
    #[serde(default)]
    hosts: Vec<HostEntry>,
    /// Keys this build does not know, written by a newer gea, kept so a save does not drop
    /// them, as a host's and a login's are.
    #[serde(flatten)]
    extra: toml::Table,
}

/// What [`Hosts::save`] writes: [`HostsFile`] without the hosts adopted for one run.
#[derive(Serialize)]
struct SavedHosts<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    active: Option<&'a HostKey>,
    /// Before `hosts`, so its plain values come before the `[[hosts]]` tables, as TOML needs.
    #[serde(flatten)]
    extra: &'a toml::Table,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    hosts: Vec<&'a HostEntry>,
}

/// A setting `hosts.toml` holds for `host` in a form gea cannot use: ignored, and written back
/// as it was by every save until the setting is set or unset (see `instance::repair`).
#[derive(Debug, Clone)]
struct HeldSetting {
    host: HostKey,
    path: Vec<String>,
    value: toml::Value,
}

/// Whether `a` and `b` are one origin's: the same scheme and the same effective port (443 for
/// https and 80 for http when none is written). The one rule for handing a credential to an
/// address: [`HostEntry::serves_origin`] and [`HostEntry::named_by`] both ask it.
fn same_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => {
            a.scheme().eq_ignore_ascii_case(b.scheme())
                && a.port_or_known_default() == b.port_or_known_default()
        }
        _ => false,
    }
}

/// Whether `asked`, an https URL, reaches the http instance `saved` by the safe upgrade: the same
/// host over https, on the port as the transport follows a redirect there
/// ([`crate::http::confine::same_port_upgraded`]): both defaults, or the same port written out.
fn upgraded(saved: &str, asked: &str) -> bool {
    match (url::Url::parse(saved), url::Url::parse(asked)) {
        (Ok(saved), Ok(asked)) => {
            saved.scheme().eq_ignore_ascii_case("http")
                && asked.scheme().eq_ignore_ascii_case("https")
                && saved.host_str() == asked.host_str()
                && crate::http::confine::same_port_upgraded(&saved, &asked)
        }
        _ => false,
    }
}

/// The parsed `hosts.toml`, plus the warnings gathered while loading it.
pub struct Hosts {
    path: PathBuf,
    data: HostsFile,
    warnings: Vec<ErrorKind>,
    dirty: bool,
    held: Vec<HeldSetting>,
    /// The file as this run read it (`None` when there was none), and as this run would have
    /// written it then: a save applies only what differs from that to the file as it is by then,
    /// which another gea may have saved since (see `super::save`).
    read_text: Option<String>,
    base: toml::Table,
    /// Logins this run made, which a save writes even where another gea logged them out
    /// meanwhile.
    logged_in: Vec<(HostKey, String)>,
}

impl Hosts {
    pub fn load(env: &dyn Env) -> Result<Self> {
        Self::load_from_dir(&super::config_dir(env)?)
    }

    pub fn load_from_dir(dir: &Path) -> Result<Self> {
        Self::load_at(&dir.join(HOSTS_FILE))
    }

    /// A missing file means "no hosts configured yet", not an error — the remedy for that
    /// is `gea auth login`, which the [`ErrorKind::NoHostConfigured`] renderer prints.
    pub fn load_at(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        Self::read(path, text)
    }

    /// The file at `path` holding `text` (`None`: there is none), as gea uses it: one bad setting
    /// held back, credentials taken out of names and addresses, and the rest of what a load
    /// does. The one reading of the file, for a load and for a save merging what is there now,
    /// so the two compare alike.
    fn read(path: &Path, text: Option<String>) -> Result<Self> {
        let mut warnings = Vec::new();
        let mut held = Vec::new();
        let read_text = text.clone();
        let mut data = match text {
            Some(text) => {
                if let Some(w) = permission_warning(path) {
                    warnings.push(w);
                }
                // One bad instance setting must not lock the user out of every command: drop it
                // with a warning and read the rest. A file that still does not read is reported
                // as its text reads, which locates and masks what the error quotes.
                let mut table: toml::Table =
                    toml::from_str(&text).map_err(|e| invalid_toml(path, &text, &e))?;
                super::instance::repair(&mut table, &mut warnings, &mut held);
                match table.try_into::<HostsFile>() {
                    Ok(file) => file,
                    Err(_) => {
                        return Err(match toml::from_str::<HostsFile>(&text) {
                            Err(e) => invalid_toml(path, &text, &e),
                            // Only dropping settings, the repair cannot be what broke it; said
                            // without quoting anything all the same.
                            Ok(_) => usage(format!("{} could not be read", path.display())),
                        });
                    }
                }
            }
            None => HostsFile::default(),
        };
        // A saved name with credentials in it that, without them, names an instance another
        // entry is saved for is kept as written: renamed, the two would be one name, which
        // every lookup and every removal would take for both.
        let mut kept: Vec<HostKey> = Vec::new();
        for (i, h) in data.hosts.iter().enumerate() {
            let Some(clean) = h.name.without_credentials() else { continue };
            let mut others = data.hosts.iter().enumerate().filter(|(j, _)| *j != i);
            let Some((_, other)) =
                others.find(|(_, o)| o.name.same_host(clean.as_str(), HostPart::Site))
            else {
                continue;
            };
            let masked = h.name.to_string();
            warnings.push(ErrorKind::Warning {
                problem: format!(
                    "hosts.toml saves the host '{masked}' with credentials in its name, and \
                     without them it names the instance '{}' is saved for; gea keeps it as \
                     written",
                    other.name.as_read()
                ),
                fix: WarningFix::RemoveCredentialsOrEntry {
                    masked,
                    path: path.to_owned(),
                    logout: selecting_logouts(&data.hosts, h),
                },
            });
            kept.push(h.name.clone());
        }
        // Credentials in any other name, saved or `active`: left out, with one warning per name,
        // masked. `active` naming a name kept as written still names it.
        let mut warned: Vec<HostKey> = Vec::new();
        let names = data.hosts.iter_mut().map(|h| &mut h.name).chain(data.active.as_mut());
        for name in names.filter(|n| !kept.contains(n)) {
            let Some(clean) = name.without_credentials() else { continue };
            if !warned.contains(&clean) {
                let masked = name.to_string();
                warnings.push(ErrorKind::Warning {
                    problem: format!(
                        "hosts.toml saves the host '{masked}' with credentials in its name; gea \
                         uses it as '{clean}'"
                    ),
                    fix: WarningFix::RemoveCredentials {
                        masked,
                        host: clean.to_string(),
                        path: path.to_owned(),
                    },
                });
                warned.push(clean.clone());
            }
            *name = clean;
        }
        for h in &data.hosts {
            if let Err(e) = HostKey::parse(h.name.as_str()) {
                // Printed masked and alike with another, it cannot be selected: the file it is in
                // is what to change.
                let fix = match selecting_logouts(&data.hosts, h) {
                    logout if logout.is_empty() => WarningFix::RemoveCredentialsOrEntry {
                        masked: h.name.to_string(),
                        path: path.to_owned(),
                        logout,
                    },
                    logout => WarningFix::LogOut(logout),
                };
                warnings.push(ErrorKind::Warning {
                    problem: format!(
                        "{e}; hosts.toml saves a host by that name, which only that exact name \
                         selects"
                    ),
                    fix,
                });
            }
        }
        // Written by an earlier version whenever a token came from the environment, which hid
        // the stored one from then on. The environment is no store a host's credentials are
        // kept in; asking for it for good is `config.toml`'s `credential_store` to do.
        for h in &mut data.hosts {
            h.credential_store = h.credential_store.filter(|s| *s != CredentialStore::Env);
            // A password in an address would be printed wherever the address is (`auth status`,
            // `browse`, `doctor`), and gea sends the credential it keeps for the host instead.
            match without_userinfo(&h.url) {
                Some(Ok(clean)) => h.url = clean,
                // An `@` the address cannot be read around (a `/` in the password): left as it
                // is, never rewritten to a masked value that names no instance, and said.
                Some(Err(())) => {
                    let masked = crate::http::redact::url(&h.url).into_owned();
                    warnings.push(ErrorKind::Warning {
                        problem: format!(
                            "hosts.toml saves the address '{masked}' for '{}' with what looks \
                             like credentials in it, which gea cannot read around; remove them \
                             from its url",
                            h.name
                        ),
                        fix: WarningFix::RemoveCredentials {
                            masked,
                            host: h.name.to_string(),
                            path: path.to_owned(),
                        },
                    });
                }
                None => {}
            }
        }
        // One `ssh_host` set for several instances: an SSH remote through it resolves to none of
        // them (it is ambiguous), and keeping it on one says which.
        // Aliases overlap as `SshHost::overlaps` says: a port-less one overlaps every port.
        let mut said: Vec<String> = Vec::new();
        for alias in data.hosts.iter().filter_map(|h| h.settings.ssh_host.as_ref()) {
            let on: Vec<(String, &SshHost)> = data
                .hosts
                .iter()
                .filter_map(|h| {
                    let theirs = h.settings.ssh_host.as_ref()?;
                    theirs.overlaps(alias).then(|| (h.name.to_string(), theirs))
                })
                .collect();
            if on.len() < 2 || on.iter().all(|(name, _)| said.contains(name)) {
                continue;
            }
            let shown: Vec<String> = on.iter().map(|(name, a)| format!("{name} ({a})")).collect();
            warnings.push(ErrorKind::Warning {
                problem: format!(
                    "hosts.toml sets overlapping ssh_host aliases for {}; an SSH remote through \
                     them names none of them",
                    shown.join(", ")
                ),
                fix: WarningFix::KeepOnOne {
                    key: InstanceKey::SshHost,
                    hosts: on.iter().map(|(name, _)| name.clone()).collect(),
                },
            });
            said.extend(on.into_iter().map(|(name, _)| name));
        }
        // Held under the host's name as it is used now (credentials taken out of it above).
        let held = held
            .into_iter()
            .filter_map(|h: super::instance::Held| {
                let host = data.hosts.get(h.index)?.name.clone();
                Some(HeldSetting { host, path: h.path, value: h.value })
            })
            .collect();
        let mut hosts = Self {
            path: path.to_owned(),
            data,
            warnings,
            dirty: false,
            held,
            read_text,
            base: toml::Table::new(),
            logged_in: Vec::new(),
        };
        hosts.base = hosts.table_now()?;
        Ok(hosts)
    }

    /// An empty in-memory set of hosts, for tests and for the first `auth login`.
    pub fn empty_at(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            data: HostsFile::default(),
            warnings: Vec::new(),
            dirty: false,
            held: Vec::new(),
            read_text: None,
            base: toml::Table::new(),
            logged_in: Vec::new(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Non-fatal problems found while loading: [`ErrorKind::CredFilePermissions`], and an
    /// [`ErrorKind::Warning`] for each saved name gea can use only in part. The caller renders these as warnings; failing
    /// would lock a user out of their own tool over a file mode they can fix in one command.
    pub fn warnings(&self) -> &[ErrorKind] {
        &self.warnings
    }

    pub fn take_warnings(&mut self) -> Vec<ErrorKind> {
        std::mem::take(&mut self.warnings)
    }

    /// Whether anything changed since load. Lets the binary call
    /// [`Hosts::save_if_dirty`] unconditionally without rewriting the file (and resetting
    /// its mtime) on every invocation.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn save_if_dirty(&mut self) -> Result<()> {
        if self.dirty {
            self.save()?;
            self.dirty = false;
        }
        Ok(())
    }

    /// Writes `hosts.toml` at mode 0600.
    ///
    /// Always 0600, even when no token is stored in the file: whether one *will* be is a
    /// function of a later `--insecure-storage`, and a file that is sometimes 0644 and
    /// sometimes 0600 is a file whose mode nobody can reason about.
    ///
    /// Because the write goes through a fresh 0600 temporary file plus `rename`, any save
    /// also *repairs* a file that had been left group- or world-readable — so the warning
    /// from [`Hosts::warnings`] has a one-command remedy (`gea auth switch`, or any command
    /// that touches the file).
    ///
    /// Another gea may have saved the file since this one read it: under the file's lock, it is
    /// read again, and only what this run changed is applied to it (see `super::save`), so
    /// commands run at once keep each other's changes. A login another gea removed meanwhile
    /// stays removed, unless this run is the one that logged in to it ([`Hosts::logged_in`]).
    pub fn save(&mut self) -> Result<()> {
        // Beside `hosts.toml` as named, in gea's own directory, keyed by the file a link leads to.
        let _lock = super::save::lock(&self.path, super::save::PATIENCE)?;
        let now = match std::fs::read_to_string(&self.path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        let ours = self.table_now()?;
        let serialize = |e| local_failure("cannot serialize hosts", e);
        // Unchanged since it was read: written as this run has it, in its own order.
        let theirs = match &now {
            _ if now == self.read_text => None,
            None => Some(toml::Table::new()),
            // Read as a load reads it, as `base` and `ours` were. One that does not read any
            // more (another program's edit) is left as it is: written over, what it holds would
            // be lost, so the save is refused, saying why it does not read.
            Some(text) => Some(
                Self::read(&self.path, Some(text.clone())).and_then(|h| h.table_now()).map_err(
                    |e| {
                        usage(format!(
                            "not saved: hosts.toml changed since gea read it, and {}; fix it, \
                             then run this again",
                            crate::error::render::error_headline(&e)
                        ))
                    },
                )?,
            ),
        };
        let merged = theirs.is_some();
        let (text, notes) = match theirs {
            None => (self.text_now()?, Vec::new()),
            Some(theirs) => {
                // The file as loaded and as another gea saved it, for what each already broke.
                let as_saved = |table: &toml::Table| {
                    Self::read(&self.path, Some(toml::to_string(table).map_err(serialize)?))
                };
                let (loaded, saved) = (as_saved(&self.base)?, as_saved(&theirs)?);
                let mut base = self.base.clone();
                self.forget_logged_in(&mut base, &theirs);
                let theirs_active = theirs.get("active").and_then(toml::Value::as_str);
                let theirs_active = theirs_active.map(str::to_owned);
                let theirs_logins = active_logins(&theirs);
                let (mut merged, gone) = super::save::merged(&base, &ours, theirs);
                self.bring_back_logged_in(&mut merged, &ours);
                // Said once the file is written, never for a save refused before it is.
                let mut notes: Vec<String> =
                    keep_active_saved(&mut merged, theirs_active.as_deref()).into_iter().collect();
                notes.extend(keep_active_logins_saved(&mut merged, &theirs_logins));
                // A change to what another gea removed meanwhile stays out with it, and is said.
                notes.extend(gone.iter().filter(|g| !self.brought_back(g)).map(|what| {
                    format!(
                        "warning: the change to {what} was not saved: another gea logged it out \
                         or removed it meanwhile"
                    )
                }));
                let text = toml::to_string_pretty(&merged).map_err(serialize)?;
                // Each run kept the rules alone; the two together may not: checked on what
                // would be written, before anything is.
                notes.extend(
                    Self::read(&self.path, Some(text.clone()))?
                        .keeps_its_rules(&[&loaded, &saved, self], !self.logged_in.is_empty())?,
                );
                (text, notes)
            }
        };
        write_atomic(&self.path, &text, Some(0o600))?;
        for note in &notes {
            super::save_note(note);
        }
        // `logged_in` stays for the run: a login saves more than once (the store, then the
        // active login), and each save has to know the login is this run's.
        self.dirty = false;
        if !merged {
            self.read_text = Some(text);
            self.base = ours;
            return Ok(());
        }
        // What was written is the file as merged, which this run's view is not: read from the
        // text just written (never from the disk again, which is nothing more to trust), so a
        // later save in this run describes it, and keeps what the merge kept. The hosts adopted
        // for this run alone stay.
        let fresh = Self::read(&self.path, Some(text))?;
        let old = std::mem::replace(&mut self.data, fresh.data);
        self.data.hosts.extend(old.hosts.into_iter().filter(|h| h.origin != Origin::File));
        self.held = fresh.held;
        self.base = fresh.base;
        self.read_text = fresh.read_text;
        Ok(())
    }

    /// Refuses, before a command changes anything, when `hosts.toml` is a link to a file gea is
    /// not meant to change (see `super::may_change`): login and logout ask it first, so they
    /// neither ask for a token nor forget one they could not record.
    pub fn may_save(&self) -> Result<()> {
        super::may_change(&self.path)
    }

    /// The pairs of entries this file has breaking a rule every change keeps alone: two at one
    /// address ([`Hosts::saved_at`]), or one `ssh_host` alias overlapping another's
    /// ([`SshHost::overlaps`]). Each pair named in the order the file has them.
    fn clashes(&self) -> Vec<Clash> {
        let hosts = &self.data.hosts;
        let mut found = Vec::new();
        for (i, h) in hosts.iter().enumerate() {
            if let Some(other) = self
                .saved_at(&h.url, &h.name)
                .filter(|o| hosts.iter().position(|x| x.name == o.name).is_some_and(|j| j > i))
            {
                found.push(Clash::Address {
                    a: h.name.clone(),
                    b: other.name.clone(),
                    url: crate::http::redact::url(&h.url).into_owned(),
                });
            }
            let Some(alias) = &h.settings.ssh_host else { continue };
            for other in hosts[i + 1..]
                .iter()
                .filter(|o| o.settings.ssh_host.as_ref().is_some_and(|a| a.overlaps(alias)))
            {
                found.push(Clash::Alias {
                    a: h.name.clone(),
                    b: other.name.clone(),
                    alias: alias.to_string(),
                });
            }
        }
        found
    }

    /// Refuses a merged file that breaks a rule every change keeps alone ([`Hosts::clashes`]) where
    /// the merge brought the break: one none of `before` (the file as loaded, as another gea
    /// saved it meanwhile, and as this run has it) has already. One that was there before was
    /// warned about or refused on its own, and must not block every save made meanwhile.
    ///
    /// For a login's save (`for_a_login`), an overlapping alias is returned as a note to say once
    /// the file is written instead: the credential the login made may exist on the server
    /// already, and every lookup refuses such an alias itself (an SSH remote through it names
    /// neither instance, and a load warns). Two entries at one address are refused for every
    /// save, as a lookup finds each by its own name and would never say so.
    fn keeps_its_rules(&self, before: &[&Hosts], for_a_login: bool) -> Result<Vec<String>> {
        let known: Vec<Clash> = before.iter().flat_map(|h| h.clashes()).collect();
        let mut notes = Vec::new();
        for clash in self.clashes().into_iter().filter(|c| !known.iter().any(|k| k.same(c))) {
            match clash {
                Clash::Address { a, b, url } => {
                    // raw on purpose: the names hosts.toml saves, which the user gave
                    return Err(usage(format!(
                        "not saved: {a} and {b} would both be saved at {url}, one of them by \
                         another gea meanwhile; remove one of them with `gea auth logout \
                         --host`, then run this again"
                    )));
                }
                Clash::Alias { a, b, alias } if for_a_login => {
                    let unset = |on: &HostKey| {
                        crate::error::render::command(
                            "config unset ssh_host",
                            Some(on.as_str()),
                            None,
                        )
                    };
                    // raw on purpose: the names hosts.toml saves, which the user gave
                    notes.push(format!(
                        "warning: ssh_host {alias} for {a} overlaps the one another gea set for \
                         {b} meanwhile, so an SSH remote through it names neither; keep it on \
                         one: {} or {}",
                        unset(&b),
                        unset(&a)
                    ));
                }
                Clash::Alias { a, b, alias } => {
                    // raw on purpose: the names hosts.toml saves, which the user gave
                    return Err(usage(format!(
                        "not saved: ssh_host {alias} for {a} overlaps the one another gea set \
                         for {b} meanwhile; unset it on one of them, then run this again"
                    )));
                }
            }
        }
        Ok(notes)
    }

    /// Marks `user`'s login to `key` as made by this run: every save in the run writes it even
    /// where another gea logged it out meanwhile, as a login is meant to.
    pub fn logged_in(&mut self, key: &HostKey, user: &str) {
        self.logged_in.push((key.clone(), user.to_owned()));
    }

    /// Takes the logins this run made out of `base`, so the merge reads them as this run's
    /// additions. A host the file has no more is left as it is: removed meanwhile with every
    /// login on it, it stays removed, and [`Hosts::bring_back_logged_in`] brings back this run's
    /// logins alone.
    fn forget_logged_in(&self, base: &mut toml::Table, theirs: &toml::Table) {
        let Some(toml::Value::Array(hosts)) = base.get_mut("hosts") else { return };
        let has_login = |host: &toml::Table, user: &str| {
            host.get("logins").and_then(toml::Value::as_array).is_some_and(|ls| {
                ls.iter().any(|l| l.get("user").and_then(toml::Value::as_str) == Some(user))
            })
        };
        for (key, user) in &self.logged_in {
            // Only a login the other gea logged out: one it still has is merged key by key
            // against the file as read, so what it changed meanwhile (a refreshed token) stays.
            let Some(there) = hosts_in(theirs).find(|t| named(t, key)) else { continue };
            if has_login(there, user) {
                continue;
            }
            for host in hosts.iter_mut().filter_map(toml::Value::as_table_mut) {
                if named(host, key)
                    && let Some(toml::Value::Array(logins)) = host.get_mut("logins")
                {
                    logins.retain(|l| {
                        l.get("user").and_then(toml::Value::as_str) != Some(user.as_str())
                    });
                }
            }
        }
    }

    /// Puts back the hosts this run logged in to that another gea removed meanwhile: as this run
    /// has it (`ours`), with this run's logins on it and no other, the active one among them. A
    /// login the file still has is merged key by key, as everything else is.
    fn bring_back_logged_in(&self, merged: &mut toml::Table, ours: &toml::Table) {
        for (key, _) in &self.logged_in {
            // There: merged key by key against the file as read ([`Hosts::forget_logged_in`]),
            // this run's changes applied and the other gea's kept.
            if hosts_in(merged).any(|t| named(t, key)) {
                continue;
            }
            let Some(mut host) = hosts_in(ours).find(|t| named(t, key)).cloned() else {
                continue;
            };
            let mine: Vec<&str> = self
                .logged_in
                .iter()
                .filter(|(k, _)| k == key)
                .map(|(_, user)| user.as_str())
                .collect();
            if let Some(toml::Value::Array(logins)) = host.get_mut("logins") {
                logins.retain(|l| {
                    l.get("user").and_then(toml::Value::as_str).is_some_and(|u| mine.contains(&u))
                });
            }
            let active = host.get("active_login").and_then(toml::Value::as_str);
            if active.is_none_or(|a| !mine.contains(&a))
                && let Some(first) = mine.first()
            {
                host.insert("active_login".to_owned(), toml::Value::String((*first).to_owned()));
            }
            let hosts =
                merged.entry("hosts".to_owned()).or_insert_with(|| toml::Value::Array(Vec::new()));
            if let toml::Value::Array(hosts) = hosts {
                hosts.push(toml::Value::Table(host));
            }
            // This run's active host, when it is the one brought back: a login racing a logout
            // leaves an active host, as the login meant to.
            if self.data.active.as_ref() == Some(key) {
                merged.insert("active".to_owned(), toml::Value::String(key.to_string()));
            }
        }
    }

    /// Whether `gone`, a host or `login on host` the merge left out, is one of this run's logins,
    /// which [`Hosts::bring_back_logged_in`] puts back.
    fn brought_back(&self, gone: &str) -> bool {
        self.logged_in
            .iter()
            .any(|(key, user)| gone == key.as_str() || gone == format!("{user} on {key}"))
    }

    /// What a save writes: only what came from the file, or was added to it (a host adopted
    /// from the environment is for this run alone).
    fn saved(&self) -> SavedHosts<'_> {
        SavedHosts {
            active: self.data.active.as_ref(),
            extra: &self.data.extra,
            hosts: self.data.hosts.iter().filter(|h| h.origin == Origin::File).collect(),
        }
    }

    /// The file as this run would write it, as a table, with what gea could not read put back.
    fn table_now(&self) -> Result<toml::Table> {
        let mut table = toml::Table::try_from(self.saved())
            .map_err(|e| local_failure("cannot serialize hosts", e))?;
        self.put_back_held(&mut table);
        Ok(table)
    }

    /// The file as this run would write it, as text: in the order the fields are declared, unless
    /// what gea could not read has to go back into it.
    fn text_now(&self) -> Result<String> {
        let serialize = |e| local_failure("cannot serialize hosts", e);
        if self.held.is_empty() {
            toml::to_string_pretty(&self.saved()).map_err(serialize)
        } else {
            toml::to_string_pretty(&self.table_now()?).map_err(serialize)
        }
    }

    /// Writes every [`HeldSetting`] into `table`, the file about to be saved, at its host's
    /// table, where nothing has been set in its place. A host no longer saved takes its own with
    /// it.
    fn put_back_held(&self, table: &mut toml::Table) {
        let Some(toml::Value::Array(hosts)) = table.get_mut("hosts") else { return };
        for held in &self.held {
            let host = hosts
                .iter_mut()
                .filter_map(toml::Value::as_table_mut)
                .find(|t| t.get("name").and_then(toml::Value::as_str) == Some(held.host.as_str()));
            let Some(host) = host else { continue };
            // A setting of the host's own, or a header within its `headers`.
            let into = match held.path.as_slice() {
                [_] => Some(host),
                [table, _] => host
                    .entry(table.clone())
                    .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                    .as_table_mut(),
                _ => None,
            };
            if let (Some(into), Some(last)) = (into, held.path.last()) {
                into.entry(last.clone()).or_insert_with(|| held.value.clone());
            }
        }
    }

    /// Forget the held value of `k` for `host` (see [`HeldSetting`]): the setting was set or
    /// unset. Whether there was one.
    fn release_held(&mut self, host: &HostKey, k: InstanceKey) -> bool {
        let before = self.held.len();
        self.held.retain(|h| {
            !(&h.host == host && h.path.first().map(String::as_str) == Some(k.as_str()))
        });
        self.held.len() != before
    }

    /// Forget the held header `name` of `host` (in any case), set or removed. Whether there was
    /// one.
    fn release_held_header(&mut self, host: &HostKey, name: &str) -> bool {
        let before = self.held.len();
        self.held.retain(|h| {
            !(&h.host == host
                && matches!(h.path.as_slice(), [t, n] if t == "headers" && n.eq_ignore_ascii_case(name)))
        });
        self.held.len() != before
    }

    // ---------------------------------------------------------------------------- hosts

    pub fn hosts(&self) -> &[HostEntry] {
        &self.data.hosts
    }

    pub fn keys(&self) -> Vec<HostKey> {
        self.data.hosts.iter().map(|h| h.name.clone()).collect()
    }

    /// What a remote URL is matched against: every host with its `ssh_host`. The one way to
    /// build the list [`crate::context::remote_url::resolve`] takes, so no caller forgets the
    /// alias.
    pub fn remote_targets(&self) -> Vec<RemoteTarget<'_>> {
        self.data.hosts.iter().map(HostEntry::remote_target).collect()
    }

    /// [`Hosts::remote_targets`] for one host, or `None` when it is not configured.
    pub fn remote_target(&self, key: &HostKey) -> Option<RemoteTarget<'_>> {
        self.get(key).map(HostEntry::remote_target)
    }

    /// The configured hosts as strings, for `UnknownHost { known }` — which exists so the
    /// error can suggest the host the user meant instead of just rejecting the one they typed.
    pub fn known(&self) -> Vec<String> {
        self.data.hosts.iter().map(|h| h.name.to_string()).collect()
    }

    pub fn get(&self, key: &HostKey) -> Option<&HostEntry> {
        self.data.hosts.iter().find(|h| &h.name == key)
    }

    pub fn get_mut(&mut self, key: &HostKey) -> Option<&mut HostEntry> {
        self.dirty = true;
        self.data.hosts.iter_mut().find(|h| &h.name == key)
    }

    pub fn contains(&self, key: &HostKey) -> bool {
        self.get(key).is_some()
    }

    /// Adds a host, or returns the existing one. Idempotent, because `auth login` against a
    /// host you already have must add a login rather than a duplicate host.
    ///
    /// A host already saved under any spelling of `input` ([`Hosts::resolve`]) is that host,
    /// under the name it is saved as; a new one is saved as [`HostKey::parse`] spells it.
    ///
    /// A saved host named with `https://` that is saved over plain http is moved to https: this
    /// is how `auth login --host https://NAME`, the remedy [`Hosts::resolve`] gives for such a
    /// host, takes effect. (Named with `http://`, an https entry stays https.)
    pub fn add_host(&mut self, input: &str) -> Result<&mut HostEntry> {
        let saved = self.naming(input)?.map(|h| h.name.clone());
        let at = saved.and_then(|name| self.data.hosts.iter().position(|h| h.name == name));
        self.dirty = true;
        let pos = match at {
            Some(pos) => {
                // Only an entry saved over http moves; one saved over https already stays.
                if has_scheme(input, "https") && has_scheme(&self.data.hosts[pos].url, "http") {
                    let https = to_https(&self.data.hosts[pos].url);
                    self.refuse_a_move_onto_another(&self.data.hosts[pos].name, &https)?;
                    let entry = &mut self.data.hosts[pos];
                    entry.url = https;
                }
                pos
            }
            None => {
                let entry = HostEntry::from_input(input)?;
                // Sorted so the file's diff is stable across `auth login` runs.
                self.data.hosts.sort_by(|a, b| a.name.cmp(&b.name));
                let pos = self.data.hosts.partition_point(|h| h.name < entry.name);
                self.data.hosts.insert(pos, entry);
                pos
            }
        };
        if self.data.active.is_none() {
            self.data.active = Some(self.data.hosts[pos].name.clone());
        }
        self.settle_active();
        Ok(&mut self.data.hosts[pos])
    }

    /// Refuse to move the saved entry `key` to `https` when another entry is saved there
    /// ([`Hosts::saved_at`]): the two would be one instance saved under two names.
    pub fn refuse_a_move_onto_another(&self, key: &HostKey, https: &str) -> Result<()> {
        match self.saved_at(https, key) {
            // raw on purpose: the names hosts.toml saves, which the user gave
            Some(other) => Err(usage(format!(
                "the saved host {key} moves to {}, where the saved host {} already is: log \
                 in to {} instead, or remove one of them with `gea auth logout --host`",
                crate::http::redact::url(https),
                other.name,
                other.name
            ))),
            None => Ok(()),
        }
    }

    /// The saved entry other than `except` at the address `url`, as a URL reads it: the same
    /// scheme, host and effective port (`https://h:443` is `https://h`), and the same path but
    /// for a trailing slash. For a host about to move there, which would be saved twice.
    pub fn saved_at(&self, url: &str, except: &HostKey) -> Option<&HostEntry> {
        let at = url::Url::parse(url).ok()?;
        let same = |u: &str| {
            url::Url::parse(u).is_ok_and(|u| {
                u.scheme() == at.scheme()
                    && u.host() == at.host()
                    && u.port_or_known_default() == at.port_or_known_default()
                    && u.path().trim_end_matches('/') == at.path().trim_end_matches('/')
            })
        };
        self.data.hosts.iter().find(|h| &h.name != except && same(&h.url))
    }

    /// Moves the saved entry `input` names to https when `input` is written with `https://` and
    /// the entry is saved over http, as `auth login` does for a new login, and nothing else:
    /// `active` and every other entry are left as they are. The address before and after, when
    /// it moved; `None` when there was nothing to move. A name no entry has is refused, as
    /// [`Hosts::lookup`] refuses it.
    pub fn move_to_https(&mut self, input: &str) -> Result<Option<(String, String)>> {
        if !has_scheme(input, "https") {
            return Ok(None);
        }
        // Named as `add_host` names it, so an http entry is found under its https spelling.
        let Some(name) = self.naming(input)?.map(|h| h.name.clone()) else {
            return Err(self.unknown_host(input));
        };
        let Some(url) = self.data.hosts.iter().find(|h| h.name == name).map(|h| h.url.clone())
        else {
            return Ok(None);
        };
        if !has_scheme(&url, "http") {
            return Ok(None);
        }
        let https = to_https(&url);
        self.refuse_a_move_onto_another(&name, &https)?;
        let Some(entry) = self.data.hosts.iter_mut().find(|h| h.name == name) else {
            return Ok(None);
        };
        let was = std::mem::replace(&mut entry.url, https);
        self.dirty = true;
        Ok(Some((was, entry.url.clone())))
    }

    /// Removes a host, the one entry saved under `key`, and everything under it. Moves `active` on if it named this host, however
    /// it spells it, so the file can never reference a host that is gone: to another name saved
    /// for the same instance when there is one ([`HostKey::same_host`]), the instance that was
    /// in use, else to the first host left.
    pub fn remove_host(&mut self, key: &HostKey) -> bool {
        // The one entry `key` names, as [`Hosts::get`] finds it, never every entry written with
        // that name: removing a host is how one of two of them is logged out.
        let Some(pos) = self.data.hosts.iter().position(|h| &h.name == key) else {
            return false;
        };
        let was_active = matches!(self.active(), Ok(Some(a)) if a == key);
        self.data.hosts.remove(pos);
        self.dirty = true;
        if was_active {
            let hosts = &self.data.hosts;
            let next = hosts
                .iter()
                .find(|h| h.name.same_host(key.as_str(), HostPart::Site))
                .or_else(|| hosts.first());
            self.data.active = next.map(|h| h.name.clone());
        }
        self.settle_active();
        true
    }

    /// The saved host `active` names, under its saved name, however `active` spells it
    /// ([`Hosts::resolve`]). `Ok(None)` when it is unset or names no saved host; refused when it
    /// names an instance saved twice.
    pub fn active(&self) -> Result<Option<&HostKey>> {
        let Some(active) = &self.data.active else { return Ok(None) };
        Ok(self.resolve(active.as_str())?.map(|h| &h.name))
    }

    /// Rewrites `active` to the saved name of the host it names, on a write that already changes
    /// the file (a login, a switch, a logout) and never on a load. Left as written when it names
    /// no saved host, or an instance saved twice, which looking it up reports.
    fn settle_active(&mut self) {
        let Some(active) = &self.data.active else { return };
        if let Ok(Some(h)) = self.resolve(active.as_str())
            && &h.name != active
        {
            self.data.active = Some(h.name.clone());
            self.dirty = true;
        }
    }

    pub fn set_active(&mut self, key: &HostKey) -> Result<()> {
        if !self.contains(key) {
            return Err(self.unknown_host(key.as_str()));
        }
        self.data.active = Some(key.clone());
        self.dirty = true;
        Ok(())
    }

    /// Records which credential store actually worked for this host, so the next invocation
    /// does not repeat a probe that failed.
    ///
    /// The environment is never recorded: a variable set for one command says nothing about the
    /// next, and a recorded `env` would keep the stored credentials from being read at all.
    pub fn set_cached_store(&mut self, key: &HostKey, store: CredentialStore) {
        if store != CredentialStore::Env
            && let Some(h) = self.data.hosts.iter_mut().find(|h| &h.name == key)
            && h.credential_store != Some(store)
        {
            h.credential_store = Some(store);
            self.dirty = true;
        }
    }

    pub fn cached_store(&self, key: &HostKey) -> Option<CredentialStore> {
        self.get(key).and_then(|h| h.credential_store)
    }

    // ------------------------------------------------------------------ instance settings

    /// `k`'s value on `key` as `config get` prints it (header values masked), or `None`.
    pub fn instance_get(&self, key: &HostKey, k: InstanceKey) -> Option<String> {
        self.get(key)?.settings.display(k)
    }

    /// Set `k` on `key` from `value` as typed. A path is resolved against `cwd` (the shell's
    /// directory) and stored absolute, after checking that it reads and parses, so a bad file
    /// is refused now rather than at the next request. `headers` takes `"Name: value"`, and
    /// `"Name:"` removes one.
    ///
    /// Returns the settings this cleared besides `k`, for the caller to say: a new
    /// `client_cert` clears the saved `client_key`, which belonged to the old certificate.
    pub fn instance_set(
        &mut self,
        key: &HostKey,
        k: InstanceKey,
        value: &str,
        cwd: &Path,
    ) -> Result<Vec<InstanceKey>> {
        let entry = self.get(key).ok_or_else(|| self.unknown_host(key.as_str()))?;
        let mut settings = entry.settings.clone();
        let mut cleared = Vec::new();
        let pem = || PemPath::resolve(Path::new(value.trim()), cwd);
        let refuse = |k: InstanceKey, path: &PemPath, reason: String| {
            usage(format!("{} for {k} cannot be used: {reason}", path.as_path().display()))
        };
        match k {
            InstanceKey::CaFile => {
                let path = pem()?;
                load_roots(path.as_path()).map_err(|why| refuse(k, &path, why))?;
                settings.ca_file = Some(path);
            }
            InstanceKey::ClientCert => {
                let path = pem()?;
                // Another certificate is checked alone: a saved `client_key` belonged to the
                // old one, so it is cleared rather than tried against the new one. The
                // certificate already stored keeps its key and is checked with it, unless it
                // was renewed in place and the key no longer fits: then the key is cleared, as
                // for another certificate. A file holding the key too must hold a usable pair;
                // one holding only the certificate waits for `client_key`, which checks the pair.
                let same = settings.client_cert.as_ref() == Some(&path);
                if !same && settings.client_key.take().is_some() {
                    cleared.push(InstanceKey::ClientKey);
                }
                let with_key = std::fs::read(path.as_path()).is_ok_and(|b| holds_private_key(&b));
                let check = |key: Option<&Path>| {
                    if key.is_some() || with_key {
                        load_identity(path.as_path(), key).map(drop)
                    } else {
                        load_roots(path.as_path()).map(drop).map_err(|reason| IdentityError {
                            key: k,
                            reason,
                            fault: IdentityFault::Unusable,
                        })
                    }
                };
                let stored = settings.client_key.clone();
                let checked = match stored.as_ref().map(PemPath::as_path).map(|p| check(Some(p))) {
                    // Renewed in place: the stored key no longer fits, and belonged to the old
                    // certificate. Anything else (the key unreadable, encrypted, not PEM) is
                    // refused, and the key kept.
                    Some(Err(e)) if e.fault == IdentityFault::Mismatch => {
                        settings.client_key = None;
                        cleared.push(InstanceKey::ClientKey);
                        check(None)
                    }
                    Some(other) => other,
                    None => check(None),
                };
                let checked = checked.map_err(|e| e.reason);
                checked.map_err(|why| refuse(k, &path, why))?;
                settings.client_cert = Some(path);
            }
            InstanceKey::ClientKey => {
                let Some(cert) = settings.client_cert.clone() else {
                    return Err(usage(format!(
                        "client_key needs client_cert: set it first with {}",
                        crate::error::render::command(
                            "config set client_cert /path/to/cert.pem",
                            Some(key.as_str()),
                            None
                        )
                    )));
                };
                let path = pem()?;
                load_identity(cert.as_path(), Some(path.as_path()))
                    .map_err(|e| refuse(k, &path, e.reason))?;
                settings.client_key = Some(path);
            }
            InstanceKey::Headers => {
                // `NAME:` removes a header gea could not read as well as a stored one; any other
                // value replaces only the header of its own name. Nothing held is let go until
                // what the value is has been decided, and a value is checked before: refused, it
                // leaves what was there.
                let named = value.split_once(':').map_or(value, |(n, _)| n).trim();
                // A value ending in `:` may remove a held header whose name holds one (`x:y:`
                // removes `x:y`), as `remove_stored` reads it: everything before the last `:`.
                let whole = value.trim_end().strip_suffix(':').map(str::trim);
                let holds = |name: &str| {
                    self.held.iter().any(|h| {
                        &h.host == key
                            && matches!(h.path.as_slice(), [t, n] if t == "headers" && n.eq_ignore_ascii_case(name))
                    })
                };
                let whole_held = whole.filter(|w| *w != named && holds(w));
                // `NAME:` with nothing after the first `:`; `x: a:` is a value, unless it names
                // a held header whole.
                let removal = whole_held.is_some()
                    || value.split_once(':').is_some_and(|(_, rest)| rest.trim().is_empty());
                let held = if removal {
                    let stored = settings.headers.remove_stored(value).is_some();
                    let released = self.release_held_header(key, whole_held.unwrap_or(named));
                    if !stored && !released {
                        settings.headers.set(value.parse::<HeaderSpec>()?);
                    }
                    released
                } else {
                    let spec = value.parse::<HeaderSpec>()?;
                    if settings.headers.remove_stored(value).is_none() {
                        settings.headers.set(spec);
                    }
                    self.release_held_header(key, named)
                };
                self.dirty |= held;
            }
            InstanceKey::Insecure => settings.insecure = value.parse::<Insecure>()?,
            InstanceKey::SshHost => {
                let alias: SshHost = value.parse()?;
                // One alias names one instance: an SSH remote through it could be either. A
                // port-less alias overlaps every alias of its host ([`SshHost::overlaps`]).
                if let Some((other, theirs)) = self.hosts().iter().find_map(|h| {
                    let theirs = h.settings.ssh_host.as_ref()?;
                    (&h.name != key && theirs.overlaps(&alias)).then_some((h, theirs))
                }) {
                    return Err(usage(format!(
                        "ssh_host {alias} overlaps {theirs}, set for {}, and an SSH remote \
                         through it would name either; unset it there first ({})",
                        other.name,
                        crate::error::render::command(
                            "config unset ssh_host",
                            Some(other.name.as_str()),
                            None
                        )
                    )));
                }
                // Another saved instance's hostname is that one's: an SSH remote on it resolves
                // to it, alias or not. Unless this one shares the hostname (another port, a path),
                // where an alias is how a remote on it says which.
                let shared = key.host().eq_ignore_ascii_case(alias.host());
                let theirs = self.hosts().iter().find(|h| {
                    !shared && &h.name != key && h.name.host().eq_ignore_ascii_case(alias.host())
                });
                if let Some(other) = theirs {
                    return Err(usage(format!(
                        "ssh_host {alias} is the hostname of {}, saved as an instance of its own: \
                         an SSH remote on it is that one's. Name an alias of {key}'s own",
                        other.name
                    )));
                }
                settings.ssh_host = Some(alias);
            }
        }
        if let Some(entry) = self.get_mut(key) {
            entry.settings = settings;
        }
        // A header replaces only the one held of its name (above); any other setting, the
        // whole of what was held for it.
        if k != InstanceKey::Headers {
            self.release_held(key, k);
        }
        // A new certificate takes the old key with it, one gea could not read as well.
        if k == InstanceKey::ClientCert {
            self.release_held(key, InstanceKey::ClientKey);
        }
        for gone in &cleared {
            self.release_held(key, *gone);
        }
        Ok(cleared)
    }

    /// Set `client_cert` and `client_key` on `key` together, from paths as typed (resolved as
    /// [`Hosts::instance_set`] resolves them), after checking that they make a pair. Whatever
    /// key was stored before is replaced, so a certificate renewed in place with its new key is
    /// one step, not a certificate checked against the old key first. Nothing changes when the
    /// pair does not fit.
    pub fn instance_set_identity(
        &mut self,
        key: &HostKey,
        cert: &str,
        private_key: &str,
        cwd: &Path,
    ) -> Result<()> {
        if self.get(key).is_none() {
            return Err(self.unknown_host(key.as_str()));
        }
        let cert = PemPath::resolve(Path::new(cert.trim()), cwd)?;
        let private_key = PemPath::resolve(Path::new(private_key.trim()), cwd)?;
        let refuse = |k: InstanceKey, path: &PemPath, why: String| {
            usage(format!("{} for {k} cannot be used: {why}", path.as_path().display()))
        };
        // Each file for what it is first, so files given the wrong way round (which parse as one
        // PEM identity whichever comes first) are refused, each blamed for itself; then the pair.
        load_roots(cert.as_path()).map_err(|why| refuse(InstanceKey::ClientCert, &cert, why))?;
        let holds_key = std::fs::read(private_key.as_path())
            .map_err(|e| format!("cannot read it: {e}"))
            .and_then(|b| {
                holds_private_key(&b)
                    .then_some(())
                    .ok_or_else(|| "it holds no private key".to_owned())
            });
        holds_key.map_err(|why| refuse(InstanceKey::ClientKey, &private_key, why))?;
        load_identity(cert.as_path(), Some(private_key.as_path())).map_err(|e| {
            let path = match e.key {
                InstanceKey::ClientKey => &private_key,
                _ => &cert,
            };
            refuse(e.key, path, e.reason)
        })?;
        if let Some(entry) = self.get_mut(key) {
            entry.settings.client_cert = Some(cert);
            entry.settings.client_key = Some(private_key);
        }
        self.release_held(key, InstanceKey::ClientCert);
        self.release_held(key, InstanceKey::ClientKey);
        Ok(())
    }

    /// Remove `k` from `key`, returning every key that was removed: unsetting `client_cert`
    /// also removes `client_key`, which means nothing without it. Empty when nothing was set.
    pub fn instance_unset(&mut self, key: &HostKey, k: InstanceKey) -> Result<Vec<InstanceKey>> {
        let known = self.known();
        let Some(entry) = self.data.hosts.iter_mut().find(|h| &h.name == key) else {
            return Err(Error::new(ErrorKind::UnknownHost {
                given: key.to_string(),
                login_as: key.to_string(),
                known,
            }));
        };
        let settings = &mut entry.settings;
        let mut removed = Vec::new();
        let mut take = |k: InstanceKey, had: bool| {
            if had {
                removed.push(k);
            }
        };
        match k {
            InstanceKey::CaFile => take(k, settings.ca_file.take().is_some()),
            InstanceKey::ClientCert => {
                take(k, settings.client_cert.take().is_some());
                take(InstanceKey::ClientKey, settings.client_key.take().is_some());
            }
            InstanceKey::ClientKey => take(k, settings.client_key.take().is_some()),
            InstanceKey::Headers => {
                take(k, !std::mem::take(&mut settings.headers).is_empty());
            }
            InstanceKey::Insecure => {
                take(k, !std::mem::take(&mut settings.insecure).is_verify());
            }
            InstanceKey::SshHost => take(k, settings.ssh_host.take().is_some()),
        }
        // A value gea could not read goes too: unsetting is how the user says to drop it.
        let mut released = vec![k];
        if k == InstanceKey::ClientCert {
            released.push(InstanceKey::ClientKey);
        }
        for gone in released {
            if self.release_held(key, gone) && !removed.contains(&gone) {
                removed.push(gone);
            }
        }
        if !removed.is_empty() {
            self.dirty = true;
        }
        Ok(removed)
    }

    // --------------------------------------------------------------------------- logins

    /// Adds or updates a login. The first login on a host becomes its active one.
    /// Write (or clear) the web-session document for a login that already exists.
    ///
    /// Separate from [`Hosts::add_login`] rather than a fifth parameter on it: that function is
    /// about establishing an identity and its API token, and every one of its existing callers
    /// would have to pass a `None` for a slot it has no opinion about.
    ///
    /// Returns `false` when the login is not present, which the caller turns into its own error;
    /// creating one here would let a failed web login leave an identity behind.
    pub fn set_web_session(
        &mut self,
        key: &HostKey,
        user: &str,
        session: Option<SecretString>,
    ) -> bool {
        let Some(host) = self.data.hosts.iter_mut().find(|h| &h.name == key) else {
            return false;
        };
        let Some(login) = host.logins.iter_mut().find(|l| l.user == user) else {
            return false;
        };
        login.web_session = session;
        self.dirty = true;
        true
    }

    pub fn add_login(
        &mut self,
        key: &HostKey,
        user: &str,
        token: Option<SecretString>,
        scopes: Vec<Scope>,
        kind: Option<&str>,
    ) -> Result<()> {
        let known = self.known();
        let Some(host) = self.data.hosts.iter_mut().find(|h| &h.name == key) else {
            return Err(Error::new(ErrorKind::UnknownHost {
                given: key.to_string(),
                login_as: key.to_string(),
                known,
            }));
        };
        match host.login_mut(user) {
            Some(l) => {
                if token.is_some() {
                    l.token = token;
                }
                if !scopes.is_empty() {
                    l.scopes = scopes;
                }
                if kind.is_some() {
                    l.kind = kind.map(str::to_owned);
                    // Another credential: the key it signed with is no longer this login's.
                    l.ssh_key = None;
                }
            }
            None => {
                host.logins.push(Login {
                    token,
                    scopes,
                    kind: kind.map(str::to_owned),
                    ..Login::new(user)
                });
                host.logins.sort_by(|a, b| a.user.cmp(&b.user));
            }
        }
        if host.active_login.is_none() {
            host.active_login = Some(user.to_owned());
        }
        self.dirty = true;
        Ok(())
    }

    /// Removes a login. If it was the active one, the next remaining login takes over — a
    /// host with logins but no active login would make every later command fail with a
    /// message about authentication rather than about the logout that caused it.
    pub fn remove_login(&mut self, key: &HostKey, user: &str) -> Result<bool> {
        let known = self.known();
        let Some(host) = self.data.hosts.iter_mut().find(|h| &h.name == key) else {
            return Err(Error::new(ErrorKind::UnknownHost {
                given: key.to_string(),
                login_as: key.to_string(),
                known,
            }));
        };
        let before = host.logins.len();
        host.logins.retain(|l| l.user != user);
        let removed = host.logins.len() != before;
        if removed {
            self.dirty = true;
            if host.active_login.as_deref() == Some(user) {
                host.active_login = host.logins.first().map(|l| l.user.clone());
            }
            self.settle_active();
        }
        Ok(removed)
    }

    /// Makes `user` the active login on `key`.
    pub fn select_login(&mut self, key: &HostKey, user: &str) -> Result<()> {
        let known = self.known();
        let Some(host) = self.data.hosts.iter_mut().find(|h| &h.name == key) else {
            return Err(Error::new(ErrorKind::UnknownHost {
                given: key.to_string(),
                login_as: key.to_string(),
                known,
            }));
        };
        if host.login(user).is_none() {
            let have: Vec<&str> = host.logins.iter().map(|l| l.user.as_str()).collect();
            return Err(usage(format!(
                "no login {user:?} on {key}; configured logins: {}",
                if have.is_empty() { "(none)".to_owned() } else { have.join(", ") }
            )));
        }
        host.active_login = Some(user.to_owned());
        self.dirty = true;
        self.settle_active();
        Ok(())
    }

    /// The login saved for `key` that `name` names, in any case (Gitea's logins are alike in any
    /// case), under the spelling it is saved as. `None` when no login has that name. The one
    /// reading of the environment's user, for resolving a repository and choosing a credential.
    pub fn saved_login(&self, key: &HostKey, name: &str) -> Option<String> {
        let entry = self.get(key)?;
        entry.logins.iter().find(|l| l.user.eq_ignore_ascii_case(name)).map(|l| l.user.clone())
    }

    /// Which login to use: `--login`/`GITEA_USER` → the host's `active_login` → the only
    /// login if there is exactly one → [`ErrorKind::NotAuthenticated`].
    pub fn resolve_login(&self, key: &HostKey, requested: Option<&str>) -> Result<String> {
        let host = self.get(key).ok_or_else(|| self.unknown_host(key.as_str()))?;
        if let Some(u) = requested {
            return match host.login(u) {
                Some(l) => Ok(l.user.clone()),
                None => Err(Error::new(ErrorKind::UnknownLogin {
                    host: key.to_string(),
                    login: u.to_owned(),
                    known: host.logins.iter().map(|l| l.user.clone()).collect(),
                })),
            };
        }
        if let Some(active) = &host.active_login
            && host.login(active).is_some()
        {
            return Ok(active.clone());
        }
        match host.logins.as_slice() {
            [only] => Ok(only.user.clone()),
            _ => Err(Error::new(ErrorKind::NotAuthenticated { host: key.to_string() })),
        }
    }

    // -------------------------------------------------------------------------- resolve

    /// The effective host: `--host` → `$GEA_HOST` → `$GITEA_HOST` → `active` → the only
    /// configured host.
    ///
    /// `$GEA_HOST` is accepted alongside `$GITEA_HOST` for consistency with the
    /// `GEA_*`-then-`GITEA_*` pattern used for `GEA_TOKEN` and `GEA_REPO`.
    ///
    /// Falling back to the sole configured host when `active` is unset is safe precisely
    /// because it is unambiguous; with two or more hosts we refuse rather than guess, since
    /// guessing means running an admin command against the wrong instance.
    pub fn resolve_host(&self, flag: Option<&str>, env: &dyn Env) -> Result<HostKey> {
        let given = flag
            .map(str::to_owned)
            .or_else(|| env.get("GEA_HOST"))
            .or_else(|| env.get("GITEA_HOST"));

        if let Some(given) = given {
            return self.lookup(&given);
        }
        if let Some(a) = self.active()? {
            return Ok(a.clone());
        }
        match self.data.hosts.as_slice() {
            [only] => Ok(only.name.clone()),
            _ => Err(Error::new(ErrorKind::NoHostConfigured)),
        }
    }

    /// Adopt an explicitly named host that is not in `hosts.toml`, when a token is available
    /// from the environment. Returns the adopted key, if any.
    ///
    /// Call this *before* [`Hosts::resolve_host`]. It exists to make the CI pattern work with no
    /// configuration file at all:
    ///
    /// ```text
    /// GITEA_HOST=git.example.org GITEA_TOKEN=... gea api user
    /// ```
    ///
    /// `gh` supports exactly this via `GH_HOST` + `GH_TOKEN`, and it is how nearly every CI job
    /// authenticates. Without it, talking to a host named on the command line would first
    /// require `gea auth login` to write a credential file inside a throwaway container —
    /// which is both absurd and, on a container with no keyring, another failure to explain.
    ///
    /// Two deliberate limits:
    ///
    /// - **A token must already be in the environment, and be for this host** (see
    ///   [`super::secrets::EnvStore`]). Adopting a host we have no credential for would only
    ///   convert a clear "not one of your configured hosts" into a confusing 401 later.
    /// - **The entry is never persisted.** `dirty` is left untouched, so a one-off `--host`
    ///   cannot silently accumulate junk in the user's `hosts.toml`.
    pub fn adopt_env_host(&mut self, flag: Option<&str>, env: &dyn Env) -> Result<Option<HostKey>> {
        let Some(given) = flag
            .map(str::to_owned)
            .or_else(|| env.get("GEA_HOST"))
            .or_else(|| env.get("GITEA_HOST"))
        else {
            return Ok(None);
        };

        if self.resolve(&given)?.is_some() {
            return Ok(None);
        }
        if !super::secrets::TOKEN_VARS.iter().any(|v| env.get(v).is_some_and(|t| !t.is_empty())) {
            return Ok(None);
        }

        // `from_input` already chooses the scheme, and is tested for it, so that decision
        // stays in exactly one place.
        let mut entry = HostEntry::from_input(&given)?;
        let key = entry.name.clone();
        // The token must be for this host: one the environment issued for another instance
        // leaves this one "not configured", rather than adopted to be sent nothing.
        let typed = flag.is_some().then(|| key.clone());
        let store = super::secrets::EnvStore::new(env).typed_host(typed);
        let served = store.serves_entry(&entry, self, super::secrets::Slot::Api);
        // Said, not swallowed: the host is then "not configured", and this is why.
        self.warnings.extend(store.take_warnings());
        if !served {
            return Ok(None);
        }
        // The login is unknown until we ask the API; the token carries its own identity.
        entry.active_login = None;
        entry.credential_store = Some(CredentialStore::Env);
        entry.origin = Origin::Env;
        self.data.hosts.push(entry);
        // Deliberately NOT setting `dirty`: ephemeral means ephemeral.
        Ok(Some(key))
    }

    /// Longest-prefix match of `(authority, path)` against the configured hosts.
    ///
    /// Returns the matching host and the *remainder* of the path. Longest-prefix, not first
    /// match, because one authority can host several Gitea instances at different
    /// prefixes; matching `example.org` before `example.org/gitea` would route a request
    /// to whichever happened to be listed first.
    ///
    /// This runs **before** any `owner/name` split. The tempting shortcut — take the last
    /// two path segments — works by accident for subpath installs and breaks on trailing
    /// slashes and on nested groups.
    ///
    /// Refused, as [`Hosts::find`] refuses it, when the instance matched is saved twice.
    pub fn match_prefix<'a>(
        &'a self,
        authority: &str,
        path: &str,
    ) -> Result<Option<(&'a HostEntry, String)>> {
        let segments: Vec<&str> = split_segments(path);
        let candidates = self
            .data
            .hosts
            .iter()
            .filter(|h| h.name.same_host(authority, HostPart::Authority))
            .map(|h| &h.name);

        let Some((key, skip)) = longest_subpath_prefix(candidates, &segments) else {
            return Ok(None);
        };
        Ok(self.find(key.as_str())?.map(|h| (h, segments[skip..].join("/"))))
    }

    /// The saved host `input` names, as someone typed it (`--host`, `$GEA_HOST`, `active`,
    /// `gea config --host`): the host saved under exactly that name, else [`Hosts::find`]'s.
    ///
    /// The one reading of a typed host. Exactly the saved name first, so every saved name
    /// selects its own entry, the name the commands gea prints carry: one that no longer reads
    /// as a host, and either of two names saved for the one instance, which is how one of them
    /// is logged out. Every per-host thing is then kept under the entry's
    /// [`name`](HostEntry::name), as saved.
    ///
    /// A host typed with `https://` that is saved over plain `http` is refused rather than
    /// found: reaching it as saved would send its token in the clear to a user who asked for
    /// TLS. (Typed with `http://`, an `https` entry is found: that only adds TLS.)
    pub fn resolve(&self, input: &str) -> Result<Option<&HostEntry>> {
        Self::over_its_scheme(input.trim(), self.naming(input)?)
    }

    /// The saved host `input` names, read as [`Hosts::resolve`] reads it but without its refusal
    /// of a host named over https and saved over http: for what sends the host nothing, such as
    /// removing a login or writing a setting, and for [`Hosts::add_host`], which moves such an
    /// entry to https. Never for picking where a credential goes.
    pub fn naming(&self, input: &str) -> Result<Option<&HostEntry>> {
        let exact = input.trim();
        // A saved name carries no scheme unless it was saved with one; one written in front of
        // it (`-R https://name/o/r`) still names that entry as saved.
        let bare = ["https://", "http://"]
            .iter()
            .find_map(|scheme| {
                exact.get(..scheme.len()).filter(|s| s.eq_ignore_ascii_case(scheme))?;
                exact.get(scheme.len()..)
            })
            .unwrap_or(exact);
        let saved = |name: &str| self.data.hosts.iter().find(|h| h.name.as_str() == name);
        Ok(match saved(exact).or_else(|| saved(bare)) {
            Some(h) => Some(h),
            None => match self.shown_as(exact) {
                Some(h) => Some(h),
                None => self.find(input)?,
            },
        })
    }

    /// The saved host a URL from the environment or a server names (`$GITEA_INSTANCE_URL`), by
    /// [`Hosts::find`]: never an exact saved name, since the URL names an instance, not an entry.
    /// Refused, as [`Hosts::resolve`] refuses it, when written with `https://` and saved over
    /// plain http.
    pub fn find_url(&self, url: &str) -> Result<Option<&HostEntry>> {
        Self::over_its_scheme(url.trim(), self.find(url)?)
    }

    /// Whether `e` is the refusal of a host named over https that is saved over plain http
    /// ([`Hosts::resolve`]): one a command must pass on, never take for "no repository here".
    pub fn is_plain_http_refusal(e: &Error) -> bool {
        matches!(e.kind(), ErrorKind::Usage(m) if m.contains(PLAIN_HTTP_REFUSAL))
    }

    /// A usage error when `named`, a URL that selected the saved host `key` (a remote's, a
    /// repository argument's), is written with `https://` and `key` is saved over plain http:
    /// as [`Hosts::resolve`] refuses such a host typed on its own.
    pub fn over_https_only(&self, named: &str, key: &HostKey) -> Result<()> {
        Self::over_its_scheme(named.trim(), self.get(key)).map(|_| ())
    }

    /// `found`, the entry `named` selected, unless `named` asks for https and `found` is saved
    /// over plain http, where its token would travel in the clear.
    fn over_its_scheme<'a>(
        named: &str,
        found: Option<&'a HostEntry>,
    ) -> Result<Option<&'a HostEntry>> {
        match found {
            Some(h) if has_scheme(named, "https") && has_scheme(&h.url, "http") => {
                Err(usage(format!(
                    "{} names {} over https, but hosts.toml saves it as {}, {PLAIN_HTTP_REFUSAL}. \
                     To use it over https, log in to it so: {}; to use it over http as saved, \
                     name it {}",
                    crate::http::redact::typed(named),
                    h.name,
                    crate::http::redact::url(&h.url),
                    // The saved address over https, credentials left out: the name need not
                    // say all of it (a path it leaves out).
                    crate::error::render::command(
                        "auth login",
                        Some(&to_https(&without_credentials(&h.url))),
                        None
                    ),
                    without_credentials(&h.url),
                )))
            }
            found => Ok(found),
        }
    }

    /// The one saved host kept with credentials in its name whose name, as printed (masked),
    /// is `shown`: what the commands gea prints for it carry. `None` when no host, or more
    /// than one, prints so.
    fn shown_as(&self, shown: &str) -> Option<&HostEntry> {
        shown_as(&self.data.hosts, shown)
    }

    /// The saved host `seen` names, however either is spelled: `seen` (a remote's host, git's
    /// `host=`, a host matched from one) and each saved name are compared through
    /// [`HostKey::same_host`], so `bücher.example` finds a host saved as `xn--bcher-kva.example`
    /// and `127.0.0.1` one saved as `0x7f.1`. The entry keeps its saved name, which is what
    /// every credential is filed under. `Ok(None)` when no saved host is that one, `seen`
    /// unreadable as a host among them. A typed host is read by [`Hosts::resolve`], which
    /// takes a saved name as it is before this.
    ///
    /// Two saved names for the one instance are refused here, when that instance is looked up,
    /// and not on load: every other host still works, and a usage error naming both says how to
    /// remove either. Picking one would reach the instance with whichever credentials came
    /// first.
    pub fn find(&self, seen: &str) -> Result<Option<&HostEntry>> {
        let mut found = self.data.hosts.iter().filter(|h| h.name.same_host(seen, HostPart::Site));
        let Some(first) = found.next() else { return Ok(None) };
        match found.next() {
            None => Ok(Some(first)),
            Some(second) => {
                let named = |h: &HostEntry| h.name.to_string();
                let (a, b) = (named(first), named(second));
                Err(usage(format!(
                    "hosts.toml has both '{a}' and '{b}' for the same instance; keep either and \
                     log out every login of the other. To keep '{a}': {}. To keep '{b}': {}",
                    logout_every_login(second),
                    logout_every_login(first),
                )))
            }
        }
    }

    /// [`Hosts::resolve`], with a host it does not find refused: as not a host when `given` does
    /// not read as one, else as [`ErrorKind::UnknownHost`], which lists the saved ones.
    pub fn lookup(&self, given: &str) -> Result<HostKey> {
        match self.resolve(given)? {
            Some(h) => Ok(h.name.clone()),
            None => {
                HostKey::parse(given)?;
                Err(self.unknown_host(given))
            }
        }
    }

    /// [`Hosts::find`], with a host it does not find refused as [`ErrorKind::UnknownHost`]: for
    /// a host matched from a remote, which names the instance and so is refused when it is saved
    /// twice, even when it is one of the saved names.
    pub fn lookup_seen(&self, seen: &str) -> Result<HostKey> {
        match self.find(seen)? {
            Some(h) => Ok(h.name.clone()),
            None => Err(self.unknown_host(seen)),
        }
    }

    /// The name of `config.toml`'s per-host section for `input`, as typed: a saved host's name
    /// as saved ([`Hosts::resolve`]), so a setting written for it is the one read for it under
    /// any spelling; for a host that is not saved, the name as [`HostKey::parse`] spells it.
    pub fn config_key(&self, input: &str) -> Result<HostKey> {
        match self.naming(input)? {
            Some(h) => Ok(h.name.clone()),
            None => HostKey::parse(input),
        }
    }

    /// Refused as not configured, naming the host without any credentials typed into it: the
    /// message and its `auth login --host` remedy are printed, and pasted.
    fn unknown_host(&self, given: &str) -> Error {
        // The echo of what was typed is masked the broad way; the command to paste names the
        // host without its credentials, as a later run reads it.
        let shown = crate::http::redact::typed(given);
        let login_as = login_spelling(given).unwrap_or_else(|| shown.clone());
        Error::new(ErrorKind::UnknownHost { given: shown, login_as, known: self.known() })
    }
}

/// `url` without the userinfo in its authority, cut at the authority's last `@`: `None` when
/// it has none (an `@` in its path included), an `Err` when what stands before an `@` past the
/// authority reads as a userinfo cut short (`me:s3cr/et@h`, a `/` in the password), which
/// nothing should rewrite.
fn without_userinfo(url: &str) -> Option<std::result::Result<String, ()>> {
    let (scheme, rest) = url.split_once("://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    match authority.rfind('@') {
        Some(at) => Some(Ok(format!("{scheme}://{}{tail}", &authority[at + 1..]))),
        // An `@` past the authority is a path's own unless what stands before the first one
        // reads as a userinfo cut short at a `/` in its password (`me:s3cr/et@h`).
        None => {
            let (before, after_at) = rest.split_once('@')?;
            let first = before.split('/').next().unwrap_or(before);
            // A bracketed IPv6 literal's colons are its own: only one after the `]` is a port's.
            let colon_part = match first.strip_prefix('[') {
                Some(v6) => v6.split_once(']').map_or("", |(_, rest)| rest),
                None => first,
            };
            let (_, after) = colon_part.split_once(':')?;
            let digits = !after.is_empty() && after.bytes().all(|b| b.is_ascii_digit());
            // `user:pa` of `user:pa/ss@host`: a `:` before the first `/` followed by no port. A
            // password of digits reads as a port, and is told from one by what follows the `@`:
            // a host (`me:1234/abc@h.example`), where a path's `@` is followed by more path.
            let host_after = after_at.split(['/', '?', '#']).next().unwrap_or_default();
            let names_a_host = host_after.contains('.')
                || host_after.starts_with('[')
                || host_after.eq_ignore_ascii_case("localhost");
            (!digits || names_a_host).then_some(Err(()))
        }
    }
}

/// What every refusal of a host named over https and saved over http says, by which
/// [`Hosts::is_plain_http_refusal`] knows one.
const PLAIN_HTTP_REFUSAL: &str = "over plain http, where its token would travel in the clear";

/// `url` over https: an `http://` in front of it replaced, its port and path kept. A port is
/// kept as written, so `http://h:3000` becomes `https://h:3000`.
fn to_https(url: &str) -> String {
    match url.trim().split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => format!("https://{rest}"),
        _ => url.to_owned(),
    }
}

/// Whether `value` is written with `scheme://`, in any case.
fn has_scheme(value: &str, scheme: &str) -> bool {
    value.trim().split_once("://").is_some_and(|(s, _)| s.eq_ignore_ascii_case(scheme))
}

/// How `gea auth login --host` must name the host `given` reads as, for a remedy to paste: without
/// any credentials typed into it, and with its scheme where the name alone would read back with
/// another one ([`HostEntry::host_flag`]). `None` when `given` reads as no host.
pub fn login_spelling(given: &str) -> Option<String> {
    let entry = HostEntry::from_input(given).ok()?;
    let name = entry.name.without_credentials().unwrap_or_else(|| entry.name.clone());
    Some(match entry.host_flag() {
        Some(_) => format!("{}://{name}", entry.url.split_once("://")?.0),
        None => name.to_string(),
    })
}

/// [`Hosts::shown_as`], over `hosts`.
fn shown_as<'a>(hosts: &'a [HostEntry], shown: &str) -> Option<&'a HostEntry> {
    let mut found =
        hosts.iter().filter(|h| h.name.holds_credentials() && h.name.to_string() == shown);
    match (found.next(), found.next()) {
        (Some(h), None) => Some(h),
        _ => None,
    }
}

/// [`logout_commands`] for `entry`, one of `hosts`, when they select it: always, unless its name
/// holds credentials and is printed masked alike with another's, which nothing typed can tell
/// apart. Empty then.
fn selecting_logouts(hosts: &[HostEntry], entry: &HostEntry) -> Vec<String> {
    if entry.name.holds_credentials() && shown_as(hosts, &entry.name.to_string()).is_none() {
        return Vec::new();
    }
    logout_commands(entry)
}

/// [`logout_commands`] in a sentence: each in backticks, `` and ``-joined.
fn logout_every_login(entry: &HostEntry) -> String {
    logout_commands(entry).iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(" and ")
}

/// The commands that remove `entry`: one `gea auth logout` per login, each naming its host and
/// login quoted for a shell, the last login taking the entry with it; for an entry with no login,
/// the one `gea auth logout --host` that removes it. Never empty.
fn logout_commands(entry: &HostEntry) -> Vec<String> {
    let host = shell_word(&entry.name.to_string());
    if entry.logins.is_empty() {
        return vec![format!("gea auth logout --host {host}")];
    }
    entry
        .logins
        .iter()
        .map(|l| format!("gea auth logout --host {host} --login {}", shell_word(&l.user)))
        .collect()
}

/// Splits a URL path into non-empty segments.
///
/// Dropping empty segments is what makes a trailing slash, a leading slash, and a doubled
/// slash all harmless — the three shapes that break "last two path segments" parsers.
pub fn split_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// Picks the candidate host whose subpath is the **longest** prefix of `segments`, and returns
/// how many segments it consumed.
///
/// Longest, not first: one authority can serve several Gitea instances at different path
/// prefixes, and matching `example.org` ahead of `example.org/gitea` would silently route
/// requests to the wrong instance. Shared by [`Hosts::match_prefix`] and
/// [`crate::context::remote_url::resolve`] so the two cannot drift — they differ only in how
/// they filter candidates by authority, which is the SSH-port question, not this one.
pub fn longest_subpath_prefix<'a, I>(
    candidates: I,
    segments: &[&str],
) -> Option<(&'a HostKey, usize)>
where
    I: IntoIterator<Item = &'a HostKey>,
{
    let mut best: Option<(&HostKey, usize)> = None;
    for key in candidates {
        // A saved name is read first, as `HostKey::same_host` reads it for the authority.
        let read = key.as_read();
        let prefix = split_segments(read.subpath());
        if segments.len() < prefix.len() || segments[..prefix.len()] != prefix[..] {
            continue;
        }
        if best.is_none_or(|(_, n)| prefix.len() > n) {
            best = Some((key, prefix.len()));
        }
    }
    best
}

impl std::fmt::Debug for Hosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hosts")
            .field("path", &self.path)
            .field("active", &self.data.active)
            .field("hosts", &self.data.hosts)
            .finish()
    }
}

/// Checks `hosts.toml`'s mode, and returns a warning rather than an error.
///
/// The condition is "any group or other bit is set", not "the mode is not exactly 0600".
/// A stricter mode such as 0400 is *safer*, and warning about it would train users to
/// ignore the warning that matters — the one that says another local account can read
/// their token.
fn permission_warning(path: &Path) -> Option<ErrorKind> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).ok()?.permissions().mode() & 0o7777;
        if mode & 0o077 != 0 {
            return Some(ErrorKind::CredFilePermissions { path: path.to_owned(), mode });
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PemPath;

    #[test]
    fn host_key_normalization() {
        let cases: &[(&str, &str)] = &[
            ("git.example.org", "git.example.org"),
            ("https://git.example.org/", "git.example.org"),
            // DNS is case-insensitive; the identity must not depend on typing.
            ("HTTPS://Git.Example.ORG", "git.example.org"),
            // A non-default port is part of the identity.
            ("http://localhost:3000", "localhost:3000"),
            // :443 and :80 are not.
            ("https://git.example.org:443", "git.example.org"),
            ("http://git.example.org:80", "git.example.org"),
            // Subpath installs: the prefix IS the identity.
            ("https://example.org/gitea", "example.org/gitea"),
            ("https://example.org/gitea/", "example.org/gitea"),
            // Credentials never survive.
            ("https://user:tok@git.example.org", "git.example.org"),
            // Pasting the API base is the most common --host mistake.
            ("https://git.example.org/api/v1", "git.example.org"),
            ("https://example.org/gitea/api/v1", "example.org/gitea"),
        ];
        for (input, want) in cases {
            let got = HostKey::parse(input).unwrap();
            assert_eq!(got.as_str(), *want, "input {input:?}");
            assert!(!got.as_str().contains("tok"), "credentials leaked from {input:?}");
        }
    }

    /// Bug this prevents: a printed `--host h:3000` for a plain-http host, which a later run
    /// reads as `https://h:3000`, so the pasted command reconnects over another scheme. Only a
    /// host whose name alone reads back with another scheme is spelled as its whole address.
    #[test]
    fn a_host_is_addressed_by_name_unless_the_name_would_change_its_scheme() {
        let flag = |input: &str| HostEntry::from_input(input).unwrap().host_flag();
        assert_eq!(flag("http://h.example:3000").as_deref(), Some("http://h.example:3000"));
        assert_eq!(flag("http://h.example/gitea").as_deref(), Some("http://h.example/gitea"));
        assert_eq!(flag("https://h.example"), None);
        assert_eq!(flag("h.example"), None);
        // A local instance is plain http by default, so its name already says so.
        assert_eq!(flag("http://localhost:3000"), None);
        assert_eq!(flag("https://localhost:3000").as_deref(), Some("https://localhost:3000"));

        // The address finds the same saved host the name does.
        let mut hosts = Hosts::empty_at(Path::new("/nonexistent/hosts.toml"));
        hosts.add_host("http://h.example:3000").unwrap();
        let found = hosts.resolve("http://h.example:3000").unwrap().map(|e| e.name.to_string());
        assert_eq!(found.as_deref(), Some("h.example:3000"));
    }

    #[test]
    fn host_key_parts() {
        let k = HostKey::parse("https://example.org:3000/gitea/sub").unwrap();
        assert_eq!(k.authority(), "example.org:3000");
        assert_eq!(k.host(), "example.org");
        assert_eq!(k.port(), Some(3000));
        assert_eq!(k.subpath(), "gitea/sub");

        let k = HostKey::parse("[::1]:3000").unwrap();
        assert_eq!(k.host(), "[::1]");
        assert_eq!(k.port(), Some(3000));
    }

    #[test]
    fn host_key_rejects_junk() {
        assert!(HostKey::parse("").is_err());
        assert!(HostKey::parse("host:notaport").is_err());
        assert!(HostKey::parse("host name").is_err());
    }

    /// Bug this prevents: a host that does not parse quoted back with the password typed in it.
    #[test]
    fn a_refused_host_is_quoted_without_its_credentials() {
        for typed in ["https://user:hunter2-in-the-host@", "user:hunter2-in-the-host@:99999"] {
            let e = HostKey::parse(typed).expect_err(typed).to_string();
            assert!(!e.contains("hunter2"), "{e}");
            assert!(e.contains("<redacted>@"), "{e}");
        }
    }

    /// Bug this prevents: a password with an `@` or a `?` in it splitting the authority in the
    /// wrong place, so part of it became the host; and one with a `/` in it read as a host and
    /// a path. The whole userinfo is dropped. A password with a `?`, a `#` or a `/` in it is one
    /// the standard reads as a port or a path, not what was typed, so it is refused and asked
    /// for percent-encoded (these were once read past, by a reading of gea's own that no URL
    /// library shares); so is any `@` after the host, where a host has nothing to put one.
    #[test]
    fn host_key_drops_the_whole_userinfo_and_refuses_an_ambiguous_one() {
        for typed in [
            "https://u:P@ssW0rdQ@git.example.org",
            "u:Kx3v:Lm8Ty@git.example.org",
            "//u:Pq8x@ssW0rdQ@Git.Example.org/",
            "https://u:S3cr%3FtZq@git.example.org/",
        ] {
            assert_eq!(HostKey::parse(typed).expect(typed).as_str(), "git.example.org", "{typed}");
        }
        for typed in [
            "https://u:S3cr?tZq9@git.example.org/",
            "https://u:Hj4m#Kp2Wz@git.example.org?x=1",
            "https://u:Ab7k/Cd9Xy@git.example.org",
            "https://u:Pw3d@Qs5x/Ry7z@git.example.org",
            "https://Tk9Qm2/Xv7Lp@git.example.org",
            "Ab3q/Cd4w/Ef5z@git.example.org",
            "git.example.org/sub@x",
        ] {
            let e = HostKey::parse(typed).expect_err(typed).to_string();
            assert!(e.contains("%2F"), "{e}");
            for fragment in ["S3cr", "tZq9", "Hj4m", "Kp2Wz", "Ab7k", "Cd9Xy", "Pw3d", "Qs5x"] {
                assert!(!e.contains(fragment), "{e}");
            }
            for fragment in ["Ry7z", "Tk9Qm2", "Xv7Lp", "Ab3q", "Cd4w", "Ef5z"] {
                assert!(!e.contains(fragment), "{e}");
            }
        }
    }

    /// `add_host` hands back the host it was asked for, keeps the list sorted, and adds nothing
    /// for a host it already has; the first host added becomes active.
    #[test]
    fn add_host_returns_its_host_in_a_sorted_list_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        for input in ["m.example", "z.example", "a.example", "m.example"] {
            let name = h.add_host(input).unwrap().name.to_string();
            assert!(name.contains(input), "{input} -> {name}");
        }
        let names: Vec<String> = h.hosts().iter().map(|e| e.name.to_string()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert_eq!(names.len(), 3);
        assert!(h.active().unwrap().is_some_and(|a| a.as_str().contains("m.example")));
    }

    #[test]
    fn two_logins_on_one_host() {
        // The case gh's host-keyed map cannot represent, and the reason for the named list.
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        let key = h.add_host("https://git.example.org").unwrap().name.clone();
        h.add_login(&key, "perf3ct", None, vec![], None).unwrap();
        h.add_login(&key, "ci-bot", None, vec![], None).unwrap();

        assert_eq!(h.get(&key).unwrap().logins.len(), 2);
        // The first login added became active.
        assert_eq!(h.resolve_login(&key, None).unwrap(), "perf3ct");
        h.select_login(&key, "ci-bot").unwrap();
        assert_eq!(h.resolve_login(&key, None).unwrap(), "ci-bot");
        // An explicit --login still wins.
        assert_eq!(h.resolve_login(&key, Some("perf3ct")).unwrap(), "perf3ct");
        assert!(h.resolve_login(&key, Some("nobody")).is_err());
    }

    #[test]
    fn round_trip_preserves_two_logins_and_the_active_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        let key = h.add_host("localhost:3000").unwrap().name.clone();
        h.add_login(&key, "b", None, vec!["read:repository".into()], None).unwrap();
        h.add_login(&key, "a", None, vec![], None).unwrap();
        h.select_login(&key, "a").unwrap();
        h.set_cached_store(&key, CredentialStore::File);
        h.save().unwrap();

        let reread = Hosts::load_at(&path).unwrap();
        assert!(reread.warnings().is_empty(), "{:?}", reread.warnings());
        let entry = reread.get(&key).unwrap();
        assert_eq!(entry.url, "http://localhost:3000", "loopback should default to http");
        assert_eq!(entry.logins.len(), 2);
        assert_eq!(entry.active_login.as_deref(), Some("a"));
        assert_eq!(reread.cached_store(&key), Some(CredentialStore::File));
        assert_eq!(entry.login("b").unwrap().scopes.len(), 1);
    }

    #[test]
    fn saved_file_is_0600() {
        // Regression net for: a token in hosts.toml readable by every local account.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        h.add_host("git.example.org").unwrap();
        h.save().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "hosts.toml mode is {mode:o}");
        }
    }

    #[test]
    fn loose_permissions_warn_but_do_not_fail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        std::fs::write(&path, "active = \"git.example.org\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let h = Hosts::load_at(&path).unwrap();
            assert!(matches!(
                h.warnings().first(),
                Some(ErrorKind::CredFilePermissions { mode: 0o644, .. })
            ));
        }
    }

    #[test]
    fn unknown_host_lists_the_known_ones() {
        // The point of UnknownHost::known: the message can suggest what the user meant.
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("git.example.org").unwrap();
        h.add_host("codeberg.org").unwrap();
        let err =
            h.resolve_host(Some("git.exmaple.org"), &super::super::MapEnv::new()).unwrap_err();
        match &*err.kind {
            ErrorKind::UnknownHost { given, known, .. } => {
                assert_eq!(given, "git.exmaple.org");
                assert_eq!(known, &["codeberg.org".to_owned(), "git.example.org".to_owned()]);
            }
            other => panic!("wrong kind: {other:?}"),
        }
    }

    #[test]
    fn the_ci_pattern_works_with_no_config_file() {
        // GITEA_HOST + GITEA_TOKEN and nothing else must work. `gh` supports exactly this
        // via GH_HOST + GH_TOKEN, and it is how nearly every CI job authenticates. Requiring
        // `gea auth login` first would mean writing a credential file inside a throwaway
        // container just to talk to a host we were handed on the command line.
        use super::super::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));

        let env = MapEnv::new().with("GITEA_HOST", "git.example.org").with("GITEA_TOKEN", "tok");

        let adopted = h.adopt_env_host(None, &env).unwrap().expect("should adopt");
        assert_eq!(adopted.as_str(), "git.example.org");
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "git.example.org");
        assert_eq!(h.get(&adopted).unwrap().url, "https://git.example.org");
    }

    #[test]
    fn an_adopted_host_is_never_written_to_disk() {
        // A one-off `--host` must not accumulate junk in the user's hosts.toml.
        use super::super::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        let env = MapEnv::new().with("GITEA_TOKEN", "tok");

        let key = h.adopt_env_host(Some("git.example.org"), &env).unwrap().expect("should adopt");
        assert_eq!(h.get(&key).map(|e| e.origin), Some(Origin::Env), "and says so");
        h.save_if_dirty().unwrap();

        assert!(!path.exists(), "an ephemeral host must not create hosts.toml");

        // Nor is it saved by a write that saves another host in the same run.
        assert_eq!(h.add_host("other.example").unwrap().origin, Origin::File);
        h.save_if_dirty().unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("other.example") && !text.contains("git.example.org"), "{text}");
    }

    #[test]
    fn a_host_with_no_token_anywhere_is_not_adopted() {
        // Adopting a host we have no credential for would turn a clear "not one of your
        // configured hosts" into a confusing 401 one call later.
        use super::super::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        let env = MapEnv::new().with("GITEA_HOST", "git.example.org");

        assert!(h.adopt_env_host(None, &env).unwrap().is_none());
        assert!(matches!(
            *h.resolve_host(None, &env).unwrap_err().kind,
            ErrorKind::UnknownHost { .. }
        ));
    }

    #[test]
    fn resolve_host_precedence() {
        use super::super::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("git.example.org").unwrap();
        h.add_host("codeberg.org").unwrap();
        h.set_active(&HostKey::parse("codeberg.org").unwrap()).unwrap();

        let env = MapEnv::new().with("GITEA_HOST", "git.example.org");
        // --host beats the environment...
        assert_eq!(h.resolve_host(Some("codeberg.org"), &env).unwrap().as_str(), "codeberg.org");
        // ...the environment beats `active`...
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "git.example.org");
        // ...and `active` is the last resort.
        assert_eq!(h.resolve_host(None, &MapEnv::new()).unwrap().as_str(), "codeberg.org");
    }

    #[test]
    fn no_hosts_configured() {
        let dir = tempfile::tempdir().unwrap();
        let h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        assert!(matches!(
            *h.resolve_host(None, &super::super::MapEnv::new()).unwrap_err().kind,
            ErrorKind::NoHostConfigured
        ));
    }

    #[test]
    fn longest_prefix_wins_over_first_match() {
        // Regression net for: two Gitea instances behind one proxy, where matching the
        // bare authority first would send requests to the wrong one.
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("https://example.org").unwrap();
        h.add_host("https://example.org/gitea").unwrap();

        let (host, rest) = h.match_prefix("example.org", "/gitea/owner/repo").unwrap().unwrap();
        assert_eq!(host.name.as_str(), "example.org/gitea");
        assert_eq!(rest, "owner/repo");

        let (host, rest) = h.match_prefix("example.org", "/owner/repo").unwrap().unwrap();
        assert_eq!(host.name.as_str(), "example.org");
        assert_eq!(rest, "owner/repo");

        assert!(h.match_prefix("other.example", "/owner/repo").unwrap().is_none());
    }

    /// Bug this prevents: git's `host=` compared with a saved host as typed, so a host git names
    /// in Unicode or as another form of an IP address found no credential. Both are read by the
    /// one reading of a host; a subpath install still matches only with its path.
    #[test]
    fn a_host_is_matched_however_it_is_spelled() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("https://xn--bcher-kva.example").unwrap();
        h.add_host("127.0.0.1:3000").unwrap();
        h.add_host("h/gitea").unwrap();

        for (authority, saved) in [
            ("bücher.example", "xn--bcher-kva.example"),
            ("BÜCHER.example", "xn--bcher-kva.example"),
            ("0x7f.1:3000", "127.0.0.1:3000"),
            ("127.0.0.1:3000", "127.0.0.1:3000"),
        ] {
            let (host, rest) = h.match_prefix(authority, "o/r.git").unwrap().expect(authority);
            assert_eq!((host.name.as_str(), rest.as_str()), (saved, "o/r.git"), "{authority}");
        }
        assert!(h.match_prefix("0x7f.1", "o/r").unwrap().is_none(), "the port is part of the host");

        let (host, rest) = h.match_prefix("h", "gitea/o/r.git").unwrap().unwrap();
        assert_eq!((host.name.as_str(), rest.as_str()), ("h/gitea", "o/r.git"));
        assert!(h.match_prefix("h", "o/r.git").unwrap().is_none(), "only with the subpath");
        assert!(h.match_prefix("h", "").unwrap().is_none(), "only with the subpath");
    }

    fn saved(dir: &Path, names: &[&str], active: Option<&str>) -> (PathBuf, String) {
        let mut text = active.map(|a| format!("active = \"{a}\"\n\n")).unwrap_or_default();
        for n in names {
            text.push_str(&format!(
                "[[hosts]]\nname = \"{n}\"\nurl = \"https://{n}\"\nactive_login = \"me\"\n\n\
                 [[hosts.logins]]\nuser = \"me\"\n\n"
            ));
        }
        let path = dir.join(HOSTS_FILE);
        write_atomic(&path, &text, Some(0o600)).unwrap();
        (path, text)
    }

    /// Bug this prevents: a host saved before the parser spelled internationalised names and IP
    /// addresses as it does now (`bücher.example`, `0x7f.1`) answering to neither spelling, its
    /// credentials, filed under the name as saved, lost; and a saved name the parser no longer
    /// reads failing the whole file. A saved name is kept as written, for good, and found by the
    /// host it reads as; one that no longer reads as a host loads, with a warning, and answers
    /// only to itself. Loading never rewrites the file.
    #[test]
    fn a_saved_name_is_kept_as_written_and_found_however_the_host_is_spelled() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["bücher.example/gitea", "0x7f.1:3000", "not a host"];
        let (path, text) = saved(dir.path(), &names, Some("0x7f.1:3000"));
        let mut h = Hosts::load_at(&path).unwrap();
        let warnings = h.take_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let ErrorKind::Warning { problem, fix } = &warnings[0] else { panic!("{warnings:?}") };
        assert!(problem.contains("not a host"), "{problem}");
        assert_eq!(
            fix,
            &WarningFix::LogOut(vec!["gea auth logout --host 'not a host' --login me".to_owned()])
        );
        assert_eq!(h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(), names);

        let env = super::super::MapEnv::new();
        for (typed, want) in [
            ("https://xn--bcher-kva.example/gitea/", "bücher.example/gitea"),
            ("BÜCHER.example/gitea", "bücher.example/gitea"),
            ("bücher.example/gitea", "bücher.example/gitea"),
            ("127.0.0.1:3000", "0x7f.1:3000"),
            ("not a host", "not a host"),
        ] {
            assert_eq!(h.resolve_host(Some(typed), &env).expect(typed).as_str(), want, "{typed}");
        }
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "0x7f.1:3000");
        assert!(h.resolve_host(Some("bücher.example"), &env).is_err(), "the subpath counts");
        assert!(h.resolve_host(Some("not  a host"), &env).is_err(), "only the exact name");

        let (entry, rest) =
            h.match_prefix("xn--bcher-kva.example", "gitea/o/r.git").unwrap().unwrap();
        assert_eq!((entry.name.as_str(), rest.as_str()), ("bücher.example/gitea", "o/r.git"));
        let (entry, _) = h.match_prefix("127.0.0.1:3000", "o/r.git").unwrap().unwrap();
        assert_eq!(entry.name.as_str(), "0x7f.1:3000");

        h.save_if_dirty().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "a load writes nothing");
        h.save().unwrap();
        let after = Hosts::load_at(&path).unwrap();
        assert_eq!(after.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(), names);
        assert_eq!(after.active().unwrap().map(HostKey::as_str), Some("0x7f.1:3000"));
    }

    /// Bug this prevents: two saved names that read as one instance silently resolving to
    /// whichever came first, so a command reached the instance with the other name's
    /// credentials. The instance is refused when it is looked up, naming both and how to remove
    /// one; every other host still works, and the exact saved name still finds its entry for
    /// that removal.
    #[test]
    fn two_names_for_one_instance_are_refused_only_when_it_is_looked_up() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = saved(
            dir.path(),
            &["bücher.example", "xn--bcher-kva.example", "other.example"],
            Some("https://bücher.example/"),
        );
        let mut h = Hosts::load_at(&path).unwrap();
        assert!(h.take_warnings().is_empty(), "nothing is said until the host is looked up");
        let env = super::super::MapEnv::new();

        assert_eq!(h.resolve_host(Some("other.example"), &env).unwrap().as_str(), "other.example");
        let (entry, _) = h.match_prefix("other.example", "o/r").unwrap().unwrap();
        assert_eq!(entry.name.as_str(), "other.example");

        let want = "hosts.toml has both 'bücher.example' and 'xn--bcher-kva.example' for the same \
                    instance; keep either and log out every login of the other. To keep \
                    'bücher.example': `gea auth logout --host xn--bcher-kva.example --login me`. \
                    To keep 'xn--bcher-kva.example': \
                    `gea auth logout --host 'bücher.example' --login me`";
        for typed in [Some("BÜCHER.example"), Some("https://bücher.example/"), None] {
            let e = h.resolve_host(typed, &env).expect_err("refused");
            assert!(matches!(*e.kind, ErrorKind::Usage(_)), "{e:?}");
            assert_eq!(e.to_string(), want, "{typed:?}");
        }
        let e = h.match_prefix("bücher.example", "o/r").expect_err("refused");
        assert_eq!(e.to_string(), want);
        assert!(h.add_host("BÜCHER.example").is_err(), "nor is a login added to either");

        // Each saved name, exactly as saved, is its own entry: what the advice's commands name.
        for name in ["bücher.example", "xn--bcher-kva.example"] {
            assert_eq!(h.resolve_host(Some(name), &env).unwrap().as_str(), name);
            assert_eq!(h.add_host(name).unwrap().name.as_str(), name);
        }
    }

    /// Bug this prevents: the collision advice naming one entry, with a logout that removes only
    /// the active login of a host that has two, so the entry, and the collision, stay. Either
    /// entry can go, and every login of it is named.
    #[test]
    fn the_collision_advice_logs_out_every_login_of_either_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let text = "[[hosts]]\nname = \"0x7f.1:3000\"\nurl = \"http://0x7f.1:3000\"\n\n\
                    [[hosts]]\nname = \"127.0.0.1:3000\"\nurl = \"http://127.0.0.1:3000\"\n\
                    [[hosts.logins]]\nuser = \"ci bot\"\n[[hosts.logins]]\nuser = \"me\"\n";
        write_atomic(&path, text, Some(0o600)).unwrap();
        let h = Hosts::load_at(&path).unwrap();
        let said = h.lookup("http://127.0.0.1:3000/").expect_err("refused").to_string();
        assert!(
            said.contains(
                "To keep '0x7f.1:3000': `gea auth logout --host 127.0.0.1:3000 --login 'ci bot'` \
                 and `gea auth logout --host 127.0.0.1:3000 --login me`."
            ),
            "{said}"
        );
        assert!(said.ends_with("To keep '127.0.0.1:3000': `gea auth logout --host 0x7f.1:3000`"));
    }

    /// Bug this prevents: the advice to remove a saved name that no longer reads as a host
    /// naming one `gea auth logout --host`, which logs out only the active login of an entry with
    /// two and leaves the entry. Every login is named; an entry with none is removed by one.
    #[test]
    fn the_advice_for_a_name_that_is_not_a_host_logs_out_every_login() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let text = "[[hosts]]\nname = \"not a host\"\nurl = \"https://h\"\n\
                    [[hosts.logins]]\nuser = \"ci bot\"\n[[hosts.logins]]\nuser = \"me\"\n\n\
                    [[hosts]]\nname = \"no:host\"\nurl = \"https://g\"\n";
        write_atomic(&path, text, Some(0o600)).unwrap();
        let fixes: Vec<WarningFix> = Hosts::load_at(&path)
            .unwrap()
            .take_warnings()
            .into_iter()
            .filter_map(|k| match k {
                ErrorKind::Warning { fix, .. } => Some(fix),
                _ => None,
            })
            .collect();
        assert_eq!(
            fixes,
            [
                WarningFix::LogOut(vec![
                    "gea auth logout --host 'not a host' --login 'ci bot'".to_owned(),
                    "gea auth logout --host 'not a host' --login me".to_owned(),
                ]),
                WarningFix::LogOut(vec!["gea auth logout --host no:host".to_owned()]),
            ]
        );
    }

    /// Bug this prevents: a name in `hosts.toml` written as a URL with credentials in it (by
    /// hand) kept as written, so the token in it was printed wherever the host is named — `auth
    /// status`, every hint and advice — and filed credentials under a name holding it. Such a name
    /// is used as the parser reads it, without them (as gea read every saved name before names
    /// were kept as written, so a credential filed under it then is found), with one warning,
    /// masked, to remove them from the file; `active` naming it follows it.
    #[test]
    fn a_saved_name_with_credentials_in_it_is_used_without_them() {
        let dir = tempfile::tempdir().unwrap();
        let named = "https://me:s3cr3tT0k@Git.Example.org/";
        let path = dir.path().join(HOSTS_FILE);
        let text = format!(
            "active = \"{named}\"\n\n[[hosts]]\nname = \"{named}\"\n\
             url = \"https://git.example.org\"\nactive_login = \"me\"\n\
             [[hosts.logins]]\nuser = \"me\"\n\n\
             [[hosts]]\nname = \"other.example\"\nurl = \"https://other.example\"\n"
        );
        write_atomic(&path, &text, Some(0o600)).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let warnings = h.take_warnings();
        let said: Vec<String> = warnings.iter().map(|k| format!("{k:?}")).collect();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(!said[0].contains("s3cr3tT0k"), "{said:?}");
        let ErrorKind::Warning { problem, fix } = &warnings[0] else { panic!("{said:?}") };
        assert!(problem.contains("as 'git.example.org'"), "{problem}");
        assert_eq!(
            fix,
            &WarningFix::RemoveCredentials {
                masked: "https://<redacted>@Git.Example.org/".to_owned(),
                host: "git.example.org".to_owned(),
                path: path.clone(),
            }
        );
        assert_eq!(
            h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(),
            ["git.example.org", "other.example"]
        );
        let env = super::super::MapEnv::new();
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "git.example.org");
        assert_eq!(h.lookup("git.example.org").unwrap().as_str(), "git.example.org");
        assert!(!format!("{h:?}").contains("s3cr3tT0k"));
        h.save().unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(!after.contains("s3cr3tT0k"), "a write leaves them out: {after}");
    }

    /// Bug this prevents: a saved name with credentials in it renamed to the name it reads as
    /// when another entry is already saved for that instance, so the two became one name: every
    /// lookup reached whichever came first, and a logout of it removed both. The entry is kept
    /// under its name as written, printed masked, and its one warning names both fixes: remove
    /// the credentials, or log the entry out, by the masked name the logout selects it by.
    #[test]
    fn a_name_with_credentials_is_kept_when_without_them_it_is_another_entry() {
        let dir = tempfile::tempdir().unwrap();
        let named = "https://me:s3cr3tT0k@Git.Example.org/";
        let path = dir.path().join(HOSTS_FILE);
        let text = format!(
            "active = \"{named}\"\n\n\
             [[hosts]]\nname = \"{named}\"\nurl = \"https://git.example.org\"\n\
             [[hosts.logins]]\nuser = \"me\"\n\n\
             [[hosts]]\nname = \"git.example.org\"\nurl = \"https://git.example.org\"\n\
             [[hosts.logins]]\nuser = \"you\"\n"
        );
        write_atomic(&path, &text, Some(0o600)).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let warnings = h.take_warnings();
        let said = format!("{warnings:?}{:?}{:?}", h.hosts(), h.known());
        assert!(!said.contains("s3cr3tT0k"), "{said}");
        let shown = "https://<redacted>@Git.Example.org/";
        match warnings.as_slice() {
            [ErrorKind::Warning { problem, fix }] => {
                assert!(problem.contains("'git.example.org'"), "{problem}");
                assert_eq!(
                    fix,
                    &WarningFix::RemoveCredentialsOrEntry {
                        masked: shown.to_owned(),
                        path: path.clone(),
                        logout: vec![format!("gea auth logout --host '{shown}' --login me")],
                    }
                );
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(),
            [named, "git.example.org"]
        );
        let env = super::super::MapEnv::new();
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), named, "active follows it");
        assert_eq!(h.lookup("git.example.org").unwrap().as_str(), "git.example.org");
        let key = h.lookup(shown).unwrap();
        assert_eq!(key.as_str(), named);
        assert!(h.remove_host(&key));
        assert_eq!(h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(), ["git.example.org"]);
    }

    /// Bug this prevents: two saved names with credentials in them that read as one host both
    /// renamed to it, so they became one name, and removing it removed both. Neither is renamed;
    /// each is warned about, masked. Printed alike, neither can be selected by what is printed,
    /// so the fix is removing the credentials from the file; the instance is refused when it is
    /// looked up, as any instance saved twice is.
    #[test]
    fn two_names_with_credentials_for_one_host_are_both_kept() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["https://a:t0kenAAAA1@h.example", "https://b:t0kenBBBB2@h.example"];
        let path = dir.path().join(HOSTS_FILE);
        let text: String = names
            .iter()
            .map(|n| format!("[[hosts]]\nname = \"{n}\"\nurl = \"https://h.example\"\n\n"))
            .collect();
        write_atomic(&path, &text, Some(0o600)).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let warnings = h.take_warnings();
        let said = format!("{warnings:?}{:?}", h.hosts());
        assert!(!said.contains("t0ken"), "{said}");
        let fix = WarningFix::RemoveCredentialsOrEntry {
            masked: "https://<redacted>@h.example".to_owned(),
            path: path.clone(),
            logout: Vec::new(),
        };
        let fixes: Vec<&WarningFix> = warnings
            .iter()
            .filter_map(|k| match k {
                ErrorKind::Warning { fix, .. } => Some(fix),
                _ => None,
            })
            .collect();
        assert_eq!(fixes, [&fix, &fix], "{warnings:?}");
        assert_eq!(h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(), names);
        let e = h.lookup("h.example").expect_err("saved twice").to_string();
        assert!(e.contains("hosts.toml has both") && !e.contains("t0ken"), "{e}");
    }

    /// Bug this prevents: removing a host removing every entry saved under its name, so a
    /// logout of one of two entries written with the same name took both, and their logins.
    #[test]
    fn removing_a_host_removes_one_entry() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = saved(dir.path(), &["dup.example", "dup.example", "other.example"], None);
        let mut h = Hosts::load_at(&path).unwrap();
        let key = h.lookup("dup.example").unwrap();
        assert!(h.remove_host(&key));
        assert_eq!(
            h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(),
            ["dup.example", "other.example"]
        );
    }

    /// Bug this prevents: a saved name with credentials in it that does not read as a host (so
    /// nothing can say where the credentials end) renamed to its masked form, a name no command
    /// can type and no credential is filed under, and warned about twice. It is kept as written,
    /// printed masked, and selected by that masked form; the one warning names the logouts that
    /// remove it.
    #[test]
    fn a_name_with_credentials_that_is_not_a_host_is_kept_and_printed_masked() {
        let dir = tempfile::tempdir().unwrap();
        let named = "https://u:Ab7k/Cd9Xy@h.example";
        let path = dir.path().join(HOSTS_FILE);
        let text = format!(
            "[[hosts]]\nname = \"{named}\"\nurl = \"https://h.example\"\n\
             [[hosts.logins]]\nuser = \"me\"\n"
        );
        write_atomic(&path, &text, Some(0o600)).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let warnings = h.take_warnings();
        let said = format!("{warnings:?}{:?}", h.hosts());
        assert!(!said.contains("Ab7k") && !said.contains("Cd9Xy"), "{said}");
        let shown = "https://<redacted>@h.example";
        match warnings.as_slice() {
            [ErrorKind::Warning { fix, .. }] => assert_eq!(
                fix,
                &WarningFix::LogOut(vec![format!("gea auth logout --host '{shown}' --login me")])
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(h.keys().iter().map(HostKey::as_str).collect::<Vec<_>>(), [named]);
        assert_eq!(h.known(), [shown]);
        let key = h.lookup(shown).unwrap();
        assert_eq!((key.as_str(), key.to_string().as_str()), (named, shown));
        assert!(h.remove_host(&key));
        assert!(h.hosts().is_empty());
    }

    /// Bug this prevents: `active` written under another spelling of a saved host (by hand, or
    /// by an older gea) compared as written, so `auth status` marked no host active and logging
    /// that host out left `active` naming a host that is gone. It names the saved host however it
    /// is spelled, is rewritten to its saved name by a login, a switch or a logout, and is never
    /// rewritten by a load.
    #[test]
    fn active_names_a_saved_host_however_it_is_spelled() {
        let dir = tempfile::tempdir().unwrap();
        let (path, text) =
            saved(dir.path(), &["0x7f.1:3000", "other.example"], Some("127.0.0.1:3000"));
        let mut h = Hosts::load_at(&path).unwrap();
        let env = super::super::MapEnv::new();
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "0x7f.1:3000");
        h.save_if_dirty().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "a load writes nothing");

        let key = h.lookup("0x7f.1:3000").unwrap();
        h.select_login(&key, "me").unwrap();
        h.save_if_dirty().unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with("active = \"0x7f.1:3000\""), "{after}");

        let (path, _) =
            saved(dir.path(), &["0x7f.1:3000", "other.example"], Some("127.0.0.1:3000"));
        let mut h = Hosts::load_at(&path).unwrap();
        assert!(h.remove_host(&key));
        assert_eq!(h.resolve_host(None, &env).unwrap().as_str(), "other.example");
        h.save_if_dirty().unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with("active = \"other.example\""), "{after}");
    }

    /// A new host is saved as the parser spells it; a login on a host already saved under an
    /// earlier spelling joins that entry rather than adding the instance a second time.
    #[test]
    fn a_new_host_is_saved_as_read_and_a_saved_one_is_joined() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = saved(dir.path(), &["0x7f.1"], None);
        let mut h = Hosts::load_at(&path).unwrap();
        assert_eq!(h.add_host("http://127.0.0.1/").unwrap().name.as_str(), "0x7f.1");
        assert_eq!(h.add_host("BÜCHER.example").unwrap().name.as_str(), "xn--bcher-kva.example");
        assert_eq!(h.keys().len(), 2);
    }

    #[test]
    fn removing_a_host_clears_active() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        let a = h.add_host("a.example").unwrap().name.clone();
        h.add_host("b.example").unwrap();
        h.set_active(&a).unwrap();
        assert!(h.remove_host(&a));
        // Never leave `active` pointing at a host that is gone.
        assert_ne!(h.active().unwrap(), Some(&a));
        assert!(h.active().unwrap().is_some());
    }

    /// Bug this prevents: a `user:password@` in a saved address printed wherever gea prints
    /// the address. It is dropped when the file is read.
    #[test]
    fn a_password_in_a_saved_address_is_dropped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        for (url, want) in [
            ("https://me:s3cret@h.example", "https://h.example"),
            ("https://me:s3cret@h.example:3000/gitea", "https://h.example:3000/gitea"),
            ("https://s3cret@h.example/", "https://h.example/"),
            ("https://me:p@ss@h.example/gitea", "https://h.example/gitea"),
        ] {
            std::fs::write(&path, format!("[[hosts]]\nname = \"h.example\"\nurl = \"{url}\"\n"))
                .unwrap();
            let hosts = Hosts::load_at(&path).unwrap();
            assert_eq!(hosts.hosts()[0].url, want, "{url}");
            assert!(!format!("{:?}", hosts.warnings()).contains("cannot read around"), "{url}");
        }
        // An `@` in a path is no userinfo, behind a port too: the address is left alone, and
        // nothing said.
        for url in
            ["https://h.example/gitea@2", "https://h.example:3000/gitea@2", "http://[::1]:3000/x@y"]
        {
            let toml = format!("[[hosts]]\nname = \"h.example\"\nurl = \"{url}\"\n");
            std::fs::write(&path, toml).unwrap();
            let hosts = Hosts::load_at(&path).unwrap();
            assert_eq!(hosts.hosts()[0].url, url);
            let said = format!("{:?}", hosts.warnings());
            assert!(!said.contains("cannot read around"), "{url}: {said}");
        }
        // One whose `@` cannot be read around is left as it is, never masked, and said: a
        // password of digits, which reads as a port, among them.
        for url in ["https://me:1234/abc@h.example", "https://me:99/x@[::1]/gitea"] {
            let toml = format!("[[hosts]]\nname = \"h.example\"\nurl = \"{url}\"\n");
            std::fs::write(&path, toml).unwrap();
            let hosts = Hosts::load_at(&path).unwrap();
            let said = format!("{:?}", hosts.warnings());
            assert!(said.contains("cannot read around"), "{url}: {said}");
            assert!(!said.contains("1234/abc") && !said.contains("99/x"), "{url}: {said}");
        }
        let url = "https://me:s3cr/et@h.example";
        std::fs::write(&path, format!("[[hosts]]\nname = \"h.example\"\nurl = \"{url}\"\n"))
            .unwrap();
        let hosts = Hosts::load_at(&path).unwrap();
        assert_eq!(hosts.hosts()[0].url, url);
        assert!(!hosts.hosts()[0].url.contains("<redacted>"));
        let said = format!("{:?}", hosts.warnings());
        assert!(said.contains("cannot read around") && !said.contains("s3cr"), "{said}");
    }

    /// Bug this prevents: `credential_store = "env"`, which an earlier version recorded after one
    /// run whose token came from the environment, hiding the stored credentials for good. Such
    /// an entry is ignored when the file is read, and the environment is never recorded.
    #[test]
    fn the_environment_is_never_a_hosts_recorded_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.toml");
        std::fs::write(
            &path,
            "[[hosts]]\nname = \"h.example\"\nurl = \"https://h.example\"\n\
             credential_store = \"env\"\n",
        )
        .unwrap();
        let mut hosts = Hosts::load_at(&path).unwrap();
        let key = HostKey::parse("h.example").unwrap();
        assert_eq!(hosts.cached_store(&key), None);
        hosts.set_cached_store(&key, CredentialStore::Env);
        assert_eq!(hosts.cached_store(&key), None);
        assert!(!hosts.is_dirty());
        hosts.set_cached_store(&key, CredentialStore::File);
        assert_eq!(hosts.cached_store(&key), Some(CredentialStore::File));
    }

    /// Bug this prevents: logging out one of two names saved for the one instance, while it was
    /// active, making whichever host came first in the file active, rather than the other name
    /// for the instance that was in use.
    #[test]
    fn removing_the_active_host_keeps_active_on_the_same_instance() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = saved(
            dir.path(),
            &["a.example", "bücher.example", "xn--bcher-kva.example"],
            Some("bücher.example"),
        );
        let mut h = Hosts::load_at(&path).unwrap();
        let gone = h.lookup("bücher.example").unwrap();
        assert!(h.remove_host(&gone));
        assert_eq!(h.active().unwrap().map(HostKey::as_str), Some("xn--bcher-kva.example"));
    }

    /// The shape 0.2.6 writes: no instance settings, nothing unknown.
    const V026: &str = r#"active = "git.example.org"

[[hosts]]
name = "git.example.org"
url = "https://git.example.org"
active_login = "perf3ct"
credential_store = "file"

[[hosts.logins]]
user = "perf3ct"
token = "abc"
scopes = ["read:repository"]
kind = "pat"
"#;

    fn save_text(h: &mut Hosts) -> String {
        h.save().unwrap();
        std::fs::read_to_string(h.path()).unwrap()
    }

    fn load_text(dir: &tempfile::TempDir, text: &str) -> Hosts {
        let path = dir.path().join(HOSTS_FILE);
        std::fs::write(&path, text).unwrap();
        Hosts::load_at(&path).unwrap()
    }

    /// Bug this prevents: a second save in one run (`auth login` saves twice) undoing what the
    /// first one merged from another gea's save: the second saw the file as the first had
    /// written it, and wrote back this run's view, without the other's change.
    #[test]
    fn a_second_save_keeps_what_the_first_merged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        h.add_host("https://a.example").unwrap();
        h.save().unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        // Another gea saves a host meanwhile.
        let mut other = Hosts::load_at(&path).unwrap();
        other.add_host("https://b.example").unwrap();
        other.save().unwrap();
        let a = HostKey::parse("a.example").unwrap();
        h.instance_set(&a, InstanceKey::SshHost, "one", dir.path()).unwrap();
        h.save().unwrap();
        h.instance_set(&a, InstanceKey::Insecure, "true", dir.path()).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("b.example"), "{saved}");
        assert!(
            saved.contains("ssh_host = \"one\"") && saved.contains("insecure = true"),
            "{saved}"
        );
        // And what it read again is what the file holds.
        assert!(h.get(&HostKey::parse("b.example").unwrap()).is_some());
    }

    /// Bug this prevents: a login made while another gea logged the whole host out bringing
    /// back the host's other logins, which that logout removed. Only this run's login returns.
    #[test]
    fn a_login_made_while_its_host_was_logged_out_brings_back_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        h.add_host("https://a.example").unwrap();
        let a = HostKey::parse("a.example").unwrap();
        h.add_login(&a, "ada", Some("old".into()), vec![], None).unwrap();
        h.add_login(&a, "bob", Some("bob-token".into()), vec![], None).unwrap();
        h.save().unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        // Another gea logs the host out entirely.
        std::fs::write(&path, "").unwrap();
        h.set_active(&a).unwrap();
        h.logged_in(&a, "ada");
        h.add_login(&a, "ada", Some("new".into()), vec![], None).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("a.example") && saved.contains("new"), "{saved}");
        assert!(!saved.contains("bob"), "a removed login came back:\n{saved}");
        // The host it is active on is active again: a login racing a logout leaves one.
        assert!(saved.contains("active = \"a.example\""), "{saved}");
    }

    /// A login made while another gea saved something else under the same login (a web
    /// session) is merged key by key against the file as read: what this run changed (the new
    /// token) is written, and what only the other changed stays. Replacing the entry whole, as an
    /// earlier rule did, wrote a web sign-in's stale copy over a token refreshed meanwhile.
    #[test]
    fn a_login_merges_with_what_another_gea_saved_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        h.add_host("https://a.example").unwrap();
        let a = HostKey::parse("a.example").unwrap();
        h.add_login(&a, "ada", Some("old".into()), vec![], None).unwrap();
        h.save().unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        // Another gea saves a web session under the same login meanwhile.
        let text = std::fs::read_to_string(&path).unwrap();
        let text =
            text.replace("token = \"old\"", "token = \"old\"\nweb_session = \"stale-session\"");
        std::fs::write(
            &path,
            format!("{text}\n[[hosts]]\nname = \"b.example\"\nurl = \"https://b.example\"\n"),
        )
        .unwrap();
        h.logged_in(&a, "ada");
        h.add_login(&a, "ada", Some("new".into()), vec![], None).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("token = \"new\"") && saved.contains("b.example"), "{saved}");
        assert!(saved.contains("web_session = \"stale-session\""), "{saved}");
    }

    /// Bug this prevents: a change to a host another gea removed meanwhile dropped without a
    /// word, so the command said it was done. The save still leaves the host removed, and says
    /// the change was not saved, through the note the binary prints.
    #[test]
    fn a_change_to_a_host_removed_meanwhile_is_said_not_saved() {
        static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        super::super::on_save_note(|line| SAID.lock().unwrap().push(line.to_owned()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        h.add_host("https://a.example").unwrap();
        h.add_host("https://b.example").unwrap();
        h.save().unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        // Another gea removes b.
        let mut other = Hosts::load_at(&path).unwrap();
        other.remove_host(&HostKey::parse("b.example").unwrap());
        other.save().unwrap();
        let b = HostKey::parse("b.example").unwrap();
        h.instance_set(&b, InstanceKey::SshHost, "forge", dir.path()).unwrap();
        h.save().unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("b.example"));
        let said = SAID.lock().unwrap().clone();
        assert!(
            said.iter().any(|l| l.contains("b.example") && l.contains("not saved")),
            "{said:?}"
        );
    }

    /// Bug this prevents: a host saved with credentials in its name or address (which a load
    /// reads without them) taken for removed by a merged save, which read the file as it was on
    /// disk: this run's change to it dropped, with a warning that it was. The file is read the
    /// same way both times.
    #[test]
    fn a_merged_save_reads_the_file_as_a_load_does() {
        static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        super::super::on_save_note(|line| SAID.lock().unwrap().push(line.to_owned()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let text =
            "[[hosts]]\nname = \"https://me:pw@a.example\"\nurl = \"https://me:pw@a.example\"\n";
        std::fs::write(&path, text).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        // Another gea saves another host meanwhile, the file otherwise as it was.
        std::fs::write(
            &path,
            format!("{text}\n[[hosts]]\nname = \"b.example\"\nurl = \"https://b.example\"\n"),
        )
        .unwrap();
        let a = HostKey::parse("a.example").unwrap();
        h.instance_set(&a, InstanceKey::SshHost, "forge", dir.path()).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("ssh_host = \"forge\"") && saved.contains("b.example"), "{saved}");
        let said = SAID.lock().unwrap().clone();
        assert!(said.is_empty(), "{said:?}");
    }

    /// Bug this prevents: two gea saving at once each keeping its own rule, and the merge of the
    /// two breaking it: two entries moved to one address, or one `ssh_host` set for two
    /// instances. The merged file is checked before it is written; a broken one is refused,
    /// naming both entries, and the file is left as it was.
    #[test]
    fn a_merge_that_breaks_a_rule_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let start = "[[hosts]]\nname = \"a.example\"\nurl = \"http://a.example\"\n\n\
                     [[hosts]]\nname = \"b.example\"\nurl = \"https://b.example\"\n";
        // Two at one address: this run moves a to https, another moved b there meanwhile.
        std::fs::write(&path, start).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let theirs = start.replace("url = \"https://b.example\"", "url = \"https://a.example\"");
        std::fs::write(&path, &theirs).unwrap();
        h.move_to_https("https://a.example").unwrap();
        let e = h.save().unwrap_err().to_string();
        assert!(e.contains("a.example") && e.contains("b.example"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
        // One alias on two: this run sets a's, another set b's to the same meanwhile.
        std::fs::write(&path, start).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let theirs = start.replace(
            "url = \"https://b.example\"",
            "url = \"https://b.example\"\nssh_host = \"forge\"",
        );
        std::fs::write(&path, &theirs).unwrap();
        let a = HostKey::parse("a.example").unwrap();
        h.instance_set(&a, InstanceKey::SshHost, "forge", dir.path()).unwrap();
        let e = h.save().unwrap_err().to_string();
        assert!(e.contains("a.example") && e.contains("b.example") && e.contains("forge"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
    }

    /// Bug this prevents: a save refused after the merge (the two runs' changes breaking a rule
    /// together) still saying what it "kept" or "did not save", about a file it never wrote.
    /// What a save says, it says once the file is written.
    #[test]
    fn a_refused_merge_says_nothing_about_what_it_would_have_written() {
        static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        super::super::on_save_note(|line| SAID.lock().unwrap().push(line.to_owned()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let start = "[[hosts]]\nname = \"a.example\"\nurl = \"http://a.example\"\n\n\
                     [[hosts]]\nname = \"b.example\"\nurl = \"https://b.example\"\n\n\
                     [[hosts]]\nname = \"c.example\"\nurl = \"https://c.example\"\n";
        std::fs::write(&path, start).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        // Another gea removes c and moves b to a's https address meanwhile.
        let theirs = "[[hosts]]\nname = \"a.example\"\nurl = \"http://a.example\"\n\n\
                      [[hosts]]\nname = \"b.example\"\nurl = \"https://a.example\"\n";
        std::fs::write(&path, theirs).unwrap();
        let c = HostKey::parse("c.example").unwrap();
        h.instance_set(&c, InstanceKey::SshHost, "forge", dir.path()).unwrap();
        h.move_to_https("https://a.example").unwrap();
        assert!(h.save().is_err(), "two at one address");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
        let said = SAID.lock().unwrap().clone();
        assert!(said.is_empty(), "{said:?}");
    }

    /// Bug this prevents: the plain-http refusal for a host saved with credentials gea cannot
    /// read around (a `/` in the password) suggesting `auth login --host 'https://<redacted>@…'`,
    /// a command that names no host when pasted. The suggestion leaves the credentials out.
    #[test]
    fn the_plain_http_remedy_names_no_redacted_address() {
        let dir = tempfile::tempdir().unwrap();
        let h =
            load_text(&dir, "[[hosts]]\nname = \"git.lan\"\nurl = \"http://me:s3/cr3t@git.lan\"\n");
        let e = h.resolve("https://git.lan").map(|_| ()).expect_err("saved over http").to_string();
        assert!(e.contains("gea auth login --host https://git.lan"), "{e}");
        assert!(!e.contains("s3/cr3t"), "{e}");
    }

    /// Bug this prevents: `auth switch b` racing `auth logout --host b` in another gea, the merge
    /// keeping this run's `active = b` with `b` gone, so every later command failed on a file
    /// naming a host it does not have. The host the other gea left active stays, and it is said.
    #[test]
    fn a_merge_never_leaves_active_naming_a_host_that_is_gone() {
        static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        super::super::on_save_note(|line| SAID.lock().unwrap().push(line.to_owned()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let mut h = Hosts::empty_at(&path);
        h.add_host("https://a.example").unwrap();
        h.add_host("https://b.example").unwrap();
        let (a, b) = (HostKey::parse("a.example").unwrap(), HostKey::parse("b.example").unwrap());
        h.set_active(&a).unwrap();
        h.save().unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let mut other = Hosts::load_at(&path).unwrap();
        other.remove_host(&b);
        other.save().unwrap();
        h.set_active(&b).unwrap();
        h.save().unwrap();
        let saved = Hosts::load_at(&path).unwrap();
        assert_eq!(saved.active().unwrap(), Some(&a));
        let said = SAID.lock().unwrap().join("\n");
        assert!(said.contains("b.example") && said.contains("a.example"), "{said}");
        // Bug this prevents: where the other gea left no active host it saves, the first host
        // in the file made active, one nobody chose. None is, and it is said.
        SAID.lock().unwrap().clear();
        let mut h = Hosts::load_at(&path).unwrap();
        let c = HostKey::parse("c.example").unwrap();
        h.add_host("https://c.example").unwrap();
        h.save().unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        std::fs::write(&path, "[[hosts]]\nname = \"a.example\"\nurl = \"https://a.example\"\n")
            .unwrap();
        h.set_active(&c).unwrap();
        h.save().unwrap();
        let saved = Hosts::load_at(&path).unwrap();
        assert_eq!(saved.active().unwrap(), None, "{:?}", std::fs::read_to_string(&path));
        let said = SAID.lock().unwrap().join("\n");
        assert!(said.contains("no host is active"), "{said}");
    }

    /// Bug this prevents: `auth switch --login bob` racing `auth logout --login bob` in another
    /// gea, the merge keeping this run's `active_login = "bob"` with bob gone, so the host named
    /// a login it does not have. The login the other gea left active stays, and it is said.
    #[test]
    fn a_merge_never_leaves_active_login_naming_a_login_that_is_gone() {
        static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        super::super::on_save_note(|line| SAID.lock().unwrap().push(line.to_owned()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let start = "[[hosts]]\nname = \"h.example\"\nurl = \"https://h.example\"\n\
                     active_login = \"me\"\n\n[[hosts.logins]]\nuser = \"me\"\n\n\
                     [[hosts.logins]]\nuser = \"bob\"\n";
        std::fs::write(&path, start).unwrap();
        let key = HostKey::parse("h.example").unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let mut other = Hosts::load_at(&path).unwrap();
        other.remove_login(&key, "bob").unwrap();
        other.save().unwrap();
        h.select_login(&key, "bob").unwrap();
        h.save().unwrap();
        let saved = Hosts::load_at(&path).unwrap();
        assert_eq!(saved.get(&key).unwrap().active_login.as_deref(), Some("me"));
        let said = SAID.lock().unwrap().join("\n");
        assert!(said.contains("bob") && said.contains("me"), "{said}");
    }

    /// Bug this prevents: a file that already broke a rule (one alias on two instances, two
    /// entries at one address, each warned about or refused on its own) refusing every save
    /// made while another gea saved too, forever. Only what the merge itself brings is refused.
    #[test]
    fn a_merge_refuses_only_what_it_brings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        for start in [
            "[[hosts]]\nname = \"a.example\"\nurl = \"https://a.example\"\nssh_host = \"forge\"\n\n\
             [[hosts]]\nname = \"b.example\"\nurl = \"https://b.example\"\nssh_host = \"forge\"\n",
            "[[hosts]]\nname = \"git.lan\"\nurl = \"https://git.lan\"\n\n\
             [[hosts]]\nname = \"box\"\nurl = \"https://git.lan\"\n",
        ] {
            std::fs::write(&path, start).unwrap();
            let mut h = Hosts::load_at(&path).unwrap();
            // Another gea adds a host meanwhile; this run adds another.
            std::fs::write(
                &path,
                format!("{start}\n[[hosts]]\nname = \"c.example\"\nurl = \"https://c.example\"\n"),
            )
            .unwrap();
            h.add_host("https://d.example").unwrap();
            h.save().unwrap_or_else(|e| panic!("{e}\n{start}"));
            let saved = std::fs::read_to_string(&path).unwrap();
            assert!(saved.contains("c.example") && saved.contains("d.example"), "{saved}");
        }
    }

    /// Bug this prevents: a `hosts.toml` another program left unreadable meanwhile overwritten
    /// by a save, losing whatever it held. The save is refused, naming why the file does not
    /// read, and the file is left as it is.
    #[test]
    fn a_save_leaves_a_file_that_no_longer_reads_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        std::fs::write(&path, "[[hosts]]\nname = \"a.example\"\nurl = \"https://a.example\"\n")
            .unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let broken = "[[hosts]\nname = \"a.example\"\n";
        std::fs::write(&path, broken).unwrap();
        h.add_host("https://b.example").unwrap();
        let e = h.save().expect_err("the file does not read").to_string();
        assert!(e.contains(&path.display().to_string()) && e.contains("not valid TOML"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
    }

    /// Bug this prevents: a login's save refused for an alias another gea set meanwhile, leaving
    /// the credential it just made on the server saved nowhere. One alias on two instances is a
    /// state every lookup already refuses (an SSH remote through it names neither, and a load
    /// warns), so a login's save goes through and says how to keep it on one. Two entries at one
    /// address are not refused by a lookup (each is found by its own name), so that merge is
    /// still refused, login or not.
    #[test]
    fn a_logins_save_goes_through_an_alias_another_gea_set_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        let start = "[[hosts]]\nname = \"a.example\"\nurl = \"https://a.example\"\n\
                     ssh_host = \"forge\"\n\n\
                     [[hosts]]\nname = \"b.example\"\nurl = \"https://b.example\"\n";
        std::fs::write(&path, start).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let theirs = start.replace(
            "url = \"https://b.example\"",
            "url = \"https://b.example\"\nssh_host = \"forge\"",
        );
        std::fs::write(&path, &theirs).unwrap();
        let a = HostKey::parse("a.example").unwrap();
        h.add_login(&a, "ada", None, Vec::new(), None).unwrap();
        h.logged_in(&a, "ada");
        h.save().expect("a login's save goes through");
        let saved = Hosts::load_at(&path).unwrap();
        assert!(saved.get(&a).unwrap().login("ada").is_some(), "the login is saved");
        // What the save says afterwards, through the note the binary prints.
        let said = saved.keeps_its_rules(&[], true).unwrap().join("\n");
        assert!(
            said.contains("forge") && said.contains("a.example") && said.contains("b.example"),
            "{said}"
        );
        assert!(said.contains("gea config unset ssh_host --host"), "{said}");
        // Any other save is still refused.
        assert!(saved.keeps_its_rules(&[], false).is_err());

        // Two at one address: each found by its own name, neither refused, so still refused.
        let both = "[[hosts]]\nname = \"git.lan\"\nurl = \"https://git.lan\"\n\n\
                    [[hosts]]\nname = \"box\"\nurl = \"https://git.lan\"\n";
        let read = Hosts::read(&path, Some(both.to_owned())).unwrap();
        assert_eq!(read.find("git.lan").unwrap().unwrap().name.as_str(), "git.lan");
        let start = "[[hosts]]\nname = \"a.example\"\nurl = \"http://a.example\"\n\n\
                     [[hosts]]\nname = \"b.example\"\nurl = \"https://b.example\"\n";
        std::fs::write(&path, start).unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let theirs = start.replace("url = \"https://b.example\"", "url = \"https://a.example\"");
        std::fs::write(&path, &theirs).unwrap();
        h.move_to_https("https://a.example").unwrap();
        h.add_login(&a, "ada", None, Vec::new(), None).unwrap();
        h.logged_in(&a, "ada");
        assert!(h.save().is_err(), "two at one address stays refused");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), theirs);
    }

    /// Bug this prevents: one `ssh_host` alias set for two instances, so an SSH remote through
    /// it silently went to whichever was saved first. Setting it on a second instance is
    /// refused, naming the first; a file that already has it so is warned about on load.
    #[test]
    fn one_ssh_host_names_one_instance() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("https://a.example").unwrap();
        h.add_host("https://b.example").unwrap();
        let (a, b) = (HostKey::parse("a.example").unwrap(), HostKey::parse("b.example").unwrap());
        h.instance_set(&a, InstanceKey::SshHost, "work-forge", dir.path()).unwrap();
        let e = h.instance_set(&b, InstanceKey::SshHost, "Work-Forge", dir.path()).unwrap_err();
        assert!(e.to_string().contains("a.example"), "{e}");
        assert!(h.get(&b).unwrap().settings.ssh_host.is_none());
        // Setting it again on the one it is set for is no duplicate.
        h.instance_set(&a, InstanceKey::SshHost, "work-forge", dir.path()).unwrap();
        // A port-less alias matches a remote on any port of its host, so one with a port
        // overlaps it; two ports of one host do not overlap.
        let e = h.instance_set(&b, InstanceKey::SshHost, "work-forge:2222", dir.path());
        assert!(e.unwrap_err().to_string().contains("a.example"));
        h.instance_set(&a, InstanceKey::SshHost, "work-forge:22", dir.path()).unwrap();
        // Another saved instance's hostname is that one's, and no alias for this one…
        let e = h.instance_set(&a, InstanceKey::SshHost, "b.example", dir.path()).unwrap_err();
        assert!(e.to_string().contains("b.example"), "{e}");
        // …unless the two share it (two ports, a root and a path): then the alias says which.
        h.add_host("https://a.example:8443").unwrap();
        let a2 = HostKey::parse("a.example:8443").unwrap();
        h.instance_set(&a2, InstanceKey::SshHost, "a.example", dir.path()).unwrap();
        h.instance_set(&b, InstanceKey::SshHost, "work-forge:2222", dir.path()).unwrap();

        let text = "[[hosts]]\nname = \"a.example\"\nurl = \"https://a.example\"\n\
                    ssh_host = \"work-forge\"\n\n[[hosts]]\nname = \"b.example\"\n\
                    url = \"https://b.example\"\nssh_host = \"work-forge:2222\"\n";
        let loaded = load_text(&dir, text);
        let said: Vec<String> = loaded.warnings().iter().map(|w| format!("{w:?}")).collect();
        assert!(
            said.iter().any(|w| w.contains("work-forge") && w.contains("b.example")),
            "{said:?}"
        );
    }

    /// Bug this prevents: the new instance-settings fields changing how an existing file
    /// round-trips, so the first save after an upgrade rewrites every user's hosts.toml.
    #[test]
    fn a_0_2_6_hosts_file_loads_and_saves_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = load_text(&dir, V026);
        assert_eq!(save_text(&mut h), V026);
    }

    #[test]
    fn instance_settings_round_trip_with_logins_last() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = load_text(&dir, V026);
        let key = HostKey::parse("git.example.org").unwrap();
        let entry = h.get_mut(&key).unwrap();
        entry.settings.ca_file =
            Some(PemPath::resolve(Path::new("hosts.toml"), dir.path()).unwrap());
        entry.settings.insecure = super::super::Insecure::SkipVerification;
        entry.settings.headers.set("X-A: $VAR_A".parse().unwrap());
        let text = save_text(&mut h);
        let ca = text.find("ca_file").unwrap();
        let headers = text.find("headers").unwrap();
        let logins = text.find("[[hosts.logins]]").unwrap();
        assert!(ca < headers && headers < logins, "{text}");
        let reread = Hosts::load_at(h.path()).unwrap();
        assert_eq!(reread.get(&key).unwrap().settings, h.get(&key).unwrap().settings);
        assert_eq!(reread.get(&key).unwrap().logins.len(), 1);
    }

    /// Bug this prevents: a newer gea's settings vanishing the first time an older one saves.
    #[test]
    fn an_unknown_host_key_and_login_key_survive_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let text = V026
            .replace(
                "credential_store = \"file\"\n",
                "credential_store = \"file\"\nfuture_host = 7\n",
            )
            .replace("kind = \"pat\"\n", "kind = \"pat\"\nfuture_login = \"x\"\n");
        let mut h = load_text(&dir, &text);
        let key = HostKey::parse("git.example.org").unwrap();
        let unknown: Vec<&str> = h.get(&key).unwrap().unknown_keys().collect();
        assert_eq!(unknown, ["future_host", "future_login"]);
        h.set_active(&key).unwrap();
        let saved = save_text(&mut h);
        assert!(saved.contains("future_host = 7"), "{saved}");
        assert!(saved.contains("future_login = \"x\""), "{saved}");
    }

    /// Bug this prevents: a newer gea's keys at the top of `hosts.toml` vanishing the first time
    /// this one saves: a host's and a login's were kept already.
    #[test]
    fn an_unknown_top_level_key_survives_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = load_text(&dir, &format!("future_top = \"kept\"\n{V026}"));
        let key = HostKey::parse("git.example.org").unwrap();
        h.set_active(&key).unwrap();
        let saved = save_text(&mut h);
        assert!(saved.contains("future_top = \"kept\""), "{saved}");
        let reread = Hosts::load_at(h.path()).unwrap();
        assert!(reread.get(&key).is_some());
    }

    /// Bug this prevents: `auth login` against a known host wiping the CA it was told to trust.
    #[test]
    fn add_host_keeps_existing_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        h.add_host("https://git.example.org")
            .unwrap()
            .settings
            .headers
            .set("X-A: 1".parse().unwrap());
        let again = h.add_host("git.example.org").unwrap();
        assert!(!again.settings.headers.is_empty());
    }

    /// Bug this prevents: a saved http entry moved to https by naming it over https (`auth
    /// login --host https://NAME`, `config set --host https://NAME`) onto an address another
    /// entry is saved at, one instance saved twice under two names.
    #[test]
    fn an_entry_is_not_moved_onto_another_entrys_address() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HOSTS_FILE);
        std::fs::write(
            &path,
            "[[hosts]]\nname = \"git.lan\"\nurl = \"http://git.lan\"\n\n\
             [[hosts]]\nname = \"box\"\nurl = \"https://git.lan:443\"\n",
        )
        .unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let e = h.add_host("https://git.lan").map(|_| ()).expect_err("box is there");
        assert!(e.to_string().contains("box"), "{e}");
        let e = h.move_to_https("https://git.lan").expect_err("box is there");
        assert!(e.to_string().contains("box"), "{e}");
        let git_lan = HostKey::parse("git.lan").unwrap();
        assert_eq!(h.get(&git_lan).unwrap().url, "http://git.lan", "nothing moved");
        // Bug this prevents: an entry already saved over https refused when named over https,
        // where there is nothing to move.
        std::fs::write(
            &path,
            "[[hosts]]\nname = \"git.lan\"\nurl = \"https://git.lan\"\n\n\
             [[hosts]]\nname = \"box\"\nurl = \"https://git.lan:443\"\n",
        )
        .unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        h.add_host("https://box").expect("box is saved over https already");
        h.add_host("https://git.lan").expect("git.lan is saved over https already");
        // Bug this prevents: the refusal printing the password a saved address carries.
        std::fs::write(
            &path,
            "[[hosts]]\nname = \"git.lan\"\nurl = \"http://me:s3cr3tPw@git.lan\"\n\n\
             [[hosts]]\nname = \"box\"\nurl = \"https://git.lan\"\n",
        )
        .unwrap();
        let mut h = Hosts::load_at(&path).unwrap();
        let git_lan = HostKey::parse("git.lan").unwrap();
        let e = h
            .refuse_a_move_onto_another(&git_lan, "https://me:s3cr3tPw@git.lan")
            .expect_err("box is there");
        assert!(!e.to_string().contains("s3cr3tPw"), "{e}");
        let _ = h.move_to_https("https://git.lan");
    }

    fn tls_fixtures() -> &'static Path {
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls"))
    }

    fn one_host(dir: &tempfile::TempDir) -> (Hosts, HostKey) {
        let mut h = Hosts::empty_at(&dir.path().join(HOSTS_FILE));
        let key = h.add_host("git.example.org").unwrap().name.clone();
        (h, key)
    }

    #[test]
    fn set_ca_file_stores_an_absolute_path() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        h.instance_set(&key, InstanceKey::CaFile, "ca.pem", tls_fixtures()).unwrap();
        let shown = h.instance_get(&key, InstanceKey::CaFile).unwrap();
        assert_eq!(Path::new(&shown), tls_fixtures().join("ca.pem"));
        assert!(Path::new(&shown).is_absolute());
    }

    #[test]
    fn a_non_pem_ca_file_is_refused_at_set_time() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        std::fs::write(dir.path().join("junk.pem"), "not a certificate").unwrap();
        let e = h.instance_set(&key, InstanceKey::CaFile, "junk.pem", dir.path()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("ca_file"), "{e}");
        let e = h.instance_set(&key, InstanceKey::CaFile, "missing.pem", dir.path()).unwrap_err();
        assert!(e.to_string().contains("missing.pem"), "{e}");
        assert_eq!(h.instance_get(&key, InstanceKey::CaFile), None);
    }

    #[test]
    fn client_key_without_client_cert_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        let e =
            h.instance_set(&key, InstanceKey::ClientKey, "client.key", tls_fixtures()).unwrap_err();
        assert!(e.to_string().contains("client_cert"), "{e}");
    }

    /// Bug this prevents: `config set client_cert NEW` checked against the old certificate's
    /// saved `client_key`, so switching to another pair was refused as a mismatch; and the old
    /// key left beside a new certificate it does not belong to.
    #[test]
    fn setting_client_cert_clears_the_old_client_key_and_checks_the_new_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        h.instance_set(&key, InstanceKey::ClientCert, "client.pem", tls_fixtures()).unwrap();
        h.instance_set(&key, InstanceKey::ClientKey, "client.key", tls_fixtures()).unwrap();
        // Another certificate alone: the old key goes, and the new key is set after it.
        let cleared =
            h.instance_set(&key, InstanceKey::ClientCert, "server.pem", tls_fixtures()).unwrap();
        assert_eq!(cleared, [InstanceKey::ClientKey]);
        assert_eq!(h.instance_get(&key, InstanceKey::ClientKey), None);
        h.instance_set(&key, InstanceKey::ClientKey, "server.key", tls_fixtures()).unwrap();
        // A certificate with its key in the same file: checked as that pair, the saved key
        // (server.key, which does not fit it) cleared rather than tried against it.
        let both = dir.path().join("both.pem");
        let read = |f: &str| std::fs::read_to_string(tls_fixtures().join(f)).unwrap();
        std::fs::write(&both, read("client.pem") + &read("client.key")).unwrap();
        let cleared =
            h.instance_set(&key, InstanceKey::ClientCert, "both.pem", dir.path()).unwrap();
        assert_eq!(cleared, [InstanceKey::ClientKey]);
        // Nothing to clear: nothing said.
        let cleared =
            h.instance_set(&key, InstanceKey::ClientCert, "client.pem", tls_fixtures()).unwrap();
        assert!(cleared.is_empty());
        // The certificate already stored, named again: its key still belongs to it, and stays.
        h.instance_set(&key, InstanceKey::ClientKey, "client.key", tls_fixtures()).unwrap();
        let cleared =
            h.instance_set(&key, InstanceKey::ClientCert, "client.pem", tls_fixtures()).unwrap();
        assert!(cleared.is_empty());
        assert!(h.instance_get(&key, InstanceKey::ClientKey).is_some());
    }

    /// Bug this prevents: a certificate renewed in place (the same path, a new key elsewhere)
    /// refused by `config set client_cert`, checked against the old key it no longer fits.
    /// The old key is cleared and the certificate checked alone, as for a new path.
    #[test]
    fn a_certificate_renewed_in_place_clears_the_key_it_no_longer_fits() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        let copy = |from: &str, to: &str| {
            std::fs::copy(tls_fixtures().join(from), dir.path().join(to)).unwrap();
        };
        copy("client.pem", "me.pem");
        copy("client.key", "old.key");
        h.instance_set(&key, InstanceKey::ClientCert, "me.pem", dir.path()).unwrap();
        h.instance_set(&key, InstanceKey::ClientKey, "old.key", dir.path()).unwrap();
        // Renewed: the same file now holds another certificate, whose key is elsewhere.
        copy("server.pem", "me.pem");
        copy("server.key", "new.key");
        let cleared = h.instance_set(&key, InstanceKey::ClientCert, "me.pem", dir.path()).unwrap();
        assert_eq!(cleared, [InstanceKey::ClientKey]);
        h.instance_set(&key, InstanceKey::ClientKey, "new.key", dir.path()).unwrap();
        // Both set at once, as a pair: checked together, whatever key was stored.
        copy("client.pem", "me.pem");
        copy("client.key", "newer.key");
        h.instance_set_identity(&key, "me.pem", "newer.key", dir.path()).unwrap();
        let stored = h.instance_get(&key, InstanceKey::ClientKey).unwrap();
        assert!(stored.ends_with("newer.key"), "{stored}");
        // A pair that does not fit is refused, and nothing changes.
        let e = h.instance_set_identity(&key, "me.pem", "new.key", dir.path());
        assert!(e.is_err());
        assert!(h.instance_get(&key, InstanceKey::ClientKey).unwrap().ends_with("newer.key"));
    }

    /// Bug this prevents: a certificate and key given the wrong way round stored as a pair
    /// (both files parse as one PEM identity whichever is first), and a bad certificate
    /// reported against the key.
    #[test]
    fn a_pair_is_refused_with_the_files_swapped_and_each_is_blamed_for_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        let swapped = h.instance_set_identity(&key, "client.key", "client.pem", tls_fixtures());
        let e = swapped.unwrap_err().to_string();
        assert!(e.contains("client.key") && e.contains("client_cert"), "{e}");
        assert_eq!(h.instance_get(&key, InstanceKey::ClientCert), None);
        // A certificate that is no certificate is the certificate's fault, not the key's.
        std::fs::write(dir.path().join("junk.pem"), "not a certificate").unwrap();
        let junk = dir.path().join("junk.pem");
        let key_file = tls_fixtures().join("client.key");
        let e = h
            .instance_set_identity(
                &key,
                junk.to_str().unwrap(),
                key_file.to_str().unwrap(),
                dir.path(),
            )
            .unwrap_err()
            .to_string();
        assert!(e.contains("client_cert") && !e.contains("for client_key"), "{e}");
        // A key file that holds no key is the key's.
        let e = h
            .instance_set_identity(&key, "client.pem", "ca.pem", tls_fixtures())
            .unwrap_err()
            .to_string();
        assert!(e.contains("client_key"), "{e}");
    }

    /// Bug this prevents: the stored key cleared because it could not be read (permissions, a
    /// file gone, an encrypted key), when only a key that no longer fits the renewed
    /// certificate is the old certificate's. Anything else is refused, and the key kept.
    #[test]
    fn a_stored_key_that_cannot_be_read_is_kept_and_the_certificate_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        let copy = |from: &str, to: &str| {
            std::fs::copy(tls_fixtures().join(from), dir.path().join(to)).unwrap();
        };
        copy("client.pem", "me.pem");
        copy("client.key", "me.key");
        h.instance_set(&key, InstanceKey::ClientCert, "me.pem", dir.path()).unwrap();
        h.instance_set(&key, InstanceKey::ClientKey, "me.key", dir.path()).unwrap();
        std::fs::remove_file(dir.path().join("me.key")).unwrap();
        let e = h.instance_set(&key, InstanceKey::ClientCert, "me.pem", dir.path());
        assert!(e.is_err(), "an unreadable key is not a mismatch");
        assert!(h.instance_get(&key, InstanceKey::ClientKey).is_some(), "the key is kept");
    }

    #[test]
    fn unsetting_client_cert_clears_client_key() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        h.instance_set(&key, InstanceKey::ClientCert, "client.pem", tls_fixtures()).unwrap();
        h.instance_set(&key, InstanceKey::ClientKey, "client.key", tls_fixtures()).unwrap();
        // A key that does not belong with the certificate is refused.
        let e = h.instance_set(&key, InstanceKey::ClientKey, "server.key", tls_fixtures());
        assert!(e.is_err(), "a mismatched pair must not be stored");
        assert_eq!(
            h.instance_unset(&key, InstanceKey::ClientCert).unwrap(),
            [InstanceKey::ClientCert, InstanceKey::ClientKey]
        );
        assert!(h.instance_unset(&key, InstanceKey::ClientKey).unwrap().is_empty());
    }

    #[test]
    fn headers_are_set_and_removed_one_at_a_time_and_print_masked() {
        let dir = tempfile::tempdir().unwrap();
        let (mut h, key) = one_host(&dir);
        h.instance_set(&key, InstanceKey::Headers, "X-A: secret", dir.path()).unwrap();
        h.instance_set(&key, InstanceKey::Headers, "X-B: $B_VAR", dir.path()).unwrap();
        assert_eq!(h.instance_get(&key, InstanceKey::Headers).unwrap(), "x-a: <set>\nx-b: $B_VAR");
        h.instance_set(&key, InstanceKey::Headers, "X-A:", dir.path()).unwrap();
        assert_eq!(h.instance_get(&key, InstanceKey::Headers).unwrap(), "x-b: $B_VAR");
        let e = h.instance_set(&key, InstanceKey::Headers, "Authorization: x", dir.path());
        assert!(e.is_err());
    }

    /// Bug this prevents: any save (a login to another host, `auth switch`) deleting a
    /// hand-edited setting gea could not read, and a top-level key a newer gea writes, though
    /// neither was the command's to change. They stay as written, and are only ignored; setting
    /// one again replaces it.
    #[test]
    fn what_gea_cannot_read_stays_in_the_file_through_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let text = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\ninsecure = \"yes\"\nca_file = 7\nssh_host = 2222\n\n\
             [hosts.headers]\nx-ok = \"1\"\nx-bad = 2\n",
        );
        let text = format!("future_setting = 1\n{text}");
        let mut h = load_text(&dir, &text);
        h.add_host("https://other.example").unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(dir.path().join(HOSTS_FILE)).unwrap();
        for kept in [
            "future_setting = 1",
            "insecure = \"yes\"",
            "ca_file = 7",
            "ssh_host = 2222",
            "x-bad = 2",
            "x-ok = \"1\"",
            "other.example",
        ] {
            assert!(saved.contains(kept), "{kept} lost:\n{saved}");
        }
        // Still ignored, and said, when read again.
        let again = load_text(&dir, &saved);
        let key = HostKey::parse("git.example.org").unwrap();
        assert!(again.get(&key).unwrap().settings.insecure.is_verify());
        assert!(!again.warnings().is_empty());
        // Set again, the readable value replaces the one held.
        let mut h = again;
        h.instance_set(&key, InstanceKey::SshHost, "work-forge", dir.path()).unwrap();
        h.instance_unset(&key, InstanceKey::CaFile).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(dir.path().join(HOSTS_FILE)).unwrap();
        assert!(saved.contains("ssh_host = \"work-forge\"") && !saved.contains("2222"), "{saved}");
        assert!(!saved.contains("ca_file"), "{saved}");
        assert!(saved.contains("insecure = \"yes\""), "{saved}");
    }

    /// Bug this prevents: a client key gea could not read, kept in the file, paired with the
    /// certificate set after it, which it does not belong to: setting `client_cert` takes the old
    /// key with it, the held one as a readable one.
    #[test]
    fn a_new_certificate_takes_a_held_key_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let cert = tls_fixtures().join("client.pem");
        let text = V026.replace(
            "credential_store = \"file\"\n",
            &format!(
                "credential_store = \"file\"\nclient_cert = {:?}\nclient_key = 7\n",
                cert.display().to_string()
            ),
        );
        let mut h = load_text(&dir, &text);
        let key = HostKey::parse("git.example.org").unwrap();
        h.instance_set(&key, InstanceKey::ClientCert, "client.pem", tls_fixtures()).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(dir.path().join(HOSTS_FILE)).unwrap();
        assert!(!saved.contains("client_key"), "{saved}");
    }

    /// Bug this prevents: setting one header deleting every other header gea could not read,
    /// and no command removing one: only the one set is replaced, and `NAME:` removes it.
    #[test]
    fn an_unreadable_header_goes_only_when_it_is_set_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        let text = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\n\n[hosts.headers]\nx-ok = \"1\"\nx-bad = 2\n\
             authorization = \"x\"\n",
        );
        let mut h = load_text(&dir, &text);
        let key = HostKey::parse("git.example.org").unwrap();
        h.instance_set(&key, InstanceKey::Headers, "x-new: 1", dir.path()).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(dir.path().join(HOSTS_FILE)).unwrap();
        for kept in ["x-bad = 2", "authorization = \"x\"", "x-new", "x-ok"] {
            assert!(saved.contains(kept), "{kept} lost:\n{saved}");
        }
        let mut h = load_text(&dir, &saved);
        h.instance_set(&key, InstanceKey::Headers, "Authorization:", dir.path()).unwrap();
        h.instance_set(&key, InstanceKey::Headers, "x-bad: 3", dir.path()).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(dir.path().join(HOSTS_FILE)).unwrap();
        assert!(!saved.contains("authorization"), "{saved}");
        assert!(saved.contains("x-bad = \"3\""), "{saved}");
        // A value that ends in `:` is a value, not the removal `NAME:` is.
        let text = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\n\n[hosts.headers]\nx-bad = 2\n",
        );
        let mut h = load_text(&dir, &text);
        h.instance_set(&key, InstanceKey::Headers, "x-bad: a:", dir.path()).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(dir.path().join(HOSTS_FILE)).unwrap();
        assert!(saved.contains("x-bad = \"a:\""), "{saved}");
    }

    /// Bug this prevents: one hand-edited setting (`insecure = "yes"`, a number for a path)
    /// making hosts.toml unloadable, so no command runs, `gea config unset` included.
    #[test]
    fn a_bad_instance_setting_is_dropped_with_a_warning_not_a_load_failure() {
        let dir = tempfile::tempdir().unwrap();
        let text = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\ninsecure = \"yes\"\nca_file = 7\nssh_host = 2222\n\n[hosts.headers]\nx-ok = \"1\"\nx-bad = 2\n",
        );
        let h = load_text(&dir, &text);
        let key = HostKey::parse("git.example.org").unwrap();
        let entry = h.get(&key).unwrap();
        assert!(entry.settings.insecure.is_verify());
        assert!(entry.settings.ca_file.is_none());
        assert_eq!(
            entry.settings.headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
            ["x-ok"]
        );
        let named: Vec<InstanceKey> = h
            .warnings()
            .iter()
            .filter_map(|w| match w {
                ErrorKind::Warning { fix: WarningFix::SetAgain { key, .. }, .. } => Some(*key),
                _ => None,
            })
            .collect();
        assert_eq!(
            named,
            [
                InstanceKey::Insecure,
                InstanceKey::CaFile,
                InstanceKey::SshHost,
                InstanceKey::Headers
            ]
        );
        assert!(entry.settings.ssh_host.is_none());
        // A relative path, which `config set` never stores, is dropped the same way.
        let relative = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\nca_file = \"ca.pem\"\n",
        );
        let h = load_text(&dir, &relative);
        assert!(h.get(&key).unwrap().settings.ca_file.is_none());
        // A client certificate's pair goes together: a relative certificate takes its key with
        // it, so the host connects without one rather than failing on a lone key.
        let half = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\nclient_cert = \"me.pem\"\nclient_key = \"/k/me.key\"\n",
        );
        let h = load_text(&dir, &half);
        let settings = &h.get(&key).unwrap().settings;
        assert!(settings.client_cert.is_none() && settings.client_key.is_none(), "{settings:?}");
        // Text that is not a host[:port] is dropped the same way.
        let unparsed = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\nssh_host = \"ssh://x\"\n",
        );
        let h = load_text(&dir, &unparsed);
        assert!(h.get(&key).unwrap().settings.ssh_host.is_none());
        assert!(
            h.warnings().iter().any(|w| matches!(
                w,
                ErrorKind::Warning {
                    fix: WarningFix::SetAgain { key: InstanceKey::SshHost, .. },
                    ..
                }
            )),
            "{:?}",
            h.warnings()
        );
        // The string spellings of a bool are read, not dropped.
        let quoted = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\ninsecure = \"true\"\n",
        );
        let h = load_text(&dir, &quoted);
        assert!(!h.get(&key).unwrap().settings.insecure.is_verify());
    }

    /// Bug this prevents: a hand edit that leaves a client key with no certificate, or a header
    /// no request can carry, loading fine and then failing every command that reaches the host.
    /// Each is dropped on load with a warning whose fix is the way back (set it again, set the
    /// certificate first, or nothing for a header that cannot be configured), and the host's
    /// connection then builds.
    #[test]
    fn a_lone_client_key_and_a_bad_header_are_dropped_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let key = HostKey::parse("git.example.org").unwrap();
        // Each dropped setting's fix, by name: set it again, set the certificate first, or none
        // to set, for a header that cannot be configured.
        let dropped = |h: &Hosts| -> Vec<String> {
            h.warnings()
                .iter()
                .filter_map(|w| match w {
                    ErrorKind::Warning { fix: WarningFix::SetAgain { key, .. }, .. } => {
                        Some(format!("again {key}"))
                    }
                    ErrorKind::Warning { fix: WarningFix::SetCertFirst { .. }, .. } => {
                        Some("cert first".to_owned())
                    }
                    ErrorKind::Warning {
                        fix: WarningFix::NotConfigurable { header, .. }, ..
                    } => Some(format!("not configurable {header}")),
                    _ => None,
                })
                .collect()
        };
        let builds = |h: &Hosts| {
            let spec = crate::http::ConnectionSpec {
                settings: Some(&h.get(&key).unwrap().settings),
                host: Some(&key),
                ..crate::http::ConnectionSpec::default()
            };
            crate::http::Connection::resolve(spec, &crate::config::MapEnv::new()).map(|_| ())
        };
        let with = |extra: &str| {
            V026.replace(
                "credential_store = \"file\"\n",
                &format!("credential_store = \"file\"\n{extra}"),
            )
        };
        // A key with no certificate: the way back is the certificate first.
        let h = load_text(&dir, &with("client_key = \"/k/me.key\"\n"));
        assert!(h.get(&key).unwrap().settings.client_key.is_none());
        assert_eq!(dropped(&h), ["cert first"]);
        builds(&h).unwrap();
        // A bad key goes alone; the certificate stays, waiting for a key as `config set` leaves
        // it. A bad certificate takes the key it belonged to with it.
        let cert = tls_fixtures().join("client.pem");
        let cert = cert.to_str().unwrap();
        let h =
            load_text(&dir, &with(&format!("client_cert = {cert:?}\nclient_key = \"me.key\"\n")));
        let settings = &h.get(&key).unwrap().settings;
        assert!(settings.client_cert.is_some() && settings.client_key.is_none(), "{settings:?}");
        assert_eq!(dropped(&h), ["again client_key"]);
        let h = load_text(&dir, &with("client_cert = \"me.pem\"\nclient_key = \"/k/me.key\"\n"));
        let settings = &h.get(&key).unwrap().settings;
        assert!(settings.client_cert.is_none() && settings.client_key.is_none(), "{settings:?}");
        assert_eq!(dropped(&h), ["again client_cert", "cert first"]);
        // A certificate alone stays, as `config set client_cert` leaves it until the key is
        // set, whether or not its file holds the key.
        let both = dir.path().join("both.pem");
        let read = |f: &str| std::fs::read_to_string(tls_fixtures().join(f)).unwrap();
        std::fs::write(&both, read("client.pem") + &read("client.key")).unwrap();
        for cert in [tls_fixtures().join("client.pem"), both] {
            let h =
                load_text(&dir, &with(&format!("client_cert = {:?}\n", cert.to_str().unwrap())));
            assert!(h.get(&key).unwrap().settings.client_cert.is_some(), "{cert:?}");
            assert!(dropped(&h).is_empty(), "{cert:?}");
        }
        // Headers: a name that is no header name, one gea sets itself, and a literal value no
        // request can carry. A good one and a `$NAME` one (read each run) stay.
        let headers = "\n[hosts.headers]\n\"x ok\" = \"1\"\nauthorization = \"t\"\nx-bad-value = \"a\\u0007b\"\nx-good = \"1\"\nx-env = \"$GEA_X\"\n";
        let h = load_text(&dir, &with(headers));
        let kept: Vec<String> =
            h.get(&key).unwrap().settings.headers.iter().map(|(k, _)| k.to_string()).collect();
        assert_eq!(kept, ["x-env", "x-good"]);
        // A name that cannot be configured has nothing to set again; a bad value can be.
        assert_eq!(
            dropped(&h),
            ["not configurable authorization", "not configurable x ok", "again headers"]
        );
        builds(&h).unwrap();
    }

    /// Bug this prevents: the remedy for a header whose name holds a `:` (`config set headers
    /// x:y:`, as the warning says) read as the header `x` set to `y:`, adding one and removing
    /// nothing. A value ending in `:` removes everything before that last `:`.
    #[test]
    fn a_held_header_with_a_colon_in_its_name_is_removed_as_the_remedy_says() {
        let dir = tempfile::tempdir().unwrap();
        let key = HostKey::parse("git.example.org").unwrap();
        let text = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\n\n[hosts.headers]\n\"x:y\" = \"v\"\n",
        );
        let mut h = load_text(&dir, &text);
        h.instance_set(&key, InstanceKey::Headers, "x:y:", dir.path()).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(dir.path().join(HOSTS_FILE)).unwrap();
        assert!(!saved.contains("x:y") && !saved.contains("[hosts.headers]"), "{saved}");
    }

    /// Bug this prevents: `config set headers` with a value gea refuses taking the header it
    /// held (one it could not read) out with it, so a later save in the run dropped that header
    /// though nothing was set. The value is checked before anything held is let go.
    #[test]
    fn a_refused_header_leaves_the_held_one() {
        let dir = tempfile::tempdir().unwrap();
        let key = HostKey::parse("git.example.org").unwrap();
        let text = V026.replace(
            "credential_store = \"file\"\n",
            "credential_store = \"file\"\n\n[hosts.headers]\nauthorization = \"t\"\n",
        );
        let mut h = load_text(&dir, &text);
        let refused = h.instance_set(&key, InstanceKey::Headers, "Authorization: u", dir.path());
        assert!(refused.is_err(), "a header gea sets itself");
        // Nor one ending in `:` that is a value all the same, not a removal.
        let refused = h.instance_set(&key, InstanceKey::Headers, "Authorization: u:", dir.path());
        assert!(refused.is_err(), "a header gea sets itself");
        h.instance_set(&key, InstanceKey::Insecure, "true", dir.path()).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(dir.path().join(HOSTS_FILE)).unwrap();
        assert!(saved.contains("authorization"), "{saved}");
    }

    /// Bug this prevents: this run removing a host's last header (its `[hosts.headers]` left
    /// empty, so not written) while another gea added another header there, and the merge
    /// dropping the whole table, the other's header with it. What the other added stays.
    #[test]
    fn a_header_another_gea_added_to_a_table_this_run_emptied_stays() {
        let dir = tempfile::tempdir().unwrap();
        let key = HostKey::parse("git.example.org").unwrap();
        let with = |headers: &str| {
            V026.replace(
                "credential_store = \"file\"\n",
                &format!("credential_store = \"file\"\n\n[hosts.headers]\n{headers}"),
            )
        };
        let mut h = load_text(&dir, &with("x-a = \"1\"\n"));
        std::fs::write(dir.path().join(HOSTS_FILE), with("x-a = \"1\"\nx-b = \"2\"\n")).unwrap();
        h.instance_set(&key, InstanceKey::Headers, "x-a:", dir.path()).unwrap();
        h.save().unwrap();
        let saved = std::fs::read_to_string(dir.path().join(HOSTS_FILE)).unwrap();
        assert!(saved.contains("x-b") && !saved.contains("x-a"), "{saved}");
    }

    #[test]
    fn login_debug_never_prints_the_token() {
        let l = Login {
            user: "u".into(),
            token: Some("s3cr3t".into()),
            scopes: vec![],
            kind: None,
            web_session: Some("c00k1e".into()),
            ssh_key: None,
            extra: toml::Table::new(),
        };
        let s = format!("{l:?}");
        assert!(!s.contains("s3cr3t"), "{s}");
        assert!(!s.contains("c00k1e"), "{s}");
        assert!(s.contains("redacted"), "{s}");
    }
}
