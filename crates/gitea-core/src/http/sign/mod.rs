//! Signed API requests: HTTP signatures (draft-cavage) made with an SSH key, which Gitea accepts
//! in place of a token.
//!
//! # What Gitea checks (`services/auth/httpsign.go`)
//!
//! The `Signature` header is read by `httpsig.NewVerifier`; its `keyId` is the key's `SHA256:`
//! fingerprint, looked up among the account's SSH keys (no "verified" flag is needed). Only
//! `ssh-ed25519` (as ED25519) and `ssh-rsa` (as RSA-SHA256 or RSA-SHA512) keys verify; ECDSA never
//! does. The API's auth group runs OAuth2, then HTTP signatures, then Basic, so a request that
//! carries `Signature` and no token reaches the signature check.
//!
//! # What is signed, and what Gitea makes of it (`github.com/42wim/httpsig` v1.2, `verifying.go`)
//!
//! The verifier rebuilds the signing string from whichever headers the `headers` parameter
//! lists, so the client chooses what is covered. gea signs the strongest set Gitea can rebuild:
//! `(request-target) (created) (expires) host`, plus `digest` when the body is buffered. `gt`
//! signs the same without `host`.
//!
//! * `(request-target)` is `<method> <r.URL.Path>[?<r.URL.RawQuery>]` as the *server* sees the
//!   request: Go's `URL.Path` is percent-decoded, and Gitea strips its `ROOT_URL` sub-path
//!   before routing (itself with `USE_SUB_URL_PATH`, or the reverse proxy it expects in front
//!   otherwise). So the path signed is the decoded path with the instance's sub-path removed. A
//!   proxy that rewrites the path some other way makes every signature fail.
//! * `host` is the `Host` header as it arrived (`r.Host`), and nothing compares that with the
//!   instance's own address: it does **not** bind the signature to one instance. A proxy in front
//!   of Gitea must pass `Host` through unchanged (nginx's default
//!   `proxy_set_header Host $proxy_host` does not: set it to `$host`).
//! * `digest` is the SHA-512 of the body. Gitea signs over the header's *value* but never
//!   compares it with the body, so it protects nothing: whoever has the request can send another
//!   body with it. It is sent as `gt` sends it. A streamed body (an upload, a multipart form) is
//!   signed without one.
//! * `(created)` and `(expires)` (ten seconds later) limit replay: the verifier refuses a
//!   `created` more than ten seconds in the future and an `expires` more than ten seconds in the
//!   past, so a captured signature works for at most about twenty seconds, for the same method,
//!   path and query, with any body.
//!
//! * `sudo` and `x-gitea-otp` are covered whenever they are sent, since they change who the
//!   request acts as.
//!
//! # What a server can do with a signature it is sent
//!
//! Pass it on, with the `Host` it came with, to any other Gitea that has the same key on an
//! account, and act there as that account for that one method, path and query, within those
//! twenty seconds. So gea lets no server choose a path or query that is signed: a redirect is
//! signed only when it asks for the same again (see the transport's module documentation), a page
//! is asked for by number, never by the address a `Link` header gives, and no other address the
//! server wrote (an attachment's) is signed. What is left is the requests the user makes
//! themselves, which is why a login says to use a key that is on one instance only, and warns
//! when another saved host signs with the same key.
//!
//! The signature is made per attempt, after the URL and body are final, so a retry carries a
//! fresh `(created)`.
//!
//! SSH certificates (`x-ssh-certificate`, which needs `SSH_TRUSTED_USER_CA_KEYS` on the server)
//! are not supported yet.

pub mod agent;
pub mod key;

use std::fmt;

use http::{HeaderMap, HeaderName, HeaderValue, Method};
use sha2::{Digest as _, Sha512};

use crate::error::{Result, usage};
use crate::http::base64;

pub use agent::AgentSigner;
pub use key::FileSigner;

/// How long a signature is good for, as `gt` signs.
pub const EXPIRES_IN_SECS: i64 = 10;

