//! The TLS settings git uses for an instance, and which roots they cover.
//!
//! One rule, for every git process gea runs: the instance's TLS settings — certificate checks off
//! (`--insecure-skip-tls-verify`, or `insecure` on the host), an extra CA (`ca_file`), a client
//! certificate (`client_cert`, `client_key`) — apply to URLs under an [`InstanceRoot`] of the
//! instance, and to nothing else. git's own `http.<url>.*` configuration does the matching — by
//! scheme, host, port and path prefix — so one `-c http.<root>.<setting>=…` per root covers every
//! repository URL on the instance (`origin`, `upstream`, a fork, a remote found for a pull
//! request) and nothing on another host or outside the instance's path prefix.
//!
//! # The two roots
//!
//! 1. The configured instance URL, the one the API client talks to.
//! 2. The root of the instance's `ROOT_URL`, which is what its clone URLs are built from and can
//!    name another host or port (an internal name behind a proxy, say). No API route reports
//!    `ROOT_URL` itself (`/settings/api` does not; checked against the v28.4.0 specification), so
//!    it is derived from a `clone_url` the API returned, by removing the `owner/name.git` the
//!    URL ends with.
//!
//! (2) counts only on the **same host name** as (1); its port, scheme and path prefix may differ.
//! Learning it is not free of trust: with certificate checks off, the API answer it comes from
//! arrived over a connection whose certificate nobody checked, so whoever sits on that connection
//! chooses the clone URL. Taking its word for another host would switch checks off there too —
//! or, with a wildcard host such as `https://*.com`, for a whole domain — and git would then ask
//! the credential helper for that host's password and send it. And the CA and client certificate
//! belong to the configured host alone. So a clone URL on any other host name teaches nothing,
//! and a host holding `*` (git's `http.<url>` wildcard for one name component) is never a root.
//!
//! # No redirects with certificate checks off
//!
//! git applies `sslVerify` to a request and to every redirect it leads to, on any host, and
//! then asks the credential helper for the password of the host it landed on. So a root whose
//! checks are off also gets `followRedirects=false`: git stops with the redirect's status instead
//! of following it somewhere unverified. git cannot limit redirects by host, so this stops a
//! same-host one too (a renamed repository, `http` to `https`); a git command that fails that way
//! carries a hint saying so. See [`GitTls::settings_for`].
//!
//! # Never a credential in argv
//!
//! A root is built from a parsed URL with userinfo, query and fragment removed, so a token
//! embedded in a remote or clone URL can never reach the `-c` argument every git process gets —
//! and with it `ps` and shell history. File *paths* do appear there (`sslCAInfo`, `sslCert`,
//! `sslKey`); configured header values never do.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::config::{Insecure, InstanceSettings};

/// `scheme://host[:port]/path-prefix/` of a Gitea instance: no userinfo, query or fragment, and
/// always ending in `/` so that, as a git `http.<url>` key, it matches only paths under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceRoot(String);

impl InstanceRoot {
    /// The root of a configured instance URL (`https://host/sub`, with or without `/api/v1`).
    /// `None` when it can have none: see [`InstanceRoot::configured`] for why.
    pub fn from_instance_url(url: &str) -> Option<Self> {
        Self::configured(url).ok()
    }

    /// The root of a configured instance URL, or why it can have none.
    pub fn configured(url: &str) -> Result<Self, RootRefusal> {
        let parsed = reqwest::Url::parse(url).map_err(|_| RootRefusal::NotHttp)?;
        let path = parsed.path().trim_end_matches('/').trim_end_matches("/api/v1");
        Self::build(&parsed, path, Origin::Configured)
    }

    /// The root a `clone_url` was built from, given the repository's `full_name` (`owner/name`):
    /// the URL with the trailing `/owner/name.git` removed, compared case-insensitively as Gitea
    /// names are. `None` when the URL does not end that way, or is not `http(s)` — an SSH clone
    /// URL says nothing about HTTPS.
    pub fn from_clone_url(clone_url: &str, full_name: &str) -> Option<Self> {
        let parsed = reqwest::Url::parse(clone_url).ok()?;
        let path = parsed.path().trim_end_matches('/');
        let suffix = format!("/{full_name}.git");
        let cut = path.len().checked_sub(suffix.len())?;
        let (prefix, tail) = (path.get(..cut)?, path.get(cut..)?);
        if !tail.eq_ignore_ascii_case(&suffix) {
            return None;
        }
        Self::build(&parsed, prefix, Origin::Learned).ok()
    }

    fn build(
        parsed: &reqwest::Url,
        path_prefix: &str,
        origin: Origin,
    ) -> Result<Self, RootRefusal> {
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(RootRefusal::NotHttp);
        }
        // `*` is legal in a URL's host (`%2A` decodes to it), and a wildcard to git's
        // `http.<url>` matching: `http.https://*.com/.sslVerify` would cover every `.com` host.
        // It is git's only one; the path is matched by prefix, literally. A host is a DNS name
        // (`_` included: container and compose service names use it) or an IP literal, so
        // nothing else is let through either.
        let host = parsed.host_str().unwrap_or_default();
        if host.is_empty()
            || !host.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'[' | b']' | b':')
            })
        {
            return Err(RootRefusal::HostRejected { host: host.to_owned() });
        }
        let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let prefix = path_prefix.trim_matches('/');
        // git reads `-c key=value` up to the first `=`, so a root holding one would end its key
        // early and make the rest a value: `https://h/.proxy=http://evil/` turns
        // `http.<root>.sslVerify=false` into a proxy setting. A learned root comes from an
        // unverified answer, so only RFC 3986's unreserved characters and `/` make its path;
        // anything else means no root, which leaves git's own, verifying, defaults in place.
        // The configured one is the user's own address: it keeps whatever the URL parser left
        // (spaces and controls are percent-encoded by then, which git matches as such) except
        // `=`, which git cannot take in a key and does not match in encoded form either (it
        // keeps `%3D` distinct from `=`): such an instance gets no root, and
        // [`TrustedRoots::instance_root_refused`] says so.
        let allowed = |b: u8| match origin {
            Origin::Learned => {
                b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/')
            }
            Origin::Configured => b.is_ascii_graphic() && b != b'=',
        };
        if !prefix.bytes().all(allowed) {
            return Err(if prefix.contains('=') {
                RootRefusal::PathHasEquals
            } else {
                RootRefusal::PathRejected
            });
        }
        let path = if prefix.is_empty() { String::new() } else { format!("{prefix}/") };
        Ok(Self(format!("{}://{host}{port}/{path}", parsed.scheme())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The root's host name, as [`same_host_name`] compares it.
    fn host(&self) -> Option<String> {
        reqwest::Url::parse(&self.0).ok()?.host_str().map(same_host_name)
    }
}

/// `host` as two spellings of one host compare: lowercased, and without the trailing `.` of
/// a fully qualified name (`git.example.org.` is `git.example.org`).
fn same_host_name(host: &str) -> String {
    host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

/// What [`TrustedRoots::learn_from_clone_url`] did with a clone URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Learned {
    /// Nothing to learn or to say: git keeps its defaults, the URL is not `http(s)` or does not
    /// end in the repository, or the root was known already.
    Nothing,
    /// The root joined the set.
    Root,
    /// Refused with certificate checks off: the URL names another host than the configured
    /// instance's, so git keeps checking that host's certificate, and may fail on it. Worth
    /// telling the user, with both names.
    OtherHost { clone_host: String, instance_host: String },
}

/// Why a URL makes no root, for the caller to say so in those terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootRefusal {
    /// Not an `http(s)` URL.
    NotHttp,
    /// A host that is neither a DNS name nor an IP literal: a `*` (git's wildcard), say.
    HostRejected { host: String },
    /// A path holding `=`, which git cannot take in a `-c` key, nor match encoded.
    PathHasEquals,
    /// A path holding anything else a root may not (only a learned root is that strict).
    PathRejected,
}

