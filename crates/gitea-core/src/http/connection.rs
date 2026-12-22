//! [`Connection`]: everything about *how* to reach one instance that is not the credential.
//!
//! Certificate checks ([`TlsPolicy`]), extra trusted roots (`ca_file`), a client identity
//! (`client_cert`, `client_key`), extra headers, the stall timeout (`http_timeout`), and the same
//! TLS settings as git needs them ([`GitTls`]). Every client the binary builds for an instance —
//! API, web, and the git processes — takes one, so a setting can never reach one of them and not
//! the others.
//!
//! # reqwest 0.13 names
//!
//! Recorded because they changed across releases: extra roots are
//! `ClientBuilder::tls_certs_merge` (`add_root_certificate` is deprecated), parsed with
//! `Certificate::from_pem_bundle`; the client identity is `Identity::from_pem` (one buffer holding
//! the certificate chain and an unencrypted PKCS#8, PKCS#1 or SEC1 key) given to
//! `ClientBuilder::identity`; certificate checks off is `tls_danger_accept_invalid_certs`;
//! redirects are `ClientBuilder::redirect(redirect::Policy)`. The stall timeout is none of these:
//! the transport keeps it ([`ReqwestTransport`](super::transport::ReqwestTransport)), because
//! `ClientBuilder::read_timeout` runs while a body is being sent and cuts off a moving upload.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use http::{HeaderMap, HeaderName, HeaderValue};
use zeroize::Zeroizing;

use crate::config::{
    Env, HeaderValueSpec, HostKey, Insecure, InstanceKey, InstanceSettings, PemPath,
};
use crate::context::git::GitTls;
use crate::error::{Error, ErrorKind, Result, WarningFix, usage};
use crate::types::HttpTimeout;

/// Why certificate checks are off, so the warning can name what to undo.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InsecureSource {
    /// `--insecure-skip-tls-verify`, for this one command.
    Flag,
    /// `insecure = true` on the host's entry in `hosts.toml`.
    Setting { host: HostKey },
}

/// Whether the production transport verifies TLS certificates.
///
/// # Why this exists at all
///
/// The honest answer to a self-signed certificate is to trust the instance's CA — in the
/// operating system's store, or with `ca_file` on the host — and that stays the advice. But "I am
/// standing up a Gitea instance on my laptop behind a certificate I generated ten seconds ago" is
/// a real first-five-minutes experience, and a client that cannot be talked into connecting sends
/// people to `curl`.
///
/// # Why it is not a `bool`
///
/// A named variant is greppable, and the variant says *why* verification is off, so the warning
/// can name the flag or the setting that turned it off.
///
/// This disables verification **entirely**, including hostname checking: anything on the path
/// can read the token. It is never a default and never inferred.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TlsPolicy {
    /// Verify certificates against the system's roots and any `ca_file`. Always the default.
    #[default]
    Verify,
    /// Accept any certificate, valid or not. See the warning above.
    AcceptInvalidCerts(InsecureSource),
}

impl TlsPolicy {
    /// Whether certificate checks are off.
    pub fn accepts_invalid_certs(&self) -> bool {
        matches!(self, Self::AcceptInvalidCerts(_))
    }
}

/// The inputs to [`Connection::resolve`], gathered by the binary.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConnectionSpec<'a> {
    /// The host the settings belong to, named in errors and warnings. `None` for a connection
    /// to no configured host (`gea nodeinfo` against an arbitrary URL).
    pub host: Option<&'a HostKey>,
    /// `--insecure-skip-tls-verify`.
    pub flag_insecure: bool,
    /// The host's settings; `None` for an unconfigured host.
    pub settings: Option<&'a InstanceSettings>,
    /// `http_timeout` for the host.
    pub timeout: HttpTimeout,
}

/// Something worth saying about a connection that still works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionWarning {
    /// A header's value is `$NAME` and the variable is unset or empty, so it is not sent.
    EnvHeaderUnset { host: String, header: String, var: String },
}