/// Something that signs bytes as an SSH key would, for HTTP signatures.
pub trait SshSigner: Send + Sync {
    /// The key's `SHA256:` fingerprint, which Gitea looks the key up by.
    fn key_id(&self) -> &KeyId;
    /// The signature algorithm the key signs with.
    fn algorithm(&self) -> SigAlgorithm;
    /// The raw signature over `data` (not the SSH wire wrapping).
    fn sign(&self, data: &[u8]) -> Result<Vec<u8>>;
}

/// An SSH key's `SHA256:<base64>` fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyId(String);

impl KeyId {
    /// A fingerprint as typed: it must start `SHA256:`.
    pub fn parse(text: &str) -> Result<Self> {
        let t = text.trim();
        match t.strip_prefix("SHA256:") {
            Some(rest) if !rest.is_empty() => Ok(Self(t.to_owned())),
            _ => Err(usage(format!(
                "{t:?} is not a key fingerprint; expected SHA256:… as `ssh-add -l` prints it"
            ))),
        }
    }

    pub(crate) fn of(public: &ssh_key::PublicKey) -> Self {
        Self(public.fingerprint(ssh_key::HashAlg::Sha256).to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for KeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl serde::Serialize for KeyId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.0)
    }
}

impl<'de> serde::Deserialize<'de> for KeyId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// The algorithms Gitea verifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigAlgorithm {
    Ed25519,
    /// RSA PKCS#1 v1.5 over SHA-512, which ssh-agent makes as `rsa-sha2-512`.
    RsaSha512,
}

/// What a request looks like to the signer.
#[derive(Debug, Clone, Copy)]
pub struct SignTarget<'a> {
    pub method: &'a Method,
    /// `(request-target)`'s path and query as the server sees them: see [`request_target`].
    pub path_and_query: &'a str,
    /// The `Host` header the request carries: `host[:port]`, the port only when not the
    /// scheme's default.
    pub host: &'a str,
    pub body: BodyForDigest<'a>,
}

/// The body, when it can be digested.
#[derive(Debug, Clone, Copy)]
pub enum BodyForDigest<'a> {
    None,
    Buffered(&'a [u8]),
    /// Streamed from a file or stdin: signed without a digest.
    Streamed,
}

/// What the server will rebuild for `(request-target)` and `host`, for `url` on an instance
/// whose web root has the path `sub_path` (`/gitea`, or empty): the `Host` header, and the
/// percent-decoded path with the sub-path removed, then `?` and the raw query. See the module
/// docs. `None` for a URL that does not parse.
pub fn request_target(url: &str, sub_path: &str) -> Option<(String, String)> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = match parsed.port() {
        Some(port) => format!("{}:{port}", parsed.host_str()?),
        None => parsed.host_str()?.to_owned(),
    };
    let sub_path = sub_path.trim_end_matches('/');
    let path = parsed.path();
    let path = match path.strip_prefix(sub_path) {
        Some(rest) if !sub_path.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            if rest.is_empty() { "/" } else { rest }
        }
        _ => path,
    };
    let mut target = percent_decode(path);
    if let Some(q) = parsed.query() {
        target.push('?');
        target.push_str(q);
    }
    Some((host, target))
}

