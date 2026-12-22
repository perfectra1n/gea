//! Minting an API token from a password: the one path shared by `gea user token create` and
//! `gea auth login --with-password --create-token`.
//!
//! Gitea's token routes (`/users/{user}/tokens`) refuse a token by design and want HTTP Basic,
//! plus `X-Gitea-OTP` on an account with two-factor authentication. The password is held as a
//! [`SecretString`] from the moment it is read until it is sent, never as a named `String`.

use std::fmt;
use std::str::FromStr;

use gitea_core::error::{Error, ErrorKind, Result};
use gitea_core::http::{Auth, Client, Connection, Credentials, Request, RetryPolicy};
use gitea_core::types::{Access, Scope};
use gitea_model::{AccessToken, CreateAccessTokenOption};
use secrecy::{ExposeSecret, SecretString};

use crate::args::Refusal;
use crate::cmd::support;
use crate::cmd::support::interact::{Ask, InDryRun, Needed, SecretAsk};

// ---------------------------------------------------------------------------------- names

/// A non-empty token name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenName(String);

impl TokenName {
    /// `gea-<hostname>-<YYYYMMDD-HHMMSS>` in UTC: unique without listing the account's tokens
    /// first, which would cost a second password round trip.
    pub fn generated(now: jiff::Timestamp) -> Self {
        Self(format!("gea-{}-{}", machine_name(), now.strftime("%Y%m%d-%H%M%S")))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for TokenName {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        let name = s.trim();
        if name.is_empty() {
            return Err(Refusal::new("a token name cannot be empty"));
        }
        Ok(Self(name.to_owned()))
    }
}

impl fmt::Display for TokenName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// This machine's short name for a generated token name: `$HOSTNAME`, `$COMPUTERNAME`, else
/// `/etc/hostname`, else `host`; letters, digits and `-` only.
fn machine_name() -> String {
    let env = super::common::env();
    let raw = env
        .get("HOSTNAME")
        .or_else(|| env.get("COMPUTERNAME"))
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .unwrap_or_default();
    let short = raw.trim().split('.').next().unwrap_or_default();
    let name: String = short.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    if name.is_empty() { "host".to_owned() } else { name.to_ascii_lowercase() }
}

// --------------------------------------------------------------------------------- scopes

/// What `auth login --create-token` mints when no scope is named: write on every area but
/// `admin`. Gitea refuses a token with no scope at all.
pub const DEFAULT_MINT_SCOPES: &[&str] = &[
    "write:activitypub",
    "write:issue",
    "write:misc",
    "write:notification",
    "write:organization",
    "write:package",
    "write:repository",
    "write:user",
];

/// The scopes `auth login --create-token` mints: those named, else [`DEFAULT_MINT_SCOPES`];
/// either way with `read:user`, without which the login cannot check whose token it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintScopes {
    scopes: Vec<Scope>,
    how: Chosen,
}

/// How [`MintScopes`] came to be, which decides what is worth saying about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chosen {
    /// None were named: [`DEFAULT_MINT_SCOPES`].
    Defaulted,
    /// Those named, exactly.
    AsNamed,
    /// Those named, plus `read:user`, which none of them grants.
    WithReadUser,
}

impl MintScopes {
    pub fn or_default(given: &[Scope]) -> Self {
        if given.is_empty() {
            let scopes = DEFAULT_MINT_SCOPES.iter().copied().map(Scope::from).collect();
            return Self { scopes, how: Chosen::Defaulted };
        }
        // `auth login` checks the token with `GET /user`, which needs `read:user`: a token
        // without it would be minted, then refused, and left behind on the account.
        let read_user = Scope::new(Access::Read, "user");
        if given.iter().any(|s| s.satisfies(&read_user)) {
            return Self { scopes: given.to_vec(), how: Chosen::AsNamed };
        }
        let mut scopes = given.to_vec();
        scopes.push(read_user);
        Self { scopes, how: Chosen::WithReadUser }
    }

    pub fn as_slice(&self) -> &[Scope] {
        &self.scopes
    }

    /// Whether the scopes are other than those named, so the list is worth saying.
    pub fn how(&self) -> Chosen {
        self.how
    }
}