impl From<ConnectionWarning> for ErrorKind {
    /// The warning as the one shape every warning takes, its fix typed.
    fn from(w: ConnectionWarning) -> Self {
        match w {
            ConnectionWarning::EnvHeaderUnset { host, header, var } => ErrorKind::Warning {
                problem: format!("header {header} for {host} is not sent: ${var} is not set"),
                fix: WarningFix::SetOrDropHeader { var, header, host },
            },
        }
    }
}

/// How to reach one instance. Cheap to clone (`Arc`s inside). See the module docs.
#[derive(Clone, Default)]
pub struct Connection {
    tls: TlsPolicy,
    roots: Arc<[reqwest::Certificate]>,
    identity: Option<Arc<reqwest::Identity>>,
    headers: Arc<HeaderMap>,
    read_timeout: Option<Duration>,
    git: GitTls,
}

impl fmt::Debug for Connection {
    /// Names and counts only: never a header value or key material.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("tls", &self.tls)
            .field("roots", &self.roots.len())
            .field("identity", &self.identity.is_some())
            .field("headers", &self.header_names().map(HeaderName::as_str).collect::<Vec<_>>())
            .field("read_timeout", &self.read_timeout)
            .finish()
    }
}

impl Connection {
    /// Read the PEM files and resolve `$NAME` header values. An unset variable drops its header
    /// with a warning; an unreadable or unparsable file, or a header the configuration may not
    /// carry, is [`ErrorKind::ConnectionSetting`].
    pub fn resolve(
        spec: ConnectionSpec<'_>,
        env: &dyn Env,
    ) -> Result<(Self, Vec<ConnectionWarning>)> {
        let host_name = spec.host.map_or_else(String::new, HostKey::to_string);
        let defaults = InstanceSettings::default();
        let settings = spec.settings.unwrap_or(&defaults);
        let fail = |key: InstanceKey, path: Option<&PemPath>, reason: String| {
            Error::new(ErrorKind::ConnectionSetting {
                host: host_name.clone(),
                key,
                path: path.map(|p| p.as_path().to_owned()),
                reason,
            })
        };

        let tls = if spec.flag_insecure {
            TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag)
        } else {
            match (settings.insecure, spec.host) {
                (Insecure::SkipVerification, Some(host)) => {
                    TlsPolicy::AcceptInvalidCerts(InsecureSource::Setting { host: host.clone() })
                }
                (Insecure::SkipVerification, None) | (Insecure::Verify, _) => TlsPolicy::Verify,
            }
        };

        let roots: Arc<[reqwest::Certificate]> = match &settings.ca_file {
            Some(ca) => load_roots(ca.as_path())
                .map_err(|reason| fail(InstanceKey::CaFile, Some(ca), reason))?
                .into(),
            None => Arc::new([]),
        };

        let identity = match (&settings.client_cert, &settings.client_key) {
            (Some(cert), key) => Some(Arc::new(
                load_identity(cert.as_path(), key.as_ref().map(PemPath::as_path)).map_err(|e| {
                    match e.key {
                        InstanceKey::ClientKey => fail(e.key, key.as_ref(), e.reason),
                        _ => fail(InstanceKey::ClientCert, Some(cert), e.reason),
                    }
                })?,
            )),
            (None, Some(key)) => {
                return Err(fail(
                    InstanceKey::ClientKey,
                    Some(key),
                    "client_key is set without client_cert".to_owned(),
                ));
            }
            (None, None) => None,
        };

