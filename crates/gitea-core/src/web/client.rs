//! An HTTP client for the instance's web root, authenticated by cookie.
//!
//! # Why this is not [`crate::http::Client`] with another [`crate::http::Auth`] variant
//!
//! Three reasons, all structural rather than stylistic.
//!
//! **Redirects must not be followed.** A web route's answer to "you are not signed in" is a
//! `303` to `/user/login`, never a `401`. A client that follows redirects turns that into a
//! `200` carrying the login page, so every unauthenticated command would appear to succeed and
//! return HTML nobody asked for. reqwest's redirect policy is fixed per client, so this needs a
//! client of its own — the API client must keep following redirects, because pagination and
//! attachment downloads depend on it.
//!
//! **The credential must be absent, not merely unused.** `Credentials::apply` writes an
//! `Authorization` header for whatever `Auth` it holds. A web client that held one could send a
//! token to a redirect target, and the API token is the more valuable of the two secrets. This
//! type has no `Credentials` field at all, so there is nothing to leak: the same reasoning as
//! [`crate::http::Client::anonymous`], applied by construction.
//!
//! **A session is minted, not attached.** `apply` is a one-header-per-request contract with no
//! room for "and if the server says the session lapsed, get another one and try again". That
//! belongs a layer up, in [`super::session`].
//!
//! # Cross-origin protection
//!
//! Forgejo 16.0.5 (as measured for fjo) guards state-changing web routes with Go's `http.CrossOriginProtection`, which
//! decides from the `Sec-Fetch-Site` and `Origin` headers rather than from a token in the page.
//! A request carrying neither is treated as same-origin or non-browser and is allowed. **This
//! client must therefore never send either header**, which is why it composes its headers
//! explicitly instead of letting a caller pass arbitrary ones into the auth path;
//! `no_browser_headers_are_ever_sent` asserts it.

use std::sync::Arc;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use secrecy::{ExposeSecret, SecretString};

use crate::error::{Result, local_failure, usage};
use crate::http::connection::Connection;
use crate::http::transport::{HttpRequest, OutBody, ReqwestTransport, Transport};

/// One cookie to present. The value is secret: a session cookie is a bearer credential.
#[derive(Clone)]
pub struct Cookie {
    pub name: &'static str,
    pub value: SecretString,
}

impl Cookie {
    pub fn new(name: &'static str, value: SecretString) -> Self {
        Self { name, value }
    }
}

/// What to send as a request body.
#[derive(Clone)]
pub enum WebBody {
    None,
    /// `application/x-www-form-urlencoded` — what Gitea's HTML forms take.
    Form(Vec<(String, String)>),
    /// `application/json` — what the board's own JavaScript sends for moves.
    Json(Vec<u8>),
}

/// Gitea's flash cookie: see [`WebResponse::flash_error`].
const FLASH_COOKIE: &str = "gitea_flash";

/// A response, fully buffered.
///
/// Web pages are small and are parsed whole; there is no streaming case here, and buffering
/// means [`WebResponse::redirects_to_login`] can be answered without the caller holding a
/// half-read body.
pub struct WebResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl WebResponse {
    /// The value of a `Set-Cookie` for `name`, if the response sets one.
    ///
    /// Reads **every** `Set-Cookie` header, not just the first: one sign-in response sets the
    /// session, the remember token and a locale cookie together, and `HeaderMap::get` would
    /// silently return whichever happened to be first.
    pub fn set_cookie(&self, name: &str) -> Option<SecretString> {
        self.set_cookie_attrs(name).map(|(v, _)| v)
    }