// ---------------------------------------------------------------------------------- basic

/// What a password-authenticated client is about to do, which decides whether a dry run needs
/// the password at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Then {
    Read,
    Write,
}

/// How to ask for a password.
pub struct PasswordAsk<'a> {
    /// The account, named in the prompt.
    pub user: &'a str,
    pub may_prompt: bool,
    /// The usage error when the password can be neither asked for nor read from a pipe.
    pub missing: &'a str,
}

/// The password for `then`: a hidden prompt, or the first line of a pipe.
///
/// A dry run withholds a write this password would authenticate, so it does not ask for one: the
/// preview must not cost the user a secret it was never going to send. A read is really sent, so
/// it is asked for even then ([`InDryRun::Read`]).
pub fn password(ask: &PasswordAsk<'_>, then: Then) -> Result<SecretString> {
    if then == Then::Write && crate::session::dry_run().is_some() {
        return Ok(SecretString::default());
    }
    support::interact::read_secret(
        None,
        &SecretAsk {
            may_prompt: ask.may_prompt,
            needed: Needed::Value("the password"),
            // raw on purpose: a prompt, which defangs everything it draws
            prompt: &format!("Password for {}", ask.user),
            missing: ask.missing,
            piped: support::Shape::FirstLine,
            ask: Ask::Once,
            in_dry_run: InDryRun::Read,
        },
    )
    .map(SecretString::from)
}

/// A client authenticated with HTTP Basic, and `X-Gitea-OTP` when `otp` is given, for the
/// routes that refuse a token. No retries: a password is not something to send twice unasked.
pub fn basic_client(
    base_url: &str,
    conn: &Connection,
    user: &str,
    password: &SecretString,
    otp: Option<&str>,
) -> Result<Client> {
    let mut creds = Credentials::new(Auth::basic(user, password.expose_secret()));
    if let Some(code) = otp {
        // An account with two-factor authentication must send the code with the password, or
        // the server answers 401 "two-factor authentication required".
        creds = creds.with_otp(code);
    }
    crate::runtime::client_builder(base_url, creds, conn).retry(RetryPolicy::none()).build()
}

// ----------------------------------------------------------------------------------- mint

/// `POST /users/{user}/tokens` with `scopes` exactly as given (an empty list is sent as such,
/// and Gitea's refusal of it reported).
///
/// The three refusals that come from the password rather than the request are told apart from
/// a rejected credential ([`ErrorKind::BasicAuthRefused`]), because each has its own remedy.
pub async fn mint(
    client: &Client,
    user: &str,
    name: &TokenName,
    scopes: &[Scope],
) -> Result<AccessToken> {
    let body = CreateAccessTokenOption {
        name: name.as_str().to_owned(),
        scopes: Some(scopes.iter().map(ToString::to_string).collect()),
    };
    let req = Request::post(format!("/users/{}/tokens", gitea_core::http::encode::seg(user)?))
        .scope("write:user")
        .json_body(&body)?;
    // Gitea shows a token's value once. An answer that was lost, failed after the request went
    // out, or came without the value may leave one on the account all the same, which only its
    // name can find again.
    let may_be_there = |e: Error| {
        e.with_hint(format!(
            "a token named {name} may have been made all the same; if {user} has it at {}, \
             delete it",
            client.settings_url()
        ))
    };
    let made: AccessToken = match basic_json(client, req, "the token request").await {
        Ok(made) => made,
        Err(e) if may_have_been_sent(&e) => return Err(may_be_there(e)),
        Err(e) => return Err(e),
    };
    if made.sha1.trim().is_empty() {
        let missing = Error::new(ErrorKind::Decode {
            pointer: "/sha1".to_owned(),
            expected: "the new token's value, which the answer to the token request lacks"
                .to_owned(),
            body_excerpt: "(not shown: it can hold a credential)".to_owned(),
        });
        return Err(may_be_there(missing));
    }
    Ok(made)
}