        let mut headers = HeaderMap::new();
        let mut warnings = Vec::new();
        for (key, spec_value) in settings.headers.iter() {
            key.check().map_err(|e| fail(InstanceKey::Headers, None, e.to_string()))?;
            let name = HeaderName::from_bytes(key.as_str().as_bytes())
                .map_err(|e| fail(InstanceKey::Headers, None, e.to_string()))?;
            let text = match spec_value {
                HeaderValueSpec::Literal(v) => Zeroizing::new(v.clone()),
                HeaderValueSpec::Env(var) => match env.get(var.as_str()) {
                    Some(v) => Zeroizing::new(v),
                    None => {
                        warnings.push(ConnectionWarning::EnvHeaderUnset {
                            host: host_name.clone(),
                            header: key.to_string(),
                            var: var.as_str().to_owned(),
                        });
                        continue;
                    }
                },
            };
            let mut value = HeaderValue::from_str(&text).map_err(|_| {
                fail(
                    InstanceKey::Headers,
                    None,
                    format!("the value of {key} is not a valid header value"),
                )
            })?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }

        let insecure =
            if tls.accepts_invalid_certs() { Insecure::SkipVerification } else { Insecure::Verify };
        let git = GitTls::for_settings(settings, insecure);

        let conn = Self {
            tls,
            roots,
            identity,
            headers: Arc::new(headers),
            read_timeout: spec.timeout.get(),
            git,
        };
        Ok((conn, warnings))
    }

    /// A connection with `tls` and nothing else, for tests of the transport.
    #[cfg(test)]
    pub(crate) fn with_tls(tls: TlsPolicy) -> Self {
        let git = GitTls {
            insecure: if tls.accepts_invalid_certs() {
                Insecure::SkipVerification
            } else {
                Insecure::Verify
            },
            ..GitTls::default()
        };
        Self { tls, git, ..Self::default() }
    }

    /// Certificate checks, and why they are off when they are.
    pub fn tls(&self) -> &TlsPolicy {
        &self.tls
    }

    /// The same settings as git needs them.
    pub fn git(&self) -> &GitTls {
        &self.git
    }

    /// The configured headers' names, for `--debug` and for stripping on a cross-origin
    /// redirect; never their values.
    pub fn header_names(&self) -> impl Iterator<Item = &HeaderName> {
        self.headers.keys()
    }

    /// Whether a client identity is configured.
    pub fn has_identity(&self) -> bool {
        self.identity.is_some()
    }

    /// The stall timeout, if any: how long a request may go with nothing moving in either
    /// direction (`http_timeout`).
    pub fn read_timeout(&self) -> Option<Duration> {
        self.read_timeout
    }

    /// Apply the TLS settings to a reqwest builder. Not the stall timeout, which the transport
    /// keeps ([`ReqwestTransport`](super::transport::ReqwestTransport)): reqwest's
    /// `read_timeout` is one timer that sending a body does not reset, so it cut off an upload
    /// that kept moving.
    ///
    /// The one way a client is built from a connection, so each is refused an `https://` proxy
    /// the host's own TLS settings would reach ([`Connection::through_proxy`]). `target` is the
    /// instance's address; a client without one could be sent anywhere, so for it any `https://`
    /// proxy counts.
    pub(crate) fn configure(
        &self,
        b: reqwest::ClientBuilder,
        target: Option<&reqwest::Url>,
    ) -> Result<reqwest::ClientBuilder> {
        // Read only when there is something of the host's own to keep from a proxy.
        if !self.own_tls().is_empty() {
            let proxies = Proxies::from_system();
            match target {
                Some(target) => self.through_proxy(target, &proxies)?,
                None => {
                    if let Ok(anywhere) = reqwest::Url::parse("https://gea.invalid/") {
                        self.through_proxy(&anywhere, &proxies)?;
                    }
                }
            }
        }
        let mut b = b.tls_certs_merge(self.roots.iter().cloned());
        if let Some(id) = &self.identity {
            b = b.identity(id.as_ref().clone());
        }
        if self.tls.accepts_invalid_certs() {
            b = b.tls_danger_accept_invalid_certs(true);
        }
        Ok(b)
    }

    /// The TLS settings of the host's own this connection has, by name.
    fn own_tls(&self) -> Vec<&'static str> {
        let mut own = Vec::new();
        if !self.roots.is_empty() {
            own.push("ca_file");
        }
        if self.identity.is_some() {
            own.push("client_cert");
        }
        if self.tls.accepts_invalid_certs() {
            own.push(match self.tls {
                TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag) => "--insecure-skip-tls-verify",
                _ => "insecure",
            });
        }
        own
    }

    /// Refuse `target` when `proxies` send it through an `https://` proxy and this connection has
    /// TLS settings of the host's own. reqwest makes the TLS connection to such a proxy with the
    /// client's TLS settings, so the host's client certificate would go to the proxy, and the
    /// proxy's certificate be checked against the host's CA, or not at all.
    ///
    /// The proxy is the one reqwest's own matcher picks (`hyper-util`'s, which reqwest's
    /// `system-proxy` uses), so the two read the address alike. One set for `target` that it
    /// cannot read is refused too, rather than taken for no proxy: fail closed.
    pub(crate) fn through_proxy(&self, target: &reqwest::Url, proxies: &Proxies) -> Result<()> {
        let own = self.own_tls();
        if own.is_empty() {
            return Ok(());
        }
        let host = target.host_str().unwrap_or_default();
        let refused = |what: String| {
            usage(what).with_hint(format!(
                "reach {host} directly with NO_PROXY={host}, or use an http:// proxy, whose \
                 connection to {host} is still TLS end to end"
            ))
        };
        // An `http` instance is the same instance once it moves to https (`InstanceScope`), and
        // goes through whatever proxy is set for https then: both are checked.
        let mut forms = vec![target.clone()];
        if target.scheme() == "http" {
            let mut upgraded = target.clone();
            if upgraded.set_scheme("https").is_ok() {
                forms.push(upgraded);
            }
        }
        for form in &forms {
            // Read as the client sends it; one that cannot be is refused, not let through.
            let Ok(uri) = form.as_str().parse::<http::Uri>() else {
                return Err(refused(format!(
                    "{host}'s address cannot be read to tell whether a proxy would carry its {}",
                    own.join(" and ")
                )));
            };
            self.through_one(host, &uri, proxies, &own, &refused)?;
        }
        Ok(())
    }

    /// [`Connection::through_proxy`] for one form of the address.
    fn through_one(
        &self,
        host: &str,
        uri: &http::Uri,
        proxies: &Proxies,
        own: &[&'static str],
        refused: &dyn Fn(String) -> Error,
    ) -> Result<()> {
        match proxies.matcher.intercept(uri) {
            Some(proxy) if proxy.uri().scheme_str() == Some("https") => {
                let shown = crate::http::redact::url(&proxy.uri().to_string()).into_owned();
                Err(refused(format!(
                    "{host} would be reached through the https proxy {shown}, and its {} would \
                     apply to the proxy's TLS connection too",
                    own.join(" and ")
                )))
            }
            Some(_) => Ok(()),
            None => match proxies.unread_for(uri) {
                Some(raw) => Err(refused(format!(
                    "the proxy address set for {host}, {}, cannot be read, so whether {host}'s \
                     {} would reach it cannot be told",
                    crate::http::redact::url(raw),
                    own.join(" and ")
                ))),
                None => Ok(()),
            },
        }
    }

    /// Add the configured headers. A header already in `headers` is replaced: call this after
    /// the credential and before the request's own headers, so a `-H` on `gea api` still wins.
    pub(crate) fn apply_headers(&self, headers: &mut HeaderMap) {
        for (name, value) in self.headers.iter() {
            headers.insert(name.clone(), value.clone());
        }
    }
}