    /// The error a Gitea form left in its flash cookie (`gitea_flash`, `error=…` URL-encoded),
    /// which it sets on the redirect that answers a form it refused: a write's `303` back to
    /// the form is no success when it carries one.
    ///
    /// The name is Gitea's constant `CookieNameFlash` (`services/context/context_cookie.go`),
    /// with no configurable prefix: `[session] COOKIE_NAME` names the session cookie only. Its
    /// value is `url.QueryEscape(flash.Encode())` (`modules/web/middleware/cookie.go`,
    /// `SetSiteCookie`; `services/context/context.go`), a query escaped once more, with the
    /// message under `error` (`modules/web/middleware/flash.go`). Under a sub-path, Gitea first
    /// sets an empty one for the legacy `path/` (`deleteLegacySiteCookie`): the last one wins.
    pub fn flash_error(&self) -> Option<String> {
        let raw = self.set_cookie(FLASH_COOKIE)?;
        let mut value = raw.expose_secret().to_owned();
        // A cookie value may be escaped once more over the query it holds.
        if !value.contains('=') {
            value = crate::http::redact::percent_decoded(&value).into_owned();
        }
        value.split('&').find_map(|pair| {
            let (name, said) = pair.split_once('=')?;
            (name == "error" && !said.is_empty())
                .then(|| crate::http::redact::percent_decoded(&said.replace('+', " ")).into_owned())
        })
    }

    /// The cookie's value and its raw attribute string (`Path=/; Max-Age=2592000; …`).
    ///
    /// # The LAST header for a name wins, and that is load-bearing
    ///
    /// A response may set the same cookie twice, and Gitea's sign-in does exactly that:
    ///
    /// ```text
    /// Set-Cookie: session=1adbe5fe03655ecc      <- before RegenerateSession
    /// Set-Cookie: gitea_incredible=…
    /// Set-Cookie: session=4f6bf17b6364e8e3      <- after it, and the authenticated one
    /// ```
    ///
    /// `RegenerateSession` is a session-fixation defence: the id a client arrived with is
    /// discarded and a fresh one issued *after* the user id is written into the session. Taking
    /// the first match therefore stores the **pre-authentication** id, which is not a broken
    /// credential but a valid anonymous one — so requests succeed against anything public and
    /// fail against anything private, with no `401` and no redirect to explain why. That cost a
    /// long debugging session; a browser applies these headers in order and the last value wins,
    /// which is both the standard behaviour and the only correct answer here.
    pub fn set_cookie_attrs(&self, name: &str) -> Option<(SecretString, String)> {
        let mut found = None;
        for raw in self.headers.get_all(header::SET_COOKIE) {
            let Ok(text) = raw.to_str() else { continue };
            let (pair, attrs) = text.split_once(';').unwrap_or((text, ""));
            let Some((k, v)) = pair.split_once('=') else { continue };
            if k.trim() != name {
                continue;
            }
            let v = v.trim();
            // An empty value is how a cookie is *cleared* — and a later clear genuinely does
            // override an earlier set, so this replaces rather than skips.
            found = (!v.is_empty()).then(|| (SecretString::from(v), attrs.trim().to_owned()));
        }
        found
    }

    pub fn location(&self) -> Option<&str> {
        self.headers.get(header::LOCATION).and_then(|v| v.to_str().ok())
    }

    /// Whether this is Gitea's "you are not signed in" answer.
    ///
    /// This is the *only* such signal on a web route — there is no `401` — so every caller that
    /// cares about authentication asks this rather than inspecting a status code.
    pub fn redirects_to_login(&self) -> bool {
        self.status.is_redirection()
            && self.location().is_some_and(|l| {
                let path = l.split(['?', '#']).next().unwrap_or(l);
                path.ends_with("/user/login") || path == "/user/login"
            })
    }

    /// Where a redirect points, when it is one of the two-factor legs.
    pub fn second_factor(&self) -> Option<SecondFactor> {
        if !self.status.is_redirection() {
            return None;
        }
        let l = self.location()?;
        let path = l.split(['?', '#']).next().unwrap_or(l);
        if path.ends_with("/user/two_factor") {
            Some(SecondFactor::Totp)
        } else if path.ends_with("/user/webauthn") {
            Some(SecondFactor::WebAuthn)
        } else {
            None
        }
    }

    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }
}

/// Which second factor a sign-in was redirected into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecondFactor {
    Totp,
    WebAuthn,
}