/// Where a root came from, which decides how much of a URL path it may hold: see
/// [`InstanceRoot::build`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The instance URL the user configured.
    Configured,
    /// A clone URL the API returned, over a connection that may be unverified.
    Learned,
}

/// An instance's TLS settings as git needs them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitTls {
    /// Whether git checks the server's certificate.
    pub insecure: Insecure,
    /// `http.sslCAInfo`: the CA bundle git trusts for the instance.
    pub ca_file: Option<PathBuf>,
    /// `http.sslCert`: the client certificate.
    pub client_cert: Option<PathBuf>,
    /// `http.sslKey`: the client key. Without it git is given `client_cert` as the key too, the
    /// way the API client reads a PEM holding both.
    pub client_key: Option<PathBuf>,
}

impl GitTls {
    /// A host's stored settings as git needs them, with certificate checks as `insecure` says
    /// (the global flag can turn them off where the setting does not).
    pub fn for_settings(settings: &InstanceSettings, insecure: Insecure) -> Self {
        let path = |p: &Option<crate::config::PemPath>| p.as_ref().map(|p| p.as_path().to_owned());
        Self {
            insecure,
            ca_file: path(&settings.ca_file),
            client_cert: path(&settings.client_cert),
            client_key: path(&settings.client_key),
        }
    }

    /// Whether git needs nothing beyond its defaults.
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    /// The `http.<root>.<setting>` keys and values for one root: `sslVerify` and
    /// `followRedirects` when certificate checks are off, then `sslCAInfo`, `sslCert` and
    /// `sslKey`, as the settings ask. The CA and the client certificate go only to a root on the
    /// configured instance's own host (`home`), so a client certificate is never presented to,
    /// and a private CA never trusted for, a host the user did not configure. [`TrustedRoots`]
    /// learns no root on another host; `home` keeps that true for a root added by hand.
    ///
    /// # No redirects with checks off
    ///
    /// git applies a URL's `sslVerify` to the whole request, redirects included, whatever host
    /// they lead to — and then asks the credential helper for *that* host's password and sends
    /// it. git's default, `followRedirects=initial`, follows exactly the redirect that matters (the
    /// first request's), and a user's `http.followRedirects=true` all of them. So a root whose
    /// checks are off also gets `followRedirects=false`, which, being the more specific match,
    /// outranks both: git stops at the redirect instead of following it somewhere unverified.
    ///
    /// Not absolutely. git ranks `http.<url>.*` settings by how much of the URL they match, so a
    /// user's own `followRedirects` under a *longer* URL inside the root (`http.https://h/o/r.git
    /// .followRedirects=true`) still wins for the URLs under it. That is the user's explicit
    /// choice for that repository, and gea does not override it.
    ///
    /// That is stricter than gea's own HTTP client, which under the same settings still follows
    /// a redirect within the instance and refuses only one that leaves it
    /// ([`ErrorKind::InsecureRedirectRefused`](crate::ErrorKind::InsecureRedirectRefused)). git
    /// has no setting that follows redirects by host, so it follows none: a renamed repository's
    /// redirect, or `http` to `https`, fails too, and [`super::GitCli`] says why when it does.
    pub fn settings_for(&self, root: &InstanceRoot, home: bool) -> Vec<(String, String)> {
        let key = self.client_key.as_ref().or(self.client_cert.as_ref());
        let mut out = Vec::new();
        let mut set = |name: &str, value: String| {
            out.push((http_key(root, name), value));
        };
        if !self.insecure.is_verify() {
            set("sslVerify", "false".to_owned());
            set("followRedirects", "false".to_owned());
        }
        if !home {
            return out;
        }
        let [ca_info, cert_key, key_key] = HOME_SETTINGS;
        if let Some(ca) = &self.ca_file {
            set(ca_info, ca.display().to_string());
        }
        if let Some(cert) = &self.client_cert {
            set(cert_key, cert.display().to_string());
            if let Some(key) = key {
                set(key_key, key.display().to_string());
            }
        }
        out
    }

    /// What to tell the user about `host`'s `ca_file` as git takes it: as its whole bundle for
    /// the instance (`sslCAInfo`), not beside the system's CAs, as gea's own requests take it.
    /// The one wording, for every command that sets the file or writes it for git.
    pub fn ca_file_note(host: &str) -> String {
        format!(
            "note: git trusts {host}'s ca_file alone for it (http.sslCAInfo), in place of the \
             system's CAs, where gea adds it to them: for git, the file must hold every CA the \
             instance's certificate chains to"
        )
    }