/// The proxies the HTTP client would use, as it reads them, and the addresses set for them.
pub(crate) struct Proxies {
    matcher: hyper_util::client::proxy::matcher::Matcher,
    /// `ALL_PROXY`, `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, as set.
    all: String,
    http: String,
    https: String,
    no: String,
}

impl Proxies {
    /// What reqwest's `system-proxy` reads: the environment, then the system's settings.
    pub(crate) fn from_system() -> Self {
        let first =
            |names: [&str; 2]| names.iter().find_map(|n| std::env::var(n).ok()).unwrap_or_default();
        Self {
            matcher: hyper_util::client::proxy::matcher::Matcher::from_system(),
            all: first(["ALL_PROXY", "all_proxy"]),
            http: first(["HTTP_PROXY", "http_proxy"]),
            https: first(["HTTPS_PROXY", "https_proxy"]),
            no: first(["NO_PROXY", "no_proxy"]),
        }
    }

    /// As `ALL_PROXY`, `HTTPS_PROXY` and `NO_PROXY` would set them.
    #[cfg(test)]
    pub(crate) fn of(all: &str, https: &str, no: &str) -> Self {
        let matcher = hyper_util::client::proxy::matcher::Matcher::builder()
            .all(all.to_owned())
            .https(https.to_owned())
            .no(no.to_owned())
            .build();
        Self {
            matcher,
            all: all.to_owned(),
            http: String::new(),
            https: https.to_owned(),
            no: no.to_owned(),
        }
    }