/// A cookie-authenticated client for one instance's web root.
pub struct WebClient {
    transport: Arc<dyn Transport>,
    /// `https://host[/subpath]`, no trailing slash. Never ends in `/api/v1`.
    web_base: String,
    headers: HeaderMap,
    /// The web roots of the instances known below this one, whose paths are not its own.
    below: Vec<String>,
}

impl std::fmt::Debug for WebClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebClient")
            .field("web_base", &self.web_base)
            .field("transport", &self.transport.name())
            .finish()
    }
}

impl WebClient {
    /// Build a client with its own redirects-off transport.
    pub fn new(web_base: &str, user_agent: &str) -> Result<Self> {
        Self::with_connection(web_base, user_agent, &Connection::default())
    }

    /// As [`WebClient::new`], reaching the instance as `conn` says — the same connection the API
    /// client was built with, so certificate checks, the CA, the client certificate and the
    /// configured headers reach the web routes too. The configured headers cannot include
    /// `Origin` or `Sec-Fetch-*` (they are refused when set), which keeps the cross-origin
    /// contract above.
    pub fn with_connection(web_base: &str, user_agent: &str, conn: &Connection) -> Result<Self> {
        let builder = crate::http::stall::watch_connects(reqwest::Client::builder())
            .user_agent(user_agent)
            .connect_timeout(std::time::Duration::from_secs(10))
            // The whole point. See the module comment: a followed `303` destroys both the
            // `Set-Cookie` a sign-in returns and the only signal that a session has lapsed.
            .redirect(reqwest::redirect::Policy::none());
        let target = reqwest::Url::parse(web_base).ok();
        let inner = conn
            .configure(builder, target.as_ref())?
            .build()
            .map_err(|e| local_failure("could not initialise the web client", e))?;
        let transport = ReqwestTransport::from_client(inner).stalling(conn.read_timeout());
        let mut client = Self::with_transport(web_base, transport);
        conn.apply_headers(&mut client.headers);
        Ok(client)
    }