    /// Every key [`GitTls::settings_for`] may write for `root` on the instance's own host, set
    /// or not: what a writer of git's configuration clears first, so a setting since removed
    /// from the host does not linger there.
    pub fn home_keys(root: &InstanceRoot) -> impl Iterator<Item = String> + '_ {
        HOME_SETTINGS.into_iter().map(move |name| http_key(root, name))
    }

    /// The `-c` arguments for one root.
    fn args_for(&self, root: &InstanceRoot, home: bool) -> Vec<String> {
        self.settings_for(root, home)
            .into_iter()
            .flat_map(|(key, value)| ["-c".to_owned(), format!("{key}={value}")])
            .collect()
    }
}

/// The `http.<root>.*` settings that carry the instance's own CA and client certificate:
/// `sslCAInfo`, `sslCert`, `sslKey`, in that order.
///
/// `sslCAInfo` is the whole CA bundle git trusts for the root, not an addition to the system's:
/// so a `ca_file` git is given must hold every CA the root's certificates chain to, where the
/// API client trusts it on top of the system's roots.
const HOME_SETTINGS: [&str; 3] = ["sslCAInfo", "sslCert", "sslKey"];

/// `http.<root>.<name>`.
fn http_key(root: &InstanceRoot, name: &str) -> String {
    format!("http.{}.{name}", root.as_str())
}

/// The roots one gea invocation applies its [`GitTls`] to. Cheap to clone and shared: every
/// [`super::GitCli`] the runtime hands out holds the same set, so a root learned partway through a
/// command — from the first repository the API returns — reaches git processes started afterwards
/// by any of them.
///
/// Empty means git's defaults, which is what a default `GitCli` has.
#[derive(Debug, Clone, Default)]
pub struct TrustedRoots {
    tls: Arc<GitTls>,
    /// The configured instance's host name, which the CA and client certificate are for.
    home: Arc<Option<String>>,
    roots: Arc<Mutex<Vec<InstanceRoot>>>,
    /// Why the instance's own URL makes no root, when it has settings for git: see
    /// [`TrustedRoots::instance_root_refusal`].
    refused: Option<RootRefusal>,
    /// Told [`TrustedRoots::refused`] when a network git command is about to run.
    notice: Option<RefusalNotice>,
}

/// What [`TrustedRoots::on_refusal`] calls.
#[derive(Clone)]
struct RefusalNotice(Arc<dyn Fn(&RootRefusal) + Send + Sync>);

impl std::fmt::Debug for RefusalNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RefusalNotice")
    }
}

impl TrustedRoots {
    /// The configured instance's root under `tls`; empty when `tls` asks for nothing.
    pub fn for_instance(instance_url: &str, tls: GitTls) -> Self {
        if tls.is_default() {
            return Self::default();
        }
        let home =
            reqwest::Url::parse(instance_url).ok().and_then(|u| u.host_str().map(same_host_name));
        let mut roots = Self {
            tls: Arc::new(tls),
            home: Arc::new(home),
            roots: Arc::default(),
            refused: None,
            notice: None,
        };
        match InstanceRoot::configured(instance_url) {
            Ok(root) => roots.add(root),
            Err(why) => roots.refused = Some(why),
        }
        roots
    }

    /// Why the instance has TLS settings for git that its URL keeps from reaching it, if it
    /// does: git then checks its certificate as it would by default.
    pub fn instance_root_refusal(&self) -> Option<&RootRefusal> {
        self.refused.as_ref()
    }

    /// Whether [`TrustedRoots::instance_root_refusal`] has a reason.
    pub fn instance_root_refused(&self) -> bool {
        self.refused.is_some()
    }

    /// Call `notice` with the refusal reason each time a network git command (clone, fetch,
    /// pull, push, ls-remote) is about to run while the instance's root is refused: the moment
    /// the user needs to know, and not before. The caller decides how often to say it.
    #[must_use]
    pub fn on_refusal(mut self, notice: impl Fn(&RootRefusal) + Send + Sync + 'static) -> Self {
        self.notice = Some(RefusalNotice(Arc::new(notice)));
        self
    }

    /// A network git command is about to run: see [`TrustedRoots::on_refusal`].
    pub(super) fn network_git_starting(&self) {
        if let (Some(why), Some(notice)) = (&self.refused, &self.notice) {
            (notice.0)(why);
        }
    }

    /// Add `root`, once.
    pub fn add(&self, root: InstanceRoot) {
        let mut roots = self.lock();
        if !roots.contains(&root) {
            roots.push(root);
        }
    }

    /// Learn the instance's `ROOT_URL` root from a repository the API returned. A no-op on an
    /// empty set, where git keeps its defaults and there is nothing to extend, and for a clone
    /// URL on any host name but the configured instance's: see the module docs.
    pub fn learn_from_clone_url(&self, clone_url: &str, full_name: &str) -> Learned {
        let Some(home) = self.home.as_deref() else { return Learned::Nothing };
        if self.lock().is_empty() {
            return Learned::Nothing;
        }
        // Parsed for its host alone first: a wildcard host is never a root, and still another
        // host to report.
        let Some(parsed) =
            reqwest::Url::parse(clone_url).ok().filter(|u| matches!(u.scheme(), "http" | "https"))
        else {
            return Learned::Nothing;
        };
        let Some(clone_host) = parsed.host_str().map(same_host_name) else {
            return Learned::Nothing;
        };
        if clone_host != home {
            // Only an `https` clone URL is worth a word: over `http` there is no certificate
            // for git to check, so refusing to relax its checks changes nothing.
            return if self.tls.insecure.is_verify() || parsed.scheme() != "https" {
                Learned::Nothing
            } else {
                Learned::OtherHost { clone_host, instance_host: home.to_owned() }
            };
        }
        let Some(root) = InstanceRoot::from_clone_url(clone_url, full_name) else {
            return Learned::Nothing;
        };
        let mut roots = self.lock();
        if roots.contains(&root) {
            return Learned::Nothing;
        }
        roots.push(root);
        Learned::Root
    }

    /// Whether `url` is under one of the roots, as git's `http.<url>` matching would find it:
    /// the same scheme, host and port, and a path under the root's. Hosts compare as git's
    /// urlmatch compares them: case aside, exactly — `h.` is not `h` to git, so not here either,
    /// whatever [`same_host_name`] says about learning. Userinfo is ignored, as git ignores it
    /// when the root names none.
    pub fn covers(&self, url: &str) -> bool {
        let Ok(url) = reqwest::Url::parse(url) else { return false };
        let Some(host) = url.host_str().map(str::to_ascii_lowercase) else { return false };
        self.lock().iter().any(|root| {
            let Ok(r) = reqwest::Url::parse(root.as_str()) else { return false };
            r.scheme() == url.scheme()
                && r.host_str().map(str::to_ascii_lowercase).as_deref() == Some(host.as_str())
                && r.port_or_known_default() == url.port_or_known_default()
                && url.path().starts_with(r.path())
        })
    }