    /// The address set for `target` that the matcher could not read, when `NO_PROXY` does not
    /// leave `target` out: what the client would make of it cannot be told.
    fn unread_for(&self, target: &http::Uri) -> Option<&str> {
        let specific = if target.scheme_str() == Some("https") { &self.https } else { &self.http };
        let set = [specific, &self.all].into_iter().find(|v| !v.trim().is_empty())?;
        let excluded = hyper_util::client::proxy::matcher::Matcher::builder()
            .all("http://gea.invalid".to_owned())
            .no(self.no.clone())
            .build()
            .intercept(target)
            .is_none();
        (!excluded).then_some(set.as_str())
    }
}

/// The certificates in a PEM bundle, or why there are none.
pub fn load_roots(path: &Path) -> std::result::Result<Vec<reqwest::Certificate>, String> {
    let pem = std::fs::read(path).map_err(|e| format!("cannot read it: {e}"))?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem)
        .map_err(|e| format!("it is not a PEM certificate bundle: {e}"))?;
    if certs.is_empty() {
        return Err("it holds no PEM certificate".to_owned());
    }
    Ok(certs)
}

/// Why a client certificate and key make no identity, and which setting is at fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityError {
    /// The setting whose file is at fault.
    pub key: InstanceKey,
    /// Why, said of that file.
    pub reason: String,
    /// What kind of failure: a key that does not fit the certificate, or a file that could not
    /// be used at all.
    pub fault: IdentityFault,
}

/// What kind of failure an [`IdentityError`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityFault {
    /// Both files read and parse, but the key does not belong to the certificate: what a
    /// certificate renewed in place does to the key stored for the old one.
    Mismatch,
    /// A file could not be read, is encrypted, or is not PEM.
    Unusable,
}

