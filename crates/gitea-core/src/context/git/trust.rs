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
//! Applying the settings to (2) adds no trust the configuration had not already given: the API
//! answer it comes from arrived over the very connection those settings were used for.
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
    /// `None` for anything that is not an `http(s)` URL.
    pub fn from_instance_url(url: &str) -> Option<Self> {
        let parsed = reqwest::Url::parse(url).ok()?;
        let path = parsed.path().trim_end_matches('/').trim_end_matches("/api/v1");
        Self::build(&parsed, path)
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
        Self::build(&parsed, prefix)
    }

    fn build(parsed: &reqwest::Url, path_prefix: &str) -> Option<Self> {
        if !matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
        let host = parsed.host_str()?;
        let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let prefix = path_prefix.trim_matches('/');
        let path = if prefix.is_empty() { String::new() } else { format!("{prefix}/") };
        Some(Self(format!("{}://{host}{port}/{path}", parsed.scheme())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The root's host name, lowercased.
    fn host(&self) -> Option<String> {
        reqwest::Url::parse(&self.0).ok()?.host_str().map(str::to_ascii_lowercase)
    }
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

    /// The `http.<root>.<setting>` keys and values for one root: `sslVerify`, `sslCAInfo`,
    /// `sslCert` and `sslKey`, as the settings ask. The CA and the client certificate go only to
    /// a root on the configured instance's own host (`home`): a learned `ROOT_URL` root naming
    /// another host gets no more than certificate checks off, so a client certificate is never
    /// presented to, and a private CA never trusted for, a host the user did not configure.
    pub fn settings_for(&self, root: &InstanceRoot, home: bool) -> Vec<(String, String)> {
        let key = self.client_key.as_ref().or(self.client_cert.as_ref());
        let mut out = Vec::new();
        let mut set = |name: &str, value: String| {
            out.push((http_key(root, name), value));
        };
        if !self.insecure.is_verify() {
            set("sslVerify", "false".to_owned());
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
}

impl TrustedRoots {
    /// The configured instance's root under `tls`; empty when `tls` asks for nothing.
    pub fn for_instance(instance_url: &str, tls: GitTls) -> Self {
        if tls.is_default() {
            return Self::default();
        }
        let home = reqwest::Url::parse(instance_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase));
        let roots = Self { tls: Arc::new(tls), home: Arc::new(home), roots: Arc::default() };
        if let Some(root) = InstanceRoot::from_instance_url(instance_url) {
            roots.add(root);
        }
        roots
    }

    /// Add `root`, once.
    pub fn add(&self, root: InstanceRoot) {
        let mut roots = self.lock();
        if !roots.contains(&root) {
            roots.push(root);
        }
    }

    /// Learn the instance's `ROOT_URL` root from a repository the API returned. A no-op on an
    /// empty set: with git's defaults there is nothing to extend.
    pub fn learn_from_clone_url(&self, clone_url: &str, full_name: &str) {
        if self.lock().is_empty() {
            return;
        }
        if let Some(root) = InstanceRoot::from_clone_url(clone_url, full_name) {
            self.add(root);
        }
    }

    /// The `-c` arguments for a git process: per root, `sslVerify=false`, `sslCAInfo`, `sslCert`
    /// and `sslKey`, as the settings ask.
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
        off.learn_from_clone_url("https://int:3000/them/proj.git", "them/proj");
        assert!(off.git_args().is_empty(), "verification on: nothing learned");

        let on = TrustedRoots::for_instance("https://git.example.org/api/v1", insecure());
        let shared = on.clone();
        on.learn_from_clone_url("https://int:3000/them/proj.git", "them/proj");
        on.learn_from_clone_url("https://int:3000/them/other.git", "them/other");
        assert_eq!(
            shared.git_args(),
            [
                "-c",
                "http.https://git.example.org/.sslVerify=false",
                "-c",
                "http.https://int:3000/.sslVerify=false"
            ],
            "shared between clones, each root once"
        );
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

    /// Bug this prevents: a client certificate presented to, or a private CA trusted for, a host
    /// the API merely named in a clone URL. Such a root gets certificate checks off when the
    /// instance has them off (as before), and nothing else.
    #[test]
    fn a_learned_root_on_another_host_gets_no_ca_or_client_cert() {
        let tls = GitTls {
            insecure: Insecure::SkipVerification,
            ca_file: Some("/ca.pem".into()),
            client_cert: Some("/c.pem".into()),
            ..GitTls::default()
        };
        let roots = TrustedRoots::for_instance("https://h", tls);
        roots.learn_from_clone_url("https://int:3000/them/proj.git", "them/proj");
        let args = roots.git_args();
        let other: Vec<&String> = args.iter().filter(|a| a.contains("int:3000")).collect();
        assert_eq!(other, ["http.https://int:3000/.sslVerify=false"], "{args:?}");
        assert!(args.iter().any(|a| a == "http.https://h/.sslCert=/c.pem"), "{args:?}");
    }
}