    /// Whether git runs with certificate checks off for some root, and so follows no redirect
    /// from it.
    pub fn checks_off(&self) -> bool {
        !self.tls.insecure.is_verify() && !self.lock().is_empty()
    }

    /// The `-c` arguments for a git process: per root, `sslVerify=false` and
    /// `followRedirects=false`, `sslCAInfo`, `sslCert` and `sslKey`, as the settings ask.
    pub fn git_args(&self) -> Vec<String> {
        let home = self.home.as_deref();
        self.lock()
            .iter()
            .flat_map(|root| {
                self.tls.args_for(root, home.is_some() && root.host().as_deref() == home)
            })
            .collect()
    }

    /// A poisoned lock still holds a valid list — pushing a `String` cannot leave it half
    /// written — so it is recovered rather than turned into a panic.
    fn lock(&self) -> MutexGuard<'_, Vec<InstanceRoot>> {
        self.roots.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insecure() -> GitTls {
        GitTls { insecure: Insecure::SkipVerification, ..GitTls::default() }
    }

    fn root(s: &str) -> Option<String> {
        InstanceRoot::from_instance_url(s).map(|r| r.0)
    }

    #[test]
    fn an_instance_root_keeps_its_path_and_drops_the_api_suffix() {
        assert_eq!(root("https://git.example.org"), Some("https://git.example.org/".into()));
        assert_eq!(
            root("https://example.org/gitea/api/v1/"),
            Some("https://example.org/gitea/".into())
        );
        assert_eq!(root("http://h:3000/"), Some("http://h:3000/".into()));
        assert_eq!(root("ssh://git@h/x"), None);
    }

    /// Bug this prevents: a token in a URL reaching the argv of every git process.
    #[test]
    fn userinfo_query_and_fragment_never_reach_a_root() {
        let r = InstanceRoot::from_clone_url(
            "https://bot:s3cr3t-token@gitea.internal:3000/sub/them/proj.git?x=1#frag",
            "them/proj",
        )
        .expect("a root");
        assert_eq!(r.as_str(), "https://gitea.internal:3000/sub/");
        assert!(!r.as_str().contains("s3cr3t"));
        assert_eq!(
            root("https://user:pw@git.example.org/?a=b"),
            Some("https://git.example.org/".into())
        );
    }

    #[test]
    fn a_clone_url_gives_its_root_only_when_it_ends_in_the_repository() {
        assert_eq!(
            InstanceRoot::from_clone_url("https://h/Them/Proj.git", "them/proj").map(|r| r.0),
            Some("https://h/".into()),
            "names compare case-insensitively"
        );
        assert_eq!(InstanceRoot::from_clone_url("https://h/other/x.git", "them/proj"), None);
        assert_eq!(InstanceRoot::from_clone_url("git@h:them/proj.git", "them/proj"), None);
    }

    #[test]
    fn learning_widens_only_a_relaxation_already_in_effect_and_only_once() {
        let off = TrustedRoots::default();
        off.learn_from_clone_url("https://git.example.org:3000/them/proj.git", "them/proj");
        assert!(off.git_args().is_empty(), "verification on: nothing learned");

        let on = TrustedRoots::for_instance("https://git.example.org/api/v1", insecure());
        let shared = on.clone();
        on.learn_from_clone_url("https://GIT.example.org:3000/them/proj.git", "them/proj");
        on.learn_from_clone_url("https://git.example.org:3000/them/other.git", "them/other");
        assert_eq!(
            settings(&shared),
            [
                "http.https://git.example.org/.sslVerify=false",
                "http.https://git.example.org/.followRedirects=false",
                "http.https://git.example.org:3000/.sslVerify=false",
                "http.https://git.example.org:3000/.followRedirects=false",
            ],
            "shared between clones, each root once, and never following a redirect"
        );
    }

    /// `-c key=value` pairs, without the `-c`.
    fn settings(roots: &TrustedRoots) -> Vec<String> {
        roots.git_args().into_iter().filter(|a| a != "-c").collect()
    }

    /// Bug this prevents: an API answer that came over an unverified connection naming another
    /// host — or a wildcard covering many — and git then skipping certificate checks there and
    /// sending that host's stored password to whoever gave the answer.
    #[test]
    fn a_clone_url_on_another_host_is_never_trusted() {
        let on = TrustedRoots::for_instance("https://git.example.org", insecure());
        let before = on.git_args();
        for url in [
            "https://codeberg.org/them/proj.git",
            "https://int:3000/them/proj.git",
            "https://*.org/them/proj.git",
            "https://*/them/proj.git",
            "https://%2A.org/them/proj.git",
            "https://*.example.org/them/proj.git",
            "https://git.example.org.evil.test/them/proj.git",
            "https://git.example.org@evil.test/them/proj.git",
            "https://evil.test/git.example.org/them/proj.git",
        ] {
            on.learn_from_clone_url(url, "them/proj");
        }
        assert_eq!(on.git_args(), before);
        assert_eq!(root("https://*.org"), None, "nor as the configured instance");
        assert_eq!(root("https://git.*.org/sub"), None);
        let wild = TrustedRoots::for_instance("https://*.org", insecure());
        wild.learn_from_clone_url("https://*.org/them/proj.git", "them/proj");
        assert!(wild.git_args().is_empty(), "{:?}", wild.git_args());
    }

    /// Bug this prevents: `git.example.org.` and `git.example.org` — the same host, the fully
    /// qualified spelling ending in the root's dot — compared as two, so `ROOT_URL` written
    /// either way was refused; and a learned root's CA and client certificate withheld.
    #[test]
    fn a_trailing_dot_on_either_host_is_the_same_host() {
        let tls = GitTls {
            insecure: Insecure::SkipVerification,
            client_cert: Some("/c.pem".into()),
            ..GitTls::default()
        };
        let dotted = TrustedRoots::for_instance("https://git.example.org.", tls.clone());
        assert_eq!(
            dotted.learn_from_clone_url("https://git.example.org:3000/them/proj.git", "them/proj"),
            Learned::Root
        );
        let plain = TrustedRoots::for_instance("https://git.example.org", tls);
        assert_eq!(
            plain.learn_from_clone_url("https://git.example.org.:3000/them/proj.git", "them/proj"),
            Learned::Root
        );
        for roots in [dotted, plain] {
            let args = settings(&roots);
            assert_eq!(args.iter().filter(|a| a.contains(".sslCert=")).count(), 2, "{args:?}");
        }
    }