/// A client identity from a certificate file and, when given, a separate key file. The error
/// names which of the two settings is at fault, and whether the key merely does not fit.
pub fn load_identity(
    cert: &Path,
    key: Option<&Path>,
) -> std::result::Result<reqwest::Identity, IdentityError> {
    let unusable = |key: InstanceKey, reason: String| IdentityError {
        key,
        reason,
        fault: IdentityFault::Unusable,
    };
    let read = |k: InstanceKey, p: &Path| {
        std::fs::read(p)
            .map(Zeroizing::new)
            .map_err(|e| unusable(k, format!("cannot read it: {e}")))
    };
    let mut pem = read(InstanceKey::ClientCert, cert)?;
    let key_owner = match key {
        Some(key) => {
            let key_pem = read(InstanceKey::ClientKey, key)?;
            pem.push(b'\n');
            pem.extend_from_slice(&key_pem);
            InstanceKey::ClientKey
        }
        None => InstanceKey::ClientCert,
    };
    if pem.windows(b"ENCRYPTED".len()).any(|w| w == b"ENCRYPTED") {
        return Err(unusable(
            key_owner,
            "the key is encrypted, and rustls needs an unencrypted PEM key; convert it with: \
             openssl pkey -in key.pem -out key-plain.pem"
                .to_owned(),
        ));
    }
    let identity = reqwest::Identity::from_pem(&pem).map_err(|e| {
        unusable(key_owner, format!("it is not a PEM certificate with its private key: {e}"))
    })?;
    // Parsing does not check that the key belongs to the certificate; building a TLS
    // configuration does, and costs no I/O.
    reqwest::Client::builder().tls_certs_only([]).identity(identity.clone()).build().map_err(
        |e| IdentityError {
            key: key_owner,
            reason: format!("the key does not fit the certificate: {e}"),
            fault: IdentityFault::Mismatch,
        },
    )?;
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MapEnv, PemPath};

    pub(crate) const CA: &str = include_str!("../../tests/fixtures/tls/ca.pem");
    pub(crate) const CLIENT: &str = include_str!("../../tests/fixtures/tls/client.pem");
    pub(crate) const CLIENT_KEY: &str = include_str!("../../tests/fixtures/tls/client.key");

    fn host() -> HostKey {
        HostKey::parse("git.example.org").unwrap()
    }

    fn file(dir: &tempfile::TempDir, name: &str, text: &str) -> PemPath {
        std::fs::write(dir.path().join(name), text).unwrap();
        PemPath::resolve(Path::new(name), dir.path()).unwrap()
    }

    fn resolve(
        settings: &InstanceSettings,
        flag: bool,
    ) -> Result<(Connection, Vec<ConnectionWarning>)> {
        let host = host();
        let spec = ConnectionSpec {
            host: Some(&host),
            flag_insecure: flag,
            settings: Some(settings),
            timeout: HttpTimeout::NONE,
        };
        Connection::resolve(spec, &MapEnv::new().with("PRESENT", "v"))
    }

    /// Bug this prevents: a host's CA, client certificate or `insecure` used for the TLS of an
    /// `https://` proxy in front of it as well (reqwest gives the proxy the client's TLS
    /// settings): the client certificate handed to the proxy, and the proxy's own certificate
    /// trusted on the instance's CA, or not checked at all.
    #[test]
    fn an_https_proxy_is_refused_when_the_host_has_tls_settings() {
        let dir = tempfile::tempdir().unwrap();
        let target = reqwest::Url::parse("https://git.example.org/api/v1").unwrap();
        let https = || Proxies::of("https://u:pw@proxy.example:3128", "", "");
        let plain = Proxies::of("http://proxy.example:3128", "", "");
        let skip = Proxies::of("https://proxy.example:3128", "", "git.example.org");
        let ca = InstanceSettings { ca_file: Some(file(&dir, "ca.pem", CA)), ..Default::default() };
        let cert = InstanceSettings {
            client_cert: Some(file(&dir, "client.pem", CLIENT)),
            client_key: Some(file(&dir, "client.key", CLIENT_KEY)),
            ..Default::default()
        };
        let insecure =
            InstanceSettings { insecure: Insecure::SkipVerification, ..Default::default() };
        for (settings, setting) in
            [(&ca, "ca_file"), (&cert, "client_cert"), (&insecure, "insecure")]
        {
            let (c, _) = resolve(settings, false).unwrap();
            let e = c.through_proxy(&target, &https()).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            let said = format!("{e}\n{}", e.ctx.hint.clone().unwrap_or_default());
            assert!(said.contains(setting), "{setting}: {said}");
            assert!(said.contains("NO_PROXY=git.example.org"), "{said}");
            assert!(!said.contains("pw@"), "the proxy's password: {said}");
            c.through_proxy(&target, &plain).expect("an http proxy");
            c.through_proxy(&target, &skip).expect("a host the proxy is not for");
        }
        let (c, _) = resolve(&InstanceSettings::default(), false).unwrap();
        c.through_proxy(&target, &https()).expect("nothing of the host's own");
        let (c, _) = resolve(&InstanceSettings::default(), true).unwrap();
        c.through_proxy(&target, &https()).expect_err("--insecure-skip-tls-verify");
    }

    /// Bug this prevents: an instance saved as `http://` reached through `HTTPS_PROXY` with its
    /// TLS settings once it moves to https, which counts as the same instance: the guard looked
    /// at `http://` alone, which that proxy is not for.
    #[test]
    fn an_http_instance_is_checked_for_its_move_to_https() {
        let insecure =
            InstanceSettings { insecure: Insecure::SkipVerification, ..Default::default() };
        let (c, _) = resolve(&insecure, false).unwrap();
        let proxies = Proxies::of("", "https://proxy.example:3128", "");
        for plain in ["http://git.example.org/api/v1", "http://git.example.org:3000/api/v1"] {
            let target = reqwest::Url::parse(plain).unwrap();
            c.through_proxy(&target, &proxies).expect_err(plain);
        }
    }

    /// The guard reads the instance's address as the HTTP client does (`reqwest::Url`, the same
    /// parse), so nothing passes it unread (fjo's guard read it another way). Any URL of
    /// printable ASCII reads as a `http::Uri` too, which is what the proxy matcher takes.
    #[test]
    fn every_printable_address_reads_as_the_matcher_takes_it() {
        for b in 0x20u8..0x7f {
            let c = b as char;
            let text = format!("https://git.example.org/a{c}b?c{c}d");
            if let Ok(url) = reqwest::Url::parse(&text) {
                assert!(url.as_str().parse::<http::Uri>().is_ok(), "{text}");
            }
        }
    }

    /// Bug this prevents (found in fjo): a proxy address the guard could not read let through,
    /// so whatever the HTTP client made of it went unchecked. The guard reads it as the client
    /// does, and refuses one neither can read rather than guess that it is not used.
    #[test]
    fn a_proxy_address_that_cannot_be_read_is_refused() {
        let target = reqwest::Url::parse("https://git.example.org/api/v1").unwrap();
        let insecure =
            InstanceSettings { insecure: Insecure::SkipVerification, ..Default::default() };
        let (c, _) = resolve(&insecure, false).unwrap();
        for unread in ["https://proxy.example:3128/a b", "https://bücher.example:3128"] {
            let e = c.through_proxy(&target, &Proxies::of("", unread, "")).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{unread}: {e}");
            assert!(e.to_string().contains("cannot be read"), "{unread}: {e}");
            // Not for this host: nothing goes through it.
            c.through_proxy(&target, &Proxies::of("", unread, "git.example.org"))
                .unwrap_or_else(|e| panic!("{unread}: {e}"));
        }
        // Read as the client reads it: an unreadable `HTTPS_PROXY` leaves `ALL_PROXY` in force.
        c.through_proxy(&target, &Proxies::of("http://proxy.example:3128", "https://a b", ""))
            .expect("the http one is used");
        let (plain, _) = resolve(&InstanceSettings::default(), false).unwrap();
        plain.through_proxy(&target, &Proxies::of("", "https://a b", "")).expect("nothing to give");
    }

    #[test]
    fn flag_beats_setting_and_names_its_source() {
        let settings =
            InstanceSettings { insecure: Insecure::SkipVerification, ..Default::default() };
        let (c, _) = resolve(&settings, true).unwrap();
        assert_eq!(c.tls(), &TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag));
        let (c, _) = resolve(&settings, false).unwrap();
        assert_eq!(
            c.tls(),
            &TlsPolicy::AcceptInvalidCerts(InsecureSource::Setting { host: host() })
        );
        assert_eq!(c.git().insecure, Insecure::SkipVerification);
        let (c, _) = resolve(&InstanceSettings::default(), false).unwrap();
        assert_eq!(c.tls(), &TlsPolicy::Verify);
        assert!(c.git().is_default());
    }

    #[test]
    fn an_unset_env_header_is_dropped_with_a_warning() {
        let mut settings = InstanceSettings::default();
        settings.headers.set("X-Here: $PRESENT".parse().unwrap());
        settings.headers.set("X-Gone: $ABSENT".parse().unwrap());
        let (c, warnings) = resolve(&settings, false).unwrap();
        let names: Vec<&str> = c.header_names().map(HeaderName::as_str).collect();
        assert_eq!(names, ["x-here"]);
        assert_eq!(warnings.len(), 1);
        let shown = crate::error::render::headline(&ErrorKind::from(warnings[0].clone()));
        assert!(shown.contains("$ABSENT") && shown.contains("x-gone"), "{shown}");
    }

    #[test]
    fn an_unreadable_ca_file_is_a_connection_setting_error_naming_the_host_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let ca = file(&dir, "ca.pem", CA);
        std::fs::remove_file(ca.as_path()).unwrap();
        let settings = InstanceSettings { ca_file: Some(ca), ..Default::default() };
        let e = resolve(&settings, false).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        match e.kind() {
            ErrorKind::ConnectionSetting { host, key, path, .. } => {
                assert_eq!(host, "git.example.org");
                assert_eq!(*key, InstanceKey::CaFile);
                assert!(path.as_ref().is_some_and(|p| p.ends_with("ca.pem")));
            }
            other => panic!("{other:?}"),
        }
        let not_pem = file(&dir, "junk.pem", "hello");
        let settings = InstanceSettings { ca_file: Some(not_pem), ..Default::default() };
        assert!(matches!(
            resolve(&settings, false).unwrap_err().kind(),
            ErrorKind::ConnectionSetting { .. }
        ));
    }

    #[test]
    fn a_key_inside_the_cert_file_is_used_when_client_key_is_unset() {
        let dir = tempfile::tempdir().unwrap();
        let both = file(&dir, "both.pem", &format!("{CLIENT}\n{CLIENT_KEY}"));
        let settings = InstanceSettings { client_cert: Some(both.clone()), ..Default::default() };
        let (c, _) = resolve(&settings, false).unwrap();
        assert!(c.has_identity());
        assert_eq!(c.git().client_cert.as_deref(), Some(both.as_path()));

        let cert_only = file(&dir, "cert.pem", CLIENT);
        let settings =
            InstanceSettings { client_cert: Some(cert_only.clone()), ..Default::default() };
        let e = resolve(&settings, false).unwrap_err();
        assert!(
            matches!(e.kind(), ErrorKind::ConnectionSetting { key: InstanceKey::ClientCert, .. }),
            "{e:?}"
        );

        let key = file(&dir, "key.pem", CLIENT_KEY);
        let settings = InstanceSettings {
            client_cert: Some(cert_only),
            client_key: Some(key),
            ..Default::default()
        };
        assert!(resolve(&settings, false).unwrap().0.has_identity());
    }

    #[test]
    fn an_encrypted_key_names_the_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let cert = file(&dir, "cert.pem", CLIENT);
        let key = file(
            &dir,
            "key.pem",
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
        );
        let settings = InstanceSettings {
            client_cert: Some(cert),
            client_key: Some(key),
            ..Default::default()
        };
        let e = resolve(&settings, false).unwrap_err();
        match e.kind() {
            ErrorKind::ConnectionSetting { key, reason, .. } => {
                assert_eq!(*key, InstanceKey::ClientKey);
                assert!(reason.contains("openssl pkey"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn debug_never_prints_header_values_or_key_material() {
        let dir = tempfile::tempdir().unwrap();
        let both = file(&dir, "both.pem", &format!("{CLIENT}\n{CLIENT_KEY}"));
        let mut settings = InstanceSettings { client_cert: Some(both), ..Default::default() };
        settings.headers.set("X-Secret: hunter2".parse().unwrap());
        let (c, _) = resolve(&settings, false).unwrap();
        let shown = format!("{c:?}");
        assert!(shown.contains("x-secret"), "{shown}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(!shown.contains("PRIVATE"), "{shown}");
    }
}
