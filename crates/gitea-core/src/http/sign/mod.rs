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
//! # What is signed
//!
//! As `gt` signs: `(request-target) (created) (expires)`, plus `digest` (SHA-512 of the body)
//! when the body is buffered, with a ten-second expiry. A streamed body (an upload, a multipart
//! form) is signed without a digest: Gitea's verifier checks the signature, not the body, so
//! the digest is integrity on top that a stream cannot cheaply give. The signature is made per
//! attempt, after the URL and body are final, so a retry carries a fresh `(created)`.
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
    /// The path and query as sent: `/api/v1/user/repos?limit=1`.
    pub path_and_query: &'a str,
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

/// The `path?query` part of an absolute URL, for `(request-target)`.
pub fn path_and_query(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.split_once('#').map_or(rest, |(r, _)| r);
    match rest.find('/') {
        Some(i) => &rest[i..],
        None => "/",
    }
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
    let digest = match target.body {
        BodyForDigest::Buffered(bytes) => {
            Some(format!("SHA-512={}", base64::encode(Sha512::digest(bytes))))
        }
        BodyForDigest::None | BodyForDigest::Streamed => None,
    };
    let text = signing_string(target, created, expires, digest.as_deref());
    let signature = base64::encode(signer.sign(text.as_bytes())?);
    let covered = if digest.is_some() {
        "(request-target) (created) (expires) digest"
    } else {
        "(request-target) (created) (expires)"
    };
    let value = format!(
        "keyId=\"{}\",algorithm=\"hs2019\",created={created},expires={expires},headers=\"{covered}\",signature=\"{signature}\"",
        signer.key_id()
    );
    if let Some(d) = digest {
        headers.insert(HeaderName::from_static("digest"), header_value(&d)?);
    }
    let mut v = header_value(&value)?;
    v.set_sensitive(true);
    headers.insert(HeaderName::from_static("signature"), v);
    Ok(())
}

fn header_value(text: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(text)
        .map_err(|_| usage("a request path cannot be signed: it is not ASCII"))
}

/// The signing string, separate so it is testable byte for byte.
fn signing_string(
    target: &SignTarget<'_>,
    created: i64,
    expires: i64,
    digest: Option<&str>,
) -> String {
    let mut lines = vec![
        format!(
            "(request-target): {} {}",
            target.method.as_str().to_ascii_lowercase(),
            target.path_and_query
        ),
        format!("(created): {created}"),
        format!("(expires): {expires}"),
    ];
    if let Some(d) = digest {
        lines.push(format!("digest: {d}"));
    }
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
        SignTarget { method, path_and_query: "/api/v1/user/repos?limit=1", body }
    }

    #[test]
    fn signing_string_matches_gt_shape() {
        let m = Method::POST;
        let s = signing_string(&target(&m, BodyForDigest::None), 100, 110, Some("SHA-512=abc"));
        assert_eq!(
            s,
            "(request-target): post /api/v1/user/repos?limit=1\n(created): 100\n(expires): 110\ndigest: SHA-512=abc"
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
        let raw = signer.sign(signing_string(&t, 5, 15, None).as_bytes()).unwrap();
        let sig = ssh_key::Signature::new(ssh_key::Algorithm::Ed25519, raw).unwrap();
        signer
            .public()
            .key_data()
            .verify(signing_string(&t, 5, 15, None).as_bytes(), &sig)
            .unwrap();
        assert!(signer.public().key_data().verify(b"something else", &sig).is_err());
    }

    #[test]
    fn the_request_target_is_the_path_and_query() {
        assert_eq!(path_and_query("https://h:3000/sub/api/v1/x?a=b#f"), "/sub/api/v1/x?a=b");
        assert_eq!(path_and_query("https://h"), "/");
    }

    #[test]
    fn a_fingerprint_must_be_sha256() {
        assert!(KeyId::parse("SHA256:abc").is_ok());
        assert_eq!(KeyId::parse("MD5:ab:cd").unwrap_err().exit_code(), 2);
    }
}