    /// What the caller is told, so it can say so: a clone URL on another host with checks off
    /// is refused out loud; with checks on, or on the instance's host, there is nothing to say.
    #[test]
    fn learning_says_when_it_refused_another_host_with_checks_off() {
        let off = TrustedRoots::for_instance("https://git.example.org", insecure());
        assert_eq!(
            off.learn_from_clone_url("https://GIT.internal:3000/them/proj.git", "them/proj"),
            Learned::OtherHost {
                clone_host: "git.internal".into(),
                instance_host: "git.example.org".into()
            }
        );
        assert_eq!(
            off.learn_from_clone_url("git@git.internal:them/proj.git", "them/proj"),
            Learned::Nothing,
            "an SSH clone URL says nothing about HTTPS"
        );
        let ca = GitTls { ca_file: Some("/ca.pem".into()), ..GitTls::default() };
        let on = TrustedRoots::for_instance("https://git.example.org", ca);
        assert_eq!(
            on.learn_from_clone_url("https://git.internal/them/proj.git", "them/proj"),
            Learned::Nothing
        );
        assert_eq!(
            TrustedRoots::default()
                .learn_from_clone_url("https://git.internal/them/proj.git", "them/proj"),
            Learned::Nothing
        );
    }

    /// Bug this prevents: git splitting `-c key=value` at the first `=`, so an unverified clone
    /// URL whose path holds one — `https://h/.proxy=http://evil/o/n.git` — turned
    /// `http.<root>.sslVerify=false` into `http.https://h/.proxy` = `http://evil/….sslVerify=false`:
    /// a proxy for every request to the instance, chosen by whoever answered. A root holds only
    /// characters that cannot end a `-c` key, or it is no root.
    #[test]
    fn a_root_never_holds_a_character_that_could_end_its_config_key() {
        let on = TrustedRoots::for_instance("https://h", insecure());
        let before = on.git_args();
        for (url, name) in [
            ("https://h/.proxy=http://evil/o/n.git", "o/n"),
            ("https://h/a=b/o/n.git", "o/n"),
            ("https://h/a%3Db/o/n.git", "o/n"),
            ("https://h/a b/o/n.git", "o/n"),
            ("https://h/a;b/o/n.git", "o/n"),
            ("https://h/a'b/o/n.git", "o/n"),
        ] {
            assert_eq!(on.learn_from_clone_url(url, name), Learned::Nothing, "{url}");
        }
        assert_eq!(on.git_args(), before);
        assert_eq!(root("https://h/x=y"), None, "nor as the configured instance");
        assert_eq!(root("https://h/gitea/"), Some("https://h/gitea/".into()));
        assert_eq!(root("https://h/my-git_1.0~x/"), Some("https://h/my-git_1.0~x/".into()));
    }

    /// The same, against a real git: every argument gea gives it sets exactly the key gea meant,
    /// and nothing names a proxy whatever the clone URL said.
    #[cfg(unix)]
    #[test]
    fn real_git_reads_every_setting_as_the_key_gea_meant() {
        let tls = GitTls {
            insecure: Insecure::SkipVerification,
            ca_file: Some("/ca=x.pem".into()),
            ..GitTls::default()
        };
        let on = TrustedRoots::for_instance("https://h/sub", tls);
        on.learn_from_clone_url("https://h/.proxy=http://evil/o/n.git", "o/n");
        on.learn_from_clone_url("https://h:3000/sub/o/n.git", "o/n");
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(on.git_args())
            .args(["config", "--list", "--show-scope"])
            .output()
            .expect("git runs");
        let listed = String::from_utf8_lossy(&out.stdout);
        let ours: Vec<&str> = listed.lines().filter(|l| l.starts_with("command\t")).collect();
        let expected = [
            "command\thttp.https://h/sub/.sslverify=false",
            "command\thttp.https://h/sub/.followredirects=false",
            "command\thttp.https://h/sub/.sslcainfo=/ca=x.pem",
            "command\thttp.https://h:3000/sub/.sslverify=false",
            "command\thttp.https://h:3000/sub/.followredirects=false",
            "command\thttp.https://h:3000/sub/.sslcainfo=/ca=x.pem",
        ];
        assert_eq!(ours, expected, "{listed}");
        assert!(!listed.contains("proxy"), "{listed}");
    }