/// Whether `e`, a failure of a request that makes something, leaves open whether it was made:
/// the request went out and its answer was lost, unreadable or a failure of the server's own,
/// rather than a refusal of it or a request that never left.
fn may_have_been_sent(e: &Error) -> bool {
    use gitea_core::error::Phase;
    match e.kind() {
        ErrorKind::Timeout { phase, .. } => *phase != Phase::Connect,
        // A connection lost once the request had gone out, not one that never opened.
        ErrorKind::Connect { .. } => !e.ctx.unsent,
        ErrorKind::ServerError { .. }
        | ErrorKind::UnexpectedStatus { .. }
        | ErrorKind::RedirectedWrite { .. }
        | ErrorKind::Decode { .. }
        | ErrorKind::Io(_) => true,
        _ => false,
    }
}

/// The login of the account a password-authenticated `client` signs in as (by login or
/// email): `GET /user`, whose refusals of the password are told apart as [`mint`]'s are.
pub async fn login_of(client: &Client) -> Result<String> {
    let me: gitea_model::User =
        basic_json(client, Request::get("/user"), "the account lookup").await?;
    Ok(me.login)
}

/// `req` sent on a password-authenticated client, its JSON reply decoded: a refusal of the
/// password ([`ErrorKind::BasicAuthRefused`]) told apart from a rejected credential, because
/// each has its own remedy. `what` names the request in a reply that does not decode.
async fn basic_json<T: serde::de::DeserializeOwned>(
    client: &Client,
    req: Request,
    what: &str,
) -> Result<T> {
    let resp = client.raw(req.clone()).await?;
    // `is_success` is the API's own 2xx: a redirect target's, or a redirected write's, is not.
    if resp.is_success() {
        // Not quoted: the reply to a token request holds the token.
        return serde_json::from_slice(&resp.body).map_err(|e| {
            Error::new(ErrorKind::Decode {
                pointer: "/".to_owned(),
                expected: format!("the server's reply to {what}: {e}"),
                body_excerpt: "(not shown: it can hold a credential)".to_owned(),
            })
            .with_ctx(client.request_ctx(&req))
        });
    }
    // The classifier reads Gitea's refusals of the password (a security key enrolled, codes
    // locked, a code refused or asked for, a wrong login or password) as for every route of a
    // password client; a redirect's or a redirected write's answer is never taken for them.
    Err(client
        .classify_raw(&req, &resp)
        .await
        .unwrap_or_else(|| support::usage(format!("{what} failed with HTTP {}", resp.status))))
}

/// Whether the server refused because it wants HTTP Basic rather than a token.
///
/// Gitea's `reqBasicAuth()` answers 403 (and 401 when no credential was sent at all), so both
/// are treated as "try a password". A 404 is *not*: that means the user or the token is gone, and
/// prompting for a password would be a confusing way to say so.
pub fn needs_basic_auth(e: &Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::Forbidden { .. }
            | ErrorKind::TokenRejected { .. }
            | ErrorKind::NotAuthenticated { .. }
            | ErrorKind::InsufficientScope { .. }
    )
}