/// `%XX` decoded, as Go's `url.PathUnescape` reads a path (`+` stays `+`). A malformed escape is
/// kept as written; bytes that are not UTF-8 become U+FFFD, which no Gitea route name holds.
fn percent_decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (
            bytes[i],
            bytes.get(i + 1).copied().and_then(hex),
            bytes.get(i + 2).copied().and_then(hex),
        ) {
            (b'%', Some(hi), Some(lo)) => {
                out.push(u8::try_from(hi * 16 + lo).unwrap_or(b'?'));
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Add `Signature` (and `Digest` for a buffered body) to `headers`; created = `now`, expires
/// ten seconds later.
pub fn sign_request(
    signer: &dyn SshSigner,
    target: &SignTarget<'_>,
    now: jiff::Timestamp,
    headers: &mut HeaderMap,
) -> Result<()> {
    let created = now.as_second();
    let expires = created + EXPIRES_IN_SECS;
    // Besides the request line and the host: the headers that change what a request does or
    // who it acts as, whenever they are present (`Sudo`, `X-Gitea-OTP`), and the digest.
    let mut covered: Vec<(&'static str, String)> = Vec::new();
    for name in [SUDO, OTP] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            covered.push((name, v.trim().to_owned()));
        }
    }
    if let BodyForDigest::Buffered(bytes) = target.body {
        covered.push((DIGEST, format!("SHA-512={}", base64::encode(Sha512::digest(bytes)))));
    }
    let text = signing_string(target, created, expires, &covered);
    let signature = base64::encode(signer.sign(text.as_bytes())?);
    let mut names = String::from("(request-target) (created) (expires) host");
    for (name, _) in &covered {
        names.push(' ');
        names.push_str(name);
    }
    let value = format!(
        "keyId=\"{}\",algorithm=\"hs2019\",created={created},expires={expires},headers=\"{names}\",signature=\"{signature}\"",
        signer.key_id()
    );
    if let Some((_, d)) = covered.iter().find(|(n, _)| *n == DIGEST) {
        headers.insert(HeaderName::from_static(DIGEST), header_value(d)?);
    }
    let mut v = header_value(&value)?;
    v.set_sensitive(true);
    headers.insert(HeaderName::from_static("signature"), v);
    Ok(())
}

const SUDO: &str = "sudo";
const OTP: &str = "x-gitea-otp";
const DIGEST: &str = "digest";

fn header_value(text: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(text)
        .map_err(|_| usage("a request path cannot be signed: it is not ASCII"))
}

/// The signing string, separate so it is testable byte for byte: the request line, the
/// timestamps, the host, then each `covered` header as `name: value`.
fn signing_string(
    target: &SignTarget<'_>,
    created: i64,
    expires: i64,
    covered: &[(&str, String)],
) -> String {
    let mut lines = vec![
        format!(
            "(request-target): {} {}",
            target.method.as_str().to_ascii_lowercase(),
            target.path_and_query
        ),
        format!("(created): {created}"),
        format!("(expires): {expires}"),
        format!("host: {}", target.host),
    ];
    lines.extend(covered.iter().map(|(name, value)| format!("{name}: {value}")));
    lines.join("\n")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fixed ed25519 key, for signing tests that need no file.
    pub(crate) fn test_signer() -> FileSigner {
        FileSigner::from_keypair(ssh_key::private::Ed25519Keypair::from_seed(&[7u8; 32]))
    }

    fn target<'a>(method: &'a Method, body: BodyForDigest<'a>) -> SignTarget<'a> {
        SignTarget { method, path_and_query: "/api/v1/user/repos?limit=1", host: "h:3000", body }
    }

    #[test]
    fn signing_string_matches_gt_shape() {
        let m = Method::POST;
        let s = signing_string(
            &target(&m, BodyForDigest::None),
            100,
            110,
            &[("digest", "SHA-512=abc".to_owned())],
        );
        assert_eq!(
            s,
            "(request-target): post /api/v1/user/repos?limit=1\n(created): 100\n(expires): 110\nhost: h:3000\ndigest: SHA-512=abc"
        );
    }

    #[test]
    fn digest_only_for_buffered_bodies() {
        let m = Method::POST;
        let now = jiff::Timestamp::from_second(1_000).unwrap();
        for (body, digested) in [
            (BodyForDigest::Buffered(b"{}"), true),
            (BodyForDigest::Streamed, false),
            (BodyForDigest::None, false),
        ] {
            let mut h = HeaderMap::new();
            sign_request(&test_signer(), &target(&m, body), now, &mut h).unwrap();
            assert_eq!(h.contains_key("digest"), digested, "{body:?}");
            let sig = h.get("signature").unwrap().to_str().unwrap();
            assert!(sig.contains("created=1000,expires=1010"), "{sig}");
            assert_eq!(sig.contains(" digest\""), digested, "{sig}");
            assert!(sig.contains("(expires) host"), "the host is covered: {sig}");
            assert!(sig.starts_with("keyId=\"SHA256:"), "{sig}");
        }
        let mut h = HeaderMap::new();
        sign_request(&test_signer(), &target(&m, BodyForDigest::Buffered(b"{}")), now, &mut h)
            .unwrap();
        // SHA-512 of "{}".
        assert_eq!(
            h.get("digest").unwrap(),
            "SHA-512=J8dGcK23UHX60FjVzq97IMTneGyDuuijL2Jvl4KvNMmjPCBG72D9Knh403jin+yFGAa72aZ4ePOp8c2kgwdj/Q=="
        );
    }

    #[test]
    fn ed25519_signature_verifies_with_the_public_key() {
        use signature::Verifier as _;
        let signer = test_signer();
        let m = Method::GET;
        let t = target(&m, BodyForDigest::None);
        let raw = signer.sign(signing_string(&t, 5, 15, &[]).as_bytes()).unwrap();
        let sig = ssh_key::Signature::new(ssh_key::Algorithm::Ed25519, raw).unwrap();
        signer.public().key_data().verify(signing_string(&t, 5, 15, &[]).as_bytes(), &sig).unwrap();
        assert!(signer.public().key_data().verify(b"something else", &sig).is_err());
    }

    /// Bug this prevents: signing the path as sent when Gitea verifies the path it routes: Go's
    /// decoded `URL.Path`, with the `ROOT_URL` sub-path already removed. Either difference is a
    /// signature the server rejects for any file name with a space, or on any sub-path install.
    #[test]
    fn the_request_target_is_what_the_server_routes() {
        let t = |url: &str, sub: &str| request_target(url, sub).unwrap();
        assert_eq!(
            t("https://h:3000/gitea/api/v1/x?a=b%20c#f", "/gitea"),
            ("h:3000".to_owned(), "/api/v1/x?a=b%20c".to_owned())
        );
        assert_eq!(
            t("https://h/api/v1/repos/o/r/contents/a%20b.md", ""),
            ("h".to_owned(), "/api/v1/repos/o/r/contents/a b.md".to_owned())
        );
        assert_eq!(t("https://h:443/api/v1/user", "").0, "h", "a default port is not in Host");
        assert_eq!(t("http://[::1]:8080/api/v1/user", "").0, "[::1]:8080");
        // A path that merely starts with the same letters is not under the sub-path.
        assert_eq!(t("https://h/gitea2/api/v1/x", "/gitea").1, "/gitea2/api/v1/x");
        assert_eq!(t("https://h/gitea", "/gitea/").1, "/");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
    }

    #[test]
    fn a_fingerprint_must_be_sha256() {
        assert!(KeyId::parse("SHA256:abc").is_ok());
        assert_eq!(KeyId::parse("MD5:ab:cd").unwrap_err().exit_code(), 2);
    }

    /// Bug this prevents: `Sudo` (who the request acts as) and `X-Gitea-OTP` sent but not
    /// signed, so a captured signature could be replayed as another user.
    #[test]
    fn sudo_and_the_otp_are_covered_when_present() {
        let m = Method::GET;
        let now = jiff::Timestamp::from_second(1_000).unwrap();
        let mut h = HeaderMap::new();
        h.insert("sudo", HeaderValue::from_static("someone"));
        h.insert("x-gitea-otp", HeaderValue::from_static("123456"));
        sign_request(&test_signer(), &target(&m, BodyForDigest::None), now, &mut h).unwrap();
        let sig = h.get("signature").unwrap().to_str().unwrap();
        assert!(
            sig.contains("headers=\"(request-target) (created) (expires) host sudo x-gitea-otp\""),
            "{sig}"
        );
        let text = signing_string(
            &target(&m, BodyForDigest::None),
            1_000,
            1_010,
            &[("sudo", "someone".to_owned()), ("x-gitea-otp", "123456".to_owned())],
        );
        assert!(text.ends_with("host: h:3000\nsudo: someone\nx-gitea-otp: 123456"), "{text}");
    }
}