    /// `git config --get-urlmatch http.<name> <url>` under `roots`' arguments: what git would
    /// use for `url`.
    #[cfg(unix)]
    fn urlmatch(roots: &TrustedRoots, name: &str, url: &str) -> String {
        let out = std::process::Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(roots.git_args())
            .args(["config", "--get-urlmatch", &format!("http.{name}"), url])
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Bug this prevents: the allowlist meant for roots learned from the API also refusing the
    /// configured instance's own root — an underscore in its host (`gitea_web`, a container
    /// name) or an encoded space in its sub-path — so its TLS settings silently stopped reaching
    /// git. Checked against a real git: the key gea writes matches the instance's real URLs.
    #[cfg(unix)]
    #[test]
    fn the_configured_root_reaches_git_for_an_underscore_host_and_an_encoded_path() {
        for (instance, repo) in [
            ("https://gitea_web:3000", "https://gitea_web:3000/o/r.git"),
            ("https://h/git%20server/api/v1", "https://h/git%20server/o/r.git"),
            ("https://h/git server/", "https://h/git%20server/o/r.git"),
        ] {
            let roots = TrustedRoots::for_instance(instance, insecure());
            assert!(!roots.instance_root_refused(), "{instance}");
            assert_eq!(urlmatch(&roots, "sslVerify", repo), "false", "{instance} → {repo}");
            assert_eq!(urlmatch(&roots, "followRedirects", repo), "false", "{instance}");
        }
        // A learned root on an underscore host is fine too; its path stays strict.
        let roots = TrustedRoots::for_instance("https://gitea_web", insecure());
        assert_eq!(
            roots.learn_from_clone_url("https://gitea_web:3000/o/r.git", "o/r"),
            Learned::Root
        );
        assert_eq!(
            roots.learn_from_clone_url("https://gitea_web/a%20b/o/r.git", "o/r"),
            Learned::Nothing
        );
    }

    /// git takes `-c key=value` up to the first `=`, and does not read a `%3D` in a key's URL as
    /// the `=` of the URL it matches (checked against git 2.56), so a configured instance whose
    /// path holds `=` cannot be given a key at all. It gets none, and says so, rather than one
    /// git would misread or never match.
    #[cfg(unix)]
    #[test]
    fn a_configured_root_holding_an_equals_sign_is_refused_out_loud() {
        let roots = TrustedRoots::for_instance("https://h/a=b/", insecure());
        assert!(roots.git_args().is_empty(), "{:?}", roots.git_args());
        assert!(roots.instance_root_refused());
        assert!(
            !TrustedRoots::for_instance("https://h/a=b/", GitTls::default())
                .instance_root_refused(),
            "nothing to pass, nothing refused"
        );
        // And the check that rules out encoding it: git does not match %3D to `=`.
        let encoded = TrustedRoots::default();
        encoded.add(InstanceRoot("https://h/a%3Db/".into()));
        let tls = TrustedRoots { tls: Arc::new(insecure()), ..encoded };
        assert_eq!(urlmatch(&tls, "sslVerify", "https://h/a=b/o/r.git"), "");
    }

    /// A port or path prefix of its own on the instance's host is still learned: that is what
    /// `ROOT_URL` behind a proxy looks like.
    #[test]
    fn a_clone_url_on_the_instance_host_is_learned_whatever_its_port_or_prefix() {
        let on = TrustedRoots::for_instance("https://git.example.org/api/v1", insecure());
        on.learn_from_clone_url("http://git.example.org:3000/gitea/them/proj.git", "them/proj");
        assert!(
            settings(&on)
                .contains(&"http.http://git.example.org:3000/gitea/.sslVerify=false".into()),
            "{:?}",
            on.git_args()
        );
    }

    /// Redirects are left alone where certificate checks are on: a CA or client certificate
    /// changes which certificates are trusted, not whether they are checked.
    #[test]
    fn a_root_with_checks_on_keeps_git_redirect_handling() {
        let tls = GitTls { ca_file: Some("/ca.pem".into()), ..GitTls::default() };
        let roots = TrustedRoots::for_instance("https://h", tls);
        assert!(!roots.git_args().iter().any(|a| a.contains("followRedirects")));
    }

    #[test]
    fn default_git_tls_adds_no_args() {
        let roots = TrustedRoots::for_instance("https://git.example.org", GitTls::default());
        roots.learn_from_clone_url("https://int/them/proj.git", "them/proj");
        assert!(roots.git_args().is_empty());
    }

    /// Bug this prevents: the API trusting a configured CA and presenting a client certificate
    /// while `git clone` of the same instance fails the handshake.
    #[test]
    fn ca_and_client_cert_reach_git_per_root_on_the_instance_host() {
        let tls = GitTls {
            ca_file: Some("/ca.pem".into()),
            client_cert: Some("/c.pem".into()),
            ..GitTls::default()
        };
        let roots = TrustedRoots::for_instance("https://h", tls);
        roots.learn_from_clone_url("https://h:3000/them/proj.git", "them/proj");
        assert_eq!(
            roots.git_args(),
            [
                "-c",
                "http.https://h/.sslCAInfo=/ca.pem",
                "-c",
                "http.https://h/.sslCert=/c.pem",
                "-c",
                "http.https://h/.sslKey=/c.pem",
                "-c",
                "http.https://h:3000/.sslCAInfo=/ca.pem",
                "-c",
                "http.https://h:3000/.sslCert=/c.pem",
                "-c",
                "http.https://h:3000/.sslKey=/c.pem",
            ]
        );
    }

    /// Bug this prevents: a client certificate presented to, a private CA trusted for, or
    /// certificate checks skipped on, a host the API merely named in a clone URL.
    #[test]
    fn a_clone_url_on_another_host_gets_no_setting_at_all() {
        let tls = GitTls {
            insecure: Insecure::SkipVerification,
            ca_file: Some("/ca.pem".into()),
            client_cert: Some("/c.pem".into()),
            ..GitTls::default()
        };
        let roots = TrustedRoots::for_instance("https://h", tls);
        roots.learn_from_clone_url("https://int:3000/them/proj.git", "them/proj");
        let args = roots.git_args();
        assert!(!args.iter().any(|a| a.contains("int:3000")), "{args:?}");
        assert!(args.iter().any(|a| a == "http.https://h/.sslCert=/c.pem"), "{args:?}");
    }

    /// A plain-HTTP server on `127.0.0.1` answering every request with `reply(path)`, counting
    /// the requests it served. Plain HTTP is enough: git reads `followRedirects` the same for
    /// either scheme, and `sslVerify` is beside the point of what a redirect leads to.
    #[cfg(unix)]
    fn serve(
        reply: impl Fn(&str) -> String + Send + 'static,
    ) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = served.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                count.fetch_add(1, Ordering::SeqCst);
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_owned();
                let mut out = stream;
                let _ = out.write_all(reply(&path).as_bytes());
            }
        });
        (port, served)
    }

    /// Bug this prevents, against a real git: with certificate checks off for the instance,
    /// git following the instance's redirect to another host — checks still off — and asking
    /// the credential helper for that host's password to send it there. git's default
    /// (`followRedirects=initial`) follows exactly that first redirect, and a user's own
    /// `http.followRedirects=true` all of them; the per-root `false` outranks both, being the
    /// more specific match (a user's setting under a longer URL would not be outranked; see
    /// [`GitTls::settings_for`]).
    #[cfg(unix)]
    #[test]
    fn real_git_follows_no_redirect_off_a_root_with_checks_off() {
        use std::sync::atomic::Ordering;
        // `elsewhere` wants a password, which is where git asks the helper for one.
        let (elsewhere, reached) = serve(|_| {
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
                .to_owned()
        });
        let (instance, _) = serve(move |path| {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{elsewhere}{path}\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let asked = scratch.path().join("asked");
        let helper = format!(
            "!f() {{ cat >> '{}'; echo username=u; echo password=p; }}; f",
            asked.display()
        );
        let user_config = scratch.path().join("gitconfig");
        let run = |gea: &[String], user: &str| {
            std::fs::write(&user_config, user).expect("a user config");
            let _ = std::fs::remove_file(&asked);
            reached.store(0, Ordering::SeqCst);
            let out = std::process::Command::new("git")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", &user_config)
                .env("HOME", scratch.path())
                .env("GIT_TERMINAL_PROMPT", "0")
                .env_remove("GIT_ASKPASS")
                .env_remove("SSH_ASKPASS")
                .args(["-c", "credential.helper=", "-c", &format!("credential.helper={helper}")])
                .args(gea)
                .args(["ls-remote", &format!("http://127.0.0.1:{instance}/them/proj.git")])
                .output()
                .expect("git runs");
            assert!(!out.status.success(), "no server here hosts a repository");
            let asked = std::fs::read_to_string(&asked).unwrap_or_default();
            (reached.load(Ordering::SeqCst), asked)
        };
        let elsewhere_host = format!("host=127.0.0.1:{elsewhere}");
        let follow_all = "[http]\n\tfollowRedirects = true\n";

        // The leak itself, so the test is known to see it: without gea's settings git follows
        // the redirect and hands the other host's password over.
        for user in ["", follow_all] {
            let (hits, asked) = run(&[], user);
            assert!(hits > 0, "git's own handling follows the redirect ({user:?})");
            assert!(asked.contains(&elsewhere_host), "{asked:?}");
        }

        let roots = TrustedRoots::for_instance(&format!("http://127.0.0.1:{instance}"), insecure());
        for user in ["", follow_all] {
            let (hits, asked) = run(&roots.git_args(), user);
            assert_eq!(hits, 0, "the redirect was followed ({user:?})");
            assert!(!asked.contains(&elsewhere_host), "{asked:?}");
        }
    }

    /// An instance at `127.0.0.1` that redirects every request to another port, which nothing
    /// may reach. Answers the instance's port.
    #[cfg(unix)]
    fn redirecting_instance() -> u16 {
        let (elsewhere, _) = serve(|_| {
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        });
        serve(move |path| {
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{elsewhere}{path}\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
        })
        .0
    }

    /// The hint a failed git command carries, from a real git run by [`super::super::GitCli`].
    #[cfg(unix)]
    fn hint_after(roots: TrustedRoots, argv: &[&str], io: super::super::GitIo) -> Option<String> {
        use super::super::GitCtx;
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let git = super::super::GitCli::in_dir(scratch.path()).with_trusted_roots(roots);
        let argv: Vec<std::ffi::OsString> = argv.iter().map(Into::into).collect();
        let err = git.checked(&argv, io).expect_err("nothing here hosts a repository");
        err.ctx.hint.clone()
    }

    /// Bug this prevents: with certificate checks off, a clone or fetch failing on a redirect
    /// git no longer follows — a renamed repository, `http` to `https` — with nothing but git's
    /// "returned error: 302" to go on. The hint says why and what to do, whether git's output
    /// was captured or went straight to the terminal (where gea never sees it, and the failed
    /// subcommand alone decides).
    #[cfg(unix)]
    #[test]
    fn a_redirect_git_did_not_follow_says_why() {
        use super::super::GitIo;
        let instance = redirecting_instance();
        let url = format!("http://127.0.0.1:{instance}/them/proj.git");
        let off =
            || TrustedRoots::for_instance(&format!("http://127.0.0.1:{instance}"), insecure());

        let captured = hint_after(off(), &["ls-remote", &url], GitIo::Capture).expect("a hint");
        assert!(captured.starts_with("the server answered with a redirect"), "{captured}");
        assert!(captured.contains("git remote set-url"), "{captured}");
        assert!(captured.contains("certificate checks are off"), "{captured}");

        let inherited = hint_after(off(), &["ls-remote", &url], GitIo::Inherit).expect("a hint");
        assert!(inherited.contains("returned error: 302"), "{inherited}");
        // gea never saw git's words, so the hint claims nothing before its condition.
        assert!(inherited.starts_with("if git reported"), "{inherited}");
        assert!(!inherited.contains(". The server"), "{inherited}");
        assert!(inherited.contains("git remote set-url"), "{inherited}");

        // Checks on: git followed the redirect itself, and there is nothing to explain.
        let on = TrustedRoots::for_instance(
            &format!("http://127.0.0.1:{instance}"),
            GitTls { ca_file: Some("/ca.pem".into()), ..GitTls::default() },
        );
        assert_eq!(hint_after(on, &["ls-remote", &url], GitIo::Capture), None);
    }

    /// Bug this prevents: the hint blaming gea's relaxed checks for a redirect on a remote they
    /// never covered — another host, or an instance URL outside the trusted roots. A remote
    /// named instead of a URL is looked up, as git would.
    #[cfg(unix)]
    #[test]
    fn the_redirect_hint_is_only_for_a_remote_under_a_trusted_root() {
        use super::super::{GitCtx, GitIo};
        let instance = redirecting_instance();
        let url = format!("http://127.0.0.1:{instance}/them/proj.git");
        let elsewhere = || TrustedRoots::for_instance("http://127.0.0.1:9/", insecure());
        assert_eq!(hint_after(elsewhere(), &["ls-remote", &url], GitIo::Capture), None);
        assert_eq!(hint_after(elsewhere(), &["ls-remote", &url], GitIo::Inherit), None);

        // `fetch origin`, `origin` being the instance: the remote's URL decides.
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let plain = super::super::GitCli::in_dir(scratch.path());
        plain.run(&["init", "-q"]).expect("git init");
        plain.run(&["remote", "add", "origin", &url]).expect("a remote");
        let roots = TrustedRoots::for_instance(&format!("http://127.0.0.1:{instance}"), insecure());
        let git = super::super::GitCli::in_dir(scratch.path()).with_trusted_roots(roots);
        let argv: Vec<std::ffi::OsString> = ["fetch", "origin"].iter().map(Into::into).collect();
        let err = git.checked(&argv, GitIo::Inherit).expect_err("redirected");
        assert!(err.ctx.hint.as_deref().is_some_and(|h| h.contains("set-url")), "{err:?}");
    }

    /// Bug this prevents: the hint's remote looked up by its raw `remote.<name>.url`, so a
    /// remote rewritten by `insteadOf` (or a push by `pushInsteadOf`), or a bare `fetch` on a
    /// branch tracking another remote, was judged by a URL git never used.
    #[cfg(unix)]
    #[test]
    fn the_hint_judges_the_url_git_actually_used() {
        use super::super::{GitCtx, GitIo};
        let instance = redirecting_instance();
        let base = format!("http://127.0.0.1:{instance}/");
        let roots = || TrustedRoots::for_instance(&base, insecure());
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let plain = super::super::GitCli::in_dir(scratch.path());
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", &format!("url.{base}.insteadOf"), "inst:"],
            &["config", &format!("url.{base}.pushInsteadOf"), "pushto:"],
            &["remote", "add", "origin", "https://elsewhere.invalid/o/r.git"],
            &["remote", "add", "up", "inst:them/proj.git"],
            // `pushInsteadOf` rewrites a remote's url for a push; a `pushurl` gets `insteadOf`.
            &["remote", "add", "pushy", "pushto:them/proj.git"],
            &["remote", "add", "split", "https://elsewhere.invalid/o/r.git"],
            &["config", "remote.split.pushurl", "inst:them/proj.git"],
            &["config", "branch.main.remote", "up"],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.org",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "x",
            ],
        ] {
            plain.run(args).expect("set up the clone");
        }
        let git = super::super::GitCli::in_dir(scratch.path()).with_trusted_roots(roots());
        let hint_for = |args: &[&str]| {
            let argv: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
            git.checked(&argv, GitIo::Inherit).expect_err("nothing hosts it").ctx.hint.clone()
        };
        assert!(hint_for(&["fetch", "up"]).is_some(), "insteadOf applied");
        assert!(hint_for(&["fetch"]).is_some(), "the branch's remote, not origin");
        assert!(hint_for(&["fetch", "origin"]).is_none(), "another host");
        assert!(hint_for(&["push", "pushy", "main"]).is_some(), "pushInsteadOf");
        assert!(hint_for(&["push", "split", "main"]).is_some(), "the pushurl, not the url");
        assert!(hint_for(&["fetch", "split"]).is_none(), "a fetch uses the url");
        assert!(hint_for(&["ls-remote", "inst:them/proj.git"]).is_some(), "a rewritten URL");
    }

    /// Bug this prevents: a refused instance root said at start-up, on every command, whether
    /// or not git ran — and in one sentence for every reason. It is said when a network git
    /// command is about to run, with the reason, and never for a local one.
    #[cfg(unix)]
    #[test]
    fn a_refused_root_is_announced_when_network_git_runs_with_its_reason() {
        use super::super::{GitCtx, GitIo};
        let told = Arc::new(Mutex::new(Vec::new()));
        let sink = told.clone();
        let roots = TrustedRoots::for_instance("https://h/a=b/", insecure())
            .on_refusal(move |why| sink.lock().expect("lock").push(why.clone()));
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let git = super::super::GitCli::in_dir(scratch.path()).with_trusted_roots(roots);
        let _ = git.try_run(&["rev-parse", "--git-dir"]);
        assert!(told.lock().expect("lock").is_empty(), "a local command says nothing");
        let argv: Vec<std::ffi::OsString> =
            ["ls-remote", "http://127.0.0.1:9/o/r.git"].iter().map(Into::into).collect();
        let _ = git.exec(&argv, GitIo::Capture);
        assert_eq!(*told.lock().expect("lock"), [RootRefusal::PathHasEquals]);

        assert_eq!(
            TrustedRoots::for_instance("https://*.example.org", insecure()).instance_root_refusal(),
            Some(&RootRefusal::HostRejected { host: "*.example.org".into() })
        );
    }

    /// Only an `https` clone URL on another host is worth a note: over `http` there is no
    /// certificate to check, so nothing changes for git.
    #[test]
    fn another_host_is_reported_only_for_an_https_clone_url() {
        let off = TrustedRoots::for_instance("https://git.example.org", insecure());
        assert_eq!(
            off.learn_from_clone_url("http://git.internal/them/proj.git", "them/proj"),
            Learned::Nothing
        );
        assert!(matches!(
            off.learn_from_clone_url("https://git.internal/them/proj.git", "them/proj"),
            Learned::OtherHost { .. }
        ));
    }

    /// git's urlmatch keeps a host's trailing dot: `h.` and `h` are two hosts to it, so a
    /// remote is covered only where git would apply the root's settings.
    #[test]
    fn coverage_compares_hosts_as_git_does() {
        let dotted = TrustedRoots::for_instance("https://git.example.org.", insecure());
        assert!(dotted.covers("https://GIT.example.org./o/r.git"));
        assert!(!dotted.covers("https://git.example.org/o/r.git"));
        let plain = TrustedRoots::for_instance("https://git.example.org", insecure());
        assert!(!plain.covers("https://git.example.org./o/r.git"));
    }

    #[test]
    fn a_url_is_covered_only_under_a_root() {
        let roots = TrustedRoots::for_instance("https://git.example.org/sub", insecure());
        for url in [
            "https://git.example.org/sub/o/r.git",
            "https://GIT.example.org:443/sub/o/r.git",
            "https://bot:tok@git.example.org/sub/o/r.git",
        ] {
            assert!(roots.covers(url), "{url}");
        }
        for url in [
            "https://git.example.org/other/o/r.git",
            "https://git.example.org/subway/o/r.git",
            "http://git.example.org/sub/o/r.git",
            "https://git.example.org:3000/sub/o/r.git",
            "https://elsewhere.example/sub/o/r.git",
            "git@git.example.org:sub/o/r.git",
        ] {
            assert!(!roots.covers(url), "{url}");
        }
    }

    /// Only a network command, and with git's words captured only a redirect, gets the hint.
    #[cfg(unix)]
    #[test]
    fn other_git_failures_get_no_redirect_hint() {
        use super::super::GitIo;
        let (not_found, _) = serve(|_| {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
        });
        let root = format!("http://127.0.0.1:{not_found}");
        let off = || TrustedRoots::for_instance(&root, insecure());
        let url = format!("{root}/them/proj.git");
        assert_eq!(hint_after(off(), &["ls-remote", &url], GitIo::Capture), None, "a 404");
        assert_eq!(hint_after(off(), &["rev-parse", "HEAD"], GitIo::Inherit), None, "local");
    }
}