/// Whether a mint failed because the account already has a token by that name.
pub fn name_in_use(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::Validation { server_message, .. }
        if server_message.as_deref().is_some_and(|m| m.contains("has been used already")))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;

    use gitea_core::error::BasicRefusal;

    use super::*;

    #[test]
    fn token_name_generated_is_stable_shape() {
        let now: jiff::Timestamp = "2026-12-18T09:08:07Z".parse().unwrap();
        let name = TokenName::generated(now);
        let text = name.as_str();
        assert!(text.starts_with("gea-"), "{text}");
        assert!(text.ends_with("-20261218-090807"), "{text}");
        let host = &text["gea-".len()..text.len() - "-20261218-090807".len()];
        assert!(!host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
        assert!("  ".parse::<TokenName>().is_err());
        assert_eq!(" ci ".parse::<TokenName>().unwrap().as_str(), "ci");
    }

    #[test]
    fn default_mint_scopes_exclude_admin_and_are_known_areas() {
        let areas: Vec<&str> = gitea_core::types::scope::KNOWN_AREAS
            .iter()
            .copied()
            .filter(|a| *a != "admin")
            .collect();
        let defaults: Vec<&str> =
            DEFAULT_MINT_SCOPES.iter().map(|s| s.trim_start_matches("write:")).collect();
        assert_eq!(defaults, areas);
        assert!(DEFAULT_MINT_SCOPES.iter().all(|s| s.starts_with("write:")));
        assert_eq!(MintScopes::or_default(&[]).how(), Chosen::Defaulted);
        let named = MintScopes::or_default(&[Scope::from("read:user")]);
        assert_eq!(named.how(), Chosen::AsNamed);
        assert_eq!(named.as_slice(), [Scope::from("read:user")]);
        let all = MintScopes::or_default(&[Scope::from("write:user"), Scope::from("read:issue")]);
        assert_eq!(all.how(), Chosen::AsNamed, "write:user grants read:user");
    }

    /// Bug this prevents: `--create-token --scope write:repository` minting a token, then
    /// failing to log in with it (`GET /user` needs `read:user`), and leaving it on the account.
    #[test]
    fn named_scopes_without_read_user_gain_it() {
        let scopes = MintScopes::or_default(&[Scope::from("write:repository")]);
        assert_eq!(scopes.how(), Chosen::WithReadUser);
        assert_eq!(scopes.as_slice(), [Scope::from("write:repository"), Scope::from("read:user")]);
    }

    fn client(t: Arc<FakeTransport>, otp: Option<&str>) -> Client {
        let creds = {
            let c = Credentials::new(Auth::basic("ada", "pw"));
            match otp {
                Some(code) => c.with_otp(code),
                None => c,
            }
        };
        Client::builder("https://forge.test", creds)
            .transport(t)
            .retry(RetryPolicy::none())
            .probe_404(false)
            .build()
            .unwrap()
    }

    const PATH: &str = "/api/v1/users/ada/tokens";

    #[tokio::test]
    async fn mint_sends_basic_auth_the_otp_and_the_scopes() {
        let t = Arc::new(FakeTransport::new().on(
            gitea_core::http::Method::POST,
            PATH,
            Canned::json(201, r#"{"id":3,"name":"n","sha1":"abc","scopes":["read:user"]}"#),
        ));
        let name: TokenName = "n".parse().unwrap();
        let tok =
            mint(&client(t.clone(), Some("123456")), "ada", &name, &[Scope::from("read:user")])
                .await
                .unwrap();
        assert_eq!(tok.sha1, "abc");
        let call = &t.calls()[0];
        assert!(call.header("authorization").is_some_and(|h| h.starts_with("Basic ")));
        assert_eq!(call.header("x-gitea-otp"), Some("123456"));
        let body: serde_json::Value = serde_json::from_str(&call.body_str()).unwrap();
        assert_eq!(body, serde_json::json!({"name": "n", "scopes": ["read:user"]}));
    }

    #[tokio::test]
    async fn password_refusals_are_told_apart() {
        for (status, message, want) in [
            (
                401,
                "basic authorization is not allowed while WebAuthn enrolled",
                BasicRefusal::WebAuthnEnrolled,
            ),
            (
                401,
                "too many failed OTP attempts, try again later",
                BasicRefusal::TooManyOtpAttempts,
            ),
            (401, "invalid provided OTP", BasicRefusal::InvalidOtp),
            // A wrong login or password: Gitea's 401 names neither, and it is no token's.
            (401, "user's password is invalid [name: ada]", BasicRefusal::WrongPassword),
            (401, "Unauthorized", BasicRefusal::WrongPassword),
        ] {
            let body = format!(r#"{{"message":"{message}"}}"#);
            let t = Arc::new(
                FakeTransport::new()
                    .on(gitea_core::http::Method::POST, PATH, Canned::json(status, body.clone()))
                    .on(gitea_core::http::Method::GET, "/api/v1/user", Canned::json(status, body)),
            );
            // A code sent, as a refused one was.
            let c = client(t, Some("123456"));
            let minted = mint(&c, "ada", &"n".parse().unwrap(), &[]).await.unwrap_err();
            // The account lookup before minting meets the same refusal, and tells it the same.
            let looked_up = login_of(&c).await.unwrap_err();
            for e in [minted, looked_up] {
                match e.kind() {
                    ErrorKind::BasicAuthRefused { reason, .. } => assert_eq!(*reason, want),
                    other => panic!("{message}: {other:?}"),
                }
                assert_eq!(e.exit_code(), 4);
            }
        }
    }

    /// Bug this prevents: `user token list` and `user token delete`, which send a password
    /// through the generated routes rather than [`mint`], reporting a wrong one as a rejected
    /// token, whose advice (make a new token) is no way out.
    #[tokio::test]
    async fn a_wrong_password_on_any_route_of_the_password_client_says_so() {
        let body = r#"{"message":"user's password is invalid [name: ada]"}"#;
        let t = Arc::new(FakeTransport::new().fallback(Canned::json(401, body)));
        let api = gitea_client::Api::new(client(t, None));
        let q = gitea_client::query::UserGetTokensQuery::default();
        let listed = {
            use futures::TryStreamExt;
            api.user().get_tokens("ada", &q).try_collect::<Vec<_>>().await.unwrap_err()
        };
        let deleted = api.user().delete_access_token("ada", "ci").await.unwrap_err();
        for e in [listed, deleted] {
            match e.kind() {
                ErrorKind::BasicAuthRefused { reason, .. } => {
                    assert_eq!(reason, &BasicRefusal::WrongPassword);
                }
                other => panic!("{other:?}"),
            }
            assert_eq!(e.exit_code(), 4);
        }
    }

    /// Bug this prevents: `user token list` on an account with a security key, or with a wrong
    /// two-factor code, reported as a rejected token or a wrong password, where minting says
    /// which refusal it is. Every route of the password client reads Gitea's refusals alike.
    #[tokio::test]
    async fn user_token_list_tells_the_password_refusals_apart() {
        use futures::TryStreamExt;
        for (otp, message, want) in [
            (
                None,
                "basic authorization is not allowed while WebAuthn enrolled",
                BasicRefusal::WebAuthnEnrolled,
            ),
            (Some("123456"), "invalid provided OTP", BasicRefusal::InvalidOtp),
        ] {
            let body = format!(r#"{{"message":"{message}"}}"#);
            let t = Arc::new(FakeTransport::new().fallback(Canned::json(401, body)));
            let api = gitea_client::Api::new(client(t, otp));
            let q = gitea_client::query::UserGetTokensQuery::default();
            let e = api.user().get_tokens("ada", &q).try_collect::<Vec<_>>().await.unwrap_err();
            match e.kind() {
                ErrorKind::BasicAuthRefused { reason, .. } => {
                    assert_eq!(reason, &want, "{message}")
                }
                other => panic!("{message}: {other:?}"),
            }
        }
    }

    /// Bug this prevents: a wrong password for a login that happens to hold "otp" (`hotpink`),
    /// named in Gitea's refusal, told that it needs a two-factor code. Only Gitea's own words
    /// for a code (read before this) say so for a password.
    #[tokio::test]
    async fn a_login_holding_otp_is_not_told_it_needs_a_code() {
        let body = r#"{"message":"user's password is invalid [uid: 3, name: hotpink]"}"#;
        let t = Arc::new(FakeTransport::new().on(
            gitea_core::http::Method::POST,
            PATH,
            Canned::json(401, body),
        ));
        let e = mint(&client(t, None), "ada", &"n".parse().unwrap(), &[]).await.unwrap_err();
        match e.kind() {
            ErrorKind::BasicAuthRefused { reason, .. } => {
                assert_eq!(reason, &BasicRefusal::WrongPassword);
            }
            other => panic!("{other:?}"),
        }
    }

    /// Bug this prevents: a 403 on the password client read as a wrong password. It is the
    /// account's answer about what it may do (another user's tokens), not about the password.
    #[tokio::test]
    async fn a_forbidden_mint_is_not_a_wrong_password() {
        let body = r#"{"message":"user should be the same"}"#;
        let t = Arc::new(FakeTransport::new().on(
            gitea_core::http::Method::POST,
            PATH,
            Canned::json(403, body),
        ));
        let e = mint(&client(t, None), "ada", &"n".parse().unwrap(), &[]).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Forbidden { .. }), "{:?}", e.kind());
    }

    /// Bug this prevents: an account with two factors, asked with no code, told its code was
    /// wrong (Gitea's "invalid provided OTP" to a request without one) rather than asked for it.
    #[tokio::test]
    async fn invalid_otp_without_a_code_sent_is_the_code_being_asked_for() {
        let body = r#"{"message":"invalid provided OTP"}"#;
        let t = Arc::new(FakeTransport::new().on(
            gitea_core::http::Method::GET,
            "/api/v1/user",
            Canned::json(401, body),
        ));
        let e = login_of(&client(t, None)).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::TwoFactorRequired { .. }), "{:?}", e.kind());
    }

    /// Bug this prevents: a token Gitea may have made, and shows once, left on the account
    /// with nothing naming it, when its answer was lost or unreadable; and an answer without the
    /// value saved, or printed, as an empty token.
    #[tokio::test]
    async fn a_token_that_may_have_been_made_is_named() {
        for (reply, named) in [
            (Canned::json(201, r#"{"id":3,"name":"n","scopes":[]}"#), true),
            (Canned::json(201, r#"{"id":3,"name":"n","sha1":""}"#), true),
            (Canned::json(201, r#"{"id":3,"name":"n","sha1":"#), true),
            (Canned::json(500, r#"{"message":"boom"}"#), true),
            (Canned::json(400, r#"{"message":"access token name has been used already"}"#), false),
        ] {
            let t = Arc::new(FakeTransport::new().on(gitea_core::http::Method::POST, PATH, reply));
            let e = mint(&client(t, None), "ada", &"n".parse().unwrap(), &[]).await.unwrap_err();
            let said = format!("{e}\n{}", e.ctx.hint.clone().unwrap_or_default());
            assert_eq!(said.contains("a token named n may have been made"), named, "{said}");
            if named {
                assert!(said.contains("https://forge.test/user/settings/applications"), "{said}");
            }
            // An answer without the value is the server's failing, not a usage error.
            if named {
                assert_ne!(e.exit_code(), 2, "{said}");
            }
        }
    }

    /// Bug this prevents: a connection that broke after the request went out (a reset while
    /// waiting for the answer) taken for one that never opened, so a token that may have been
    /// made went unnamed; and an answer that did not decode told apart by its message's words.
    #[tokio::test]
    async fn a_connection_lost_after_sending_may_have_made_the_token() {
        use gitea_core::http::transport::{HttpRequest, Response, Transport};
        struct Lost(bool);
        impl Transport for Lost {
            fn execute(&self, _: HttpRequest) -> futures::future::BoxFuture<'_, Result<Response>> {
                let unsent = self.0;
                Box::pin(async move {
                    let e = Error::new(ErrorKind::Connect {
                        host: "forge.test".into(),
                        port: 443,
                        cause: "connection reset".into(),
                        scheme: "https".into(),
                    });
                    Err(if unsent { e.unsent() } else { e })
                })
            }
        }
        for (unsent, named) in [(false, true), (true, false)] {
            let c =
                Client::builder("https://forge.test", Credentials::new(Auth::basic("ada", "pw")))
                    .transport(Arc::new(Lost(unsent)))
                    .retry(RetryPolicy::none())
                    .build()
                    .unwrap();
            let e = mint(&c, "ada", &"n".parse().unwrap(), &[]).await.unwrap_err();
            let said = format!("{e}\n{}", e.ctx.hint.clone().unwrap_or_default());
            assert_eq!(said.contains("a token named n may have been made"), named, "{said}");
        }
        let t = Arc::new(FakeTransport::new().on(
            gitea_core::http::Method::POST,
            PATH,
            Canned::json(201, r#"{"id":3,"name":"n","sha1":"#),
        ));
        let e = mint(&client(t, None), "ada", &"n".parse().unwrap(), &[]).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Decode { .. }), "{:?}", e.kind());
    }

    #[tokio::test]
    async fn a_name_in_use_is_recognised() {
        let t = Arc::new(FakeTransport::new().on(
            gitea_core::http::Method::POST,
            PATH,
            Canned::json(400, r#"{"message":"access token name has been used already"}"#),
        ));
        let e = mint(&client(t, None), "ada", &"n".parse().unwrap(), &[]).await.unwrap_err();
        assert!(name_in_use(&e), "{e:?}");
    }
}