    /// Build a client over a supplied transport, for tests.
    pub fn with_transport(web_base: &str, transport: impl Transport + 'static) -> Self {
        let mut headers = HeaderMap::new();
        // Gitea content-negotiates some of these routes; asking for HTML is what a browser
        // does, and the JSON routes answer JSON regardless of what is asked for.
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/html,application/json;q=0.9,*/*;q=0.8"),
        );
        Self {
            transport: Arc::new(transport),
            web_base: web_base.trim_end_matches('/').trim_end_matches("/api/v1").to_owned(),
            headers,
            below: Vec::new(),
        }
    }

    /// Told the web roots of the other instances known on this one's address: a path under one
    /// of them is not this instance's, and its session is not sent there
    /// ([`Instance::with_below`](crate::http::Instance::with_below)).
    #[must_use]
    pub fn with_below<'a>(mut self, roots: impl IntoIterator<Item = &'a str>) -> Self {
        self.below = roots.into_iter().map(str::to_owned).collect();
        self
    }

    pub fn web_base(&self) -> &str {
        &self.web_base
    }

    /// Whether `location`, a redirect's target as the server wrote it (absolute, or relative to
    /// the web root), is on this instance as its session goes: under the web root and not under
    /// an instance known below it ([`Instance`](crate::http::Instance)).
    pub fn holds(&self, location: &str) -> bool {
        let Ok(base) = url::Url::parse(&format!("{}/", self.web_base)) else { return false };
        let Ok(to) = base.join(location) else { return false };
        !location.is_empty()
            && crate::http::Instance::new(base)
                .with_below(self.below.iter().map(String::as_str))
                .contains(&to)
    }

    /// Whether `location`, a redirect's target, is one of Gitea's sign-in or account-state
    /// pages on this instance: where it sends a request it did not act on because the session
    /// lapsed, the account must change its password, activate, or pass a second factor, or is
    /// to be linked. Never a write's "done, see there".
    ///
    /// From Gitea's web routes (`routers/web/web.go`'s auth middleware and `routers/web/auth`).
    pub fn is_account_detour(&self, location: &str) -> bool {
        const DETOURS: &[&str] = &[
            "user/login",
            "user/sign_up",
            "user/activate",
            "user/two_factor",
            "user/webauthn",
            "user/link_account",
            "user/openid",
            "user/forgot_password",
            "user/reset_password",
            "user/recover_account",
            "user/settings/change_password",
        ];
        let Ok(base) = url::Url::parse(&format!("{}/", self.web_base)) else { return false };
        let Ok(to) = base.join(location) else { return false };
        let is_detour = |below: &str| {
            let below = below.trim_start_matches('/').trim_end_matches('/');
            DETOURS
                .iter()
                .any(|d| below == *d || below.strip_prefix(d).is_some_and(|r| r.starts_with('/')))
        };
        // Under the web root, or, behind a proxy that strips its path, under the origin's.
        (self.holds(location) && is_detour(to.path().strip_prefix(base.path()).unwrap_or_default()))
            || (self.same_origin(location) && is_detour(to.path()))
    }

    /// Whether `location`, a redirect's target, is on this instance's origin (scheme, host and
    /// port), wherever its path is: under the web root, or, behind a proxy that strips the web
    /// root's path, outside it.
    pub fn same_origin(&self, location: &str) -> bool {
        self.origin_path(location).is_some()
    }

    /// The path `location`, a redirect's target, has on this instance's origin, from the
    /// origin's root (not the web root's); `None` when it is on another origin.
    pub fn origin_path(&self, location: &str) -> Option<String> {
        let base = url::Url::parse(&format!("{}/", self.web_base)).ok()?;
        let to = base.join(location).ok()?;
        (!location.is_empty() && to.origin() == base.origin()).then(|| to.path().to_owned())
    }

    /// Resolve an instance-relative path against the web root.
    ///
    /// Refuses anything that would leave the instance, by [`confine`](crate::http::confine()):
    /// a caller passes paths built from a repository slug, and a slug is user input; without
    /// this, `-R '../../evil.example/x'` on a subpath install would aim a session cookie at
    /// another application on the host. `path` is always a path, never a URL: it is appended to
    /// the web root, so `//evil.example/x` is a path on this instance too.
    ///
    /// # Errors
    ///
    /// A usage error for a path that leaves the web root once normalised.
    pub fn url_for(&self, path: &str) -> Result<String> {
        let base = url::Url::parse(&self.web_base)
            .map_err(|e| usage(format!("{} is not a usable host: {e}", self.web_base)))?;
        let joined = format!("{}/{}", self.web_base, path.trim_start_matches('/'));
        let instance =
            crate::http::Instance::new(base).with_below(self.below.iter().map(String::as_str));
        Ok(instance.confine(&joined)?.into())
    }

    /// Send one request. No redirect is followed and no retry is made here; both are decisions
    /// for the caller, who is the only one who knows whether a `303` means "lapsed" or "done".
    pub async fn send(
        &self,
        method: Method,
        path: &str,
        body: WebBody,
        cookies: &[Cookie],
    ) -> Result<WebResponse> {
        let url = self.url_for(path)?;
        self.send_absolute(method, &url, body, cookies).await
    }

    pub(crate) async fn send_absolute(
        &self,
        method: Method,
        url: &str,
        body: WebBody,
        cookies: &[Cookie],
    ) -> Result<WebResponse> {
        let mut headers = self.headers.clone();
        if !cookies.is_empty() {
            let joined = cookies
                .iter()
                .map(|c| format!("{}={}", c.name, c.value.expose_secret()))
                .collect::<Vec<_>>()
                .join("; ");
            let mut v = HeaderValue::from_str(&joined).map_err(|_| {
                usage("the stored web session contains characters that cannot be sent as a cookie")
            })?;
            // So `--debug` and any panic print `Cookie: <redacted>` rather than the session.
            v.set_sensitive(true);
            headers.insert(header::COOKIE, v);
        }

        let out = match body {
            WebBody::None => OutBody::Empty,
            // Encoded exactly as `Body::Form` is in the API client — `encode::form`, `+` for
            // space — so a form field cannot mean one thing on one layer and another here.
            WebBody::Form(fields) => {
                let encoded = fields
                    .iter()
                    .map(|(k, v)| {
                        format!("{}={}", crate::http::encode::form(k), crate::http::encode::form(v))
                    })
                    .collect::<Vec<_>>()
                    .join("&");
                OutBody::Bytes {
                    mime: "application/x-www-form-urlencoded".to_owned(),
                    data: Bytes::from(encoded),
                }
            }
            WebBody::Json(data) => {
                OutBody::Bytes { mime: "application/json".to_owned(), data: Bytes::from(data) }
            }
        };

        let req = HttpRequest { method, url: url.to_owned(), headers, body: out, timeout: None };
        let resp = self.transport.execute(req).await?;
        let status = resp.status;
        let headers = resp.headers.clone();
        let body = resp.bytes().await?;
        Ok(WebResponse { status, headers, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::transport::{Canned, FakeTransport};

    fn client(base: &str, t: &Arc<FakeTransport>) -> WebClient {
        WebClient::with_transport(base, Arc::clone(t))
    }

    /// The flash cookie exactly as Gitea writes it under a sub-path install: an empty one for
    /// the legacy `path/` first, then `url.QueryEscape(values.Encode())`, which escapes the
    /// message's own `&` and `+` twice.
    #[test]
    fn the_flash_error_is_read_as_gitea_writes_it() {
        let mut headers = HeaderMap::new();
        for cookie in [
            "gitea_flash=; Path=/gitea/; Max-Age=0; HttpOnly; SameSite=Lax",
            "gitea_flash=error%3DName%2Bhas%2Ba%2B%2526%2Band%2Ba%2B%252B; Path=/gitea; \
             HttpOnly; SameSite=Lax",
        ] {
            headers.append("set-cookie", cookie.parse().unwrap());
        }
        let resp = WebResponse { status: StatusCode::SEE_OTHER, headers, body: Default::default() };
        assert_eq!(resp.flash_error().as_deref(), Some("Name has a & and a +"));
        // Gitea clearing it: no error.
        let mut headers = HeaderMap::new();
        headers.append("set-cookie", "gitea_flash=; Path=/; Max-Age=0".parse().unwrap());
        let resp = WebResponse { status: StatusCode::SEE_OTHER, headers, body: Default::default() };
        assert_eq!(resp.flash_error(), None);
    }

    #[test]
    fn a_path_resolves_under_the_web_root() {
        let t = Arc::new(FakeTransport::new());
        let c = client("https://h/gitea/", &t);
        assert_eq!(c.url_for("/o/r/projects").unwrap(), "https://h/gitea/o/r/projects");
        assert_eq!(c.url_for("o/r/projects?x=1").unwrap(), "https://h/gitea/o/r/projects?x=1");
        assert_eq!(c.url_for("o/./r/../r").unwrap(), "https://h/gitea/o/r");
        // Appended, never read as a URL: it names a path on this instance.
        assert_eq!(c.url_for("//evil.example/x").unwrap(), "https://h/gitea/evil.example/x");
    }

    /// Bug this prevents: a path that climbs out of a subpath install in a spelling other than
    /// a literal `..`, which the URL parser resolves all the same, so the session cookie went to
    /// another application on the host.
    #[tokio::test]
    async fn a_path_that_climbs_out_of_a_subpath_is_refused_before_a_request() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::new(200)));
        let c = client("https://h/gitea", &t);
        for path in ["..\\..\\admin", "%2e%2e/admin", ".%2e/admin", ".\t./admin", "o/../../other"] {
            let e = c.url_for(path).expect_err(path);
            assert_eq!(e.exit_code(), 2, "{path}: {e}");
            let sent = c.send(Method::GET, path, WebBody::None, &[]).await;
            assert!(sent.is_err(), "{path}");
        }
        assert_eq!(t.call_count(), 0, "a refused path must never reach the network");
    }
}
