//! The transport seam.
//!
//! [`Transport`] is the single point where this crate touches the network, and it exists so
//! that everything above it — auth injection, retry, pagination, error classification, the
//! entire generated client — can be tested without one. [`FakeTransport`] answers a
//! `(method, path)` pair from a table in memory, which means the pagination and error-handling
//! tests need no `wiremock`, bind no port, spawn no server, and run in microseconds. A test
//! that binds a port is a test that flakes on a busy CI machine and that cannot run in a
//! sandbox; a test that cannot run is a test that stops being written.
//!
//! The trait is intentionally *below* the interesting logic. It takes a fully-formed URL and
//! header map and returns status + headers + a byte stream, and nothing else. Retry lives
//! above it (so a fake can assert how many attempts happened), and classification lives above
//! it (so a fake can serve a real Gitea error body).
//!
//! # Redirects
//!
//! [`ReqwestTransport`] follows redirects itself, in one loop (`ReqwestTransport::follow`),
//! with reqwest's own following turned off. A reqwest redirect policy can only follow, stop or
//! fail; it cannot change what the next request carries, and reqwest drops only `Authorization`
//! and `Cookie` on its way to another host. Every rule about a redirect lives in that loop, for
//! both TLS policies:
//!
//! - **How far.** At most `MAX_REDIRECTS`, reqwest's default, and only to `http` and `https`
//!   URLs; past either, the request fails with [`ErrorKind::RedirectRefused`], never retried.
//!   With certificate checks off, only within the instance (`may_follow`):
//!   `--insecure-skip-tls-verify` vouches for one instance, not for wherever it points.
//! - **What goes along.** The first redirect off the instance strips everything gea added for
//!   it. The instance is what [`confine`](crate::http::confine()) holds a URL to: the scheme,
//!   host and port of its base, and a path at or under the base's at a `/` boundary, so on a
//!   subpath install (`example.org/gitea`) another application on the same host
//!   (`example.org/other-app`) is off it. An `https` upgrade of an `http` instance stays on it
//!   only when nothing but the scheme changed: the same host, and the same port once each
//!   scheme's default is filled in (`http://h:3000` to `https://h:3000`). `http://h` to
//!   `https://h` moves from port 80 to 443, which may be another service, and leaves it. A
//!   transport built without an [`InstanceScope`] takes the origin each request starts on as
//!   its instance. Stripped, for the rest of the chain once off it: every header but the
//!   content-negotiation and transport ones in `PORTABLE_HEADERS` — so the token,
//!   `X-Gitea-OTP`, `Sudo`, configured `headers` entries and `-H` values all stay behind — and
//!   every pair of the credential's own query parameters
//!   ([`InstanceScope::with_credential_query`], `sudo` under the query style), so a `sudo=` the
//!   instance echoed back does too. Every other pair is kept byte for byte, since a signed CDN
//!   URL is signed over them; a transport given no scope strips none. No `Referer` is sent. A
//!   redirect to an S3 bucket or a CDN, which is how release and attachment downloads are often
//!   served, is still followed: it just arrives without credentials it does not need.
//! - **Method and body.** As reqwest treated them (see `redirected`), with one exception: a
//!   body never leaves the instance. A redirect off it that would repeat the body (a `307` or
//!   `308`, or a `301` or `302` of anything but a `POST`) is not followed, and the redirect
//!   itself is the answer. A `303`, and a `POST` answered `301` or `302`, become a bodiless
//!   `GET`, which is followed like any download.
//!
//! A new redirect rule belongs in that loop, not in a reqwest policy. A transport built with
//! [`ReqwestTransport::from_client`] leaves redirects to the client it wraps.

use std::fmt;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{Stream, StreamExt, TryStreamExt};
use http::{HeaderMap, Method, StatusCode};

use super::connection::{Connection, TlsPolicy};
use super::multipart::{self, Part, Progress};
use super::{Source, redact};
use crate::config::hosts;
use crate::error::{
    Error, ErrorKind, Phase, RedirectRefusal, Result, TlsProblem, local_failure, usage,
};

/// A stream of response body chunks.
///
/// **Concrete on purpose.** This is a boxed trait object rather than `impl Stream` because it
/// appears in the return type of generated client methods, and there are 506 of them. An
/// `impl Stream` return type is a distinct anonymous type per function, which monomorphises
/// every downstream combinator per call site — superlinear compile cost across 42k generated
/// lines — and, because the concrete type is unnameable, it also leaks into the published API
/// in a way that makes a future refactor a breaking change. One `Box<dyn>` indirection per
/// *response* is unmeasurable next to a network round trip.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// Wrap already-buffered bytes as a [`ByteStream`].
pub fn once_stream(b: Bytes) -> ByteStream {
    Box::pin(futures::stream::once(async move { Ok(b) }))
}

/// An empty [`ByteStream`], for 204 responses.
pub fn empty_stream() -> ByteStream {
    Box::pin(futures::stream::empty())
}

/// A request as the transport sees it: absolute URL, final headers, materialisable body.
///
/// `Clone` matters — [`super::retry`] re-issues the same request, and a request that could not
/// be cloned would have to be rebuilt from scratch on every attempt (and the rebuild is where
/// a divergence between attempt 1 and attempt 2 would hide).
#[derive(Clone)]
pub struct HttpRequest {
    pub method: Method,
    /// Absolute. Built by the client, or taken verbatim from a `Link: rel="next"` header.
    pub url: String,
    pub headers: HeaderMap,
    pub body: OutBody,
    /// Whole-request deadline. `None` means "use the transport's default", which is what
    /// downloads want, since a 2 GB asset legitimately takes minutes.
    pub timeout: Option<Duration>,
}

impl fmt::Debug for HttpRequest {
    /// Redacted, because this is exactly what a `--debug` trace prints.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpRequest")
            .field("method", &self.method.as_str())
            .field("url", &redact::url(&self.url))
            .field("headers", &redact::header_map(&self.headers))
            .field("body", &self.body)
            .finish()
    }
}

/// A body the transport can materialise, described rather than pre-built.
///
/// Describing it means [`FakeTransport`] can *inspect* it (a test can assert what JSON we would
/// have sent) and the retry loop can decide whether replaying is even possible.
#[derive(Clone)]
pub enum OutBody {
    Empty,
    /// Fully buffered: JSON bodies and form encodings.
    Bytes {
        mime: String,
        data: Bytes,
    },
    /// Streamed from a source, for `application/octet-stream` uploads.
    Stream {
        mime: String,
        src: Source,
        progress: Progress,
    },
    /// `multipart/form-data`. The boundary is chosen by the transport.
    Multipart {
        parts: Vec<Part>,
        progress: Progress,
    },
}

impl OutBody {
    /// Whether this body can be sent a second time.
    ///
    /// Anything reading stdin cannot: the bytes are gone after the first attempt, and a retry
    /// would send a truncated or empty body while reporting success. The retry loop refuses to
    /// retry when this is false — a wrong answer here is silent corruption, not a slow request.
    pub fn is_replayable(&self) -> bool {
        match self {
            OutBody::Empty | OutBody::Bytes { .. } => true,
            OutBody::Stream { src, .. } => src.is_replayable(),
            OutBody::Multipart { parts, .. } => parts.iter().all(|p| p.src.is_replayable()),
        }
    }

    pub fn content_type(&self) -> Option<&str> {
        match self {
            OutBody::Empty | OutBody::Multipart { .. } => None,
            OutBody::Bytes { mime, .. } | OutBody::Stream { mime, .. } => Some(mime),
        }
    }
}

impl fmt::Debug for OutBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OutBody::Empty => f.write_str("Empty"),
            OutBody::Bytes { mime, data } => {
                // Bodies can carry secrets (`POST /users/{u}/tokens` echoes a password), so a
                // debug trace shows the shape, never the contents.
                write!(f, "Bytes {{ mime: {mime:?}, len: {} }}", data.len())
            }
            OutBody::Stream { mime, src, .. } => {
                write!(f, "Stream {{ mime: {mime:?}, src: {src:?} }}")
            }
            OutBody::Multipart { parts, .. } => write!(f, "Multipart {{ parts: {} }}", parts.len()),
        }
    }
}

/// Status, headers, and an unbuffered body.
///
/// The body stays a stream so that `gea release download` of a 2 GB asset never buffers. The
/// error paths buffer explicitly via [`Response::bytes`], because classification needs the
/// whole (small) error body.
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: ByteStream,
    /// The URL that answered, when a followed redirect moved the request from the one sent;
    /// `None` when the URL sent answered.
    pub redirected_to: Option<String>,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status.as_u16())
            .field("headers", &redact::header_map(&self.headers))
            .field("redirected_to", &self.redirected_to.as_deref().map(redact::url))
            .finish_non_exhaustive()
    }
}

impl Response {
    pub fn new(status: StatusCode, headers: HeaderMap, body: ByteStream) -> Self {
        Self { status, headers, body, redirected_to: None }
    }

    /// Build a fully-buffered response. Used by fakes and by anything that has already read
    /// the body.
    pub fn from_bytes(status: StatusCode, headers: HeaderMap, body: Bytes) -> Self {
        Self { status, headers, body: once_stream(body), redirected_to: None }
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn content_type(&self) -> Option<&str> {
        self.header("content-type")
    }

    /// Drain the body into memory.
    pub async fn bytes(self) -> Result<Bytes> {
        let mut body = self.body;
        let mut buf = bytes::BytesMut::new();
        while let Some(chunk) = body.next().await {
            buf.extend_from_slice(&chunk?);
        }
        Ok(buf.freeze())
    }

    /// Split into head and body, so the head survives buffering the body.
    pub fn into_parts(self) -> (StatusCode, HeaderMap, ByteStream) {
        (self.status, self.headers, self.body)
    }
}

/// The one place this crate talks to a network — or pretends to.
///
/// `Send + Sync` so a `Client` is shareable across tasks, which the paginated streams and any
/// concurrent porcelain command need.
pub trait Transport: Send + Sync {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>>;

    /// Named in diagnostics, so a confusing test failure says `FakeTransport` out loud.
    fn name(&self) -> &'static str {
        "transport"
    }
}

impl<T: Transport + ?Sized> Transport for std::sync::Arc<T> {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        (**self).execute(req)
    }

    fn name(&self) -> &'static str {
        (**self).name()
    }
}

// ---------------------------------------------------------------------------------- reqwest

/// The instance a [`ReqwestTransport`] sends credentials to, which decides what a redirect it
/// follows may carry: everything within the instance, nothing of gea's beyond it. See the
/// module documentation.
#[derive(Debug, Clone)]
pub struct InstanceScope {
    /// The instance's web root, `https://host[/subpath]`.
    base: reqwest::Url,
    /// The query parameters the credential adds to a request, by name.
    credential_query: Vec<&'static str>,
}

impl InstanceScope {
    /// The instance whose web root is `base` ([`Client::web_base`](crate::http::Client::web_base)):
    /// a URL is on it when [`confine`](crate::http::confine()) would accept it under `base`, so
    /// on a subpath install another path of the same host is not.
    pub fn new(base: reqwest::Url) -> Self {
        Self { base, credential_query: Vec::new() }
    }

    /// The query parameters, by name, that the credential adds to a request
    /// ([`Credentials::query_keys`](crate::http::Credentials::query_keys)): `sudo` under
    /// [`SudoStyle::Query`](crate::http::SudoStyle::Query). A redirect off the instance drops
    /// every pair with one of these names and keeps the rest byte for byte, since a signed
    /// download URL is signed over them.
    #[must_use]
    pub fn with_credential_query(mut self, keys: impl IntoIterator<Item = &'static str>) -> Self {
        self.credential_query = keys.into_iter().collect();
        self
    }

    /// The scope of a transport not given one: the origin `start` is on, every path of it.
    fn of_origin(start: &reqwest::Url) -> Self {
        let mut base = start.clone();
        base.set_path("/");
        base.set_query(None);
        base.set_fragment(None);
        Self { base, credential_query: Vec::new() }
    }

    /// Whether `url` is on the instance, as [`confine`](crate::http::confine()) judges it, or is
    /// an `https` upgrade of a URL that is: an `http` instance's own host and port (each scheme's
    /// default filled in) under `https`.
    pub(crate) fn holds(&self, url: &reqwest::Url) -> bool {
        super::confine::is_within(url, &self.base) || self.upgraded(url)
    }

    /// Whether `url` is an `https` URL that, read as `http` on the same port, is on an `http`
    /// instance.
    fn upgraded(&self, url: &reqwest::Url) -> bool {
        if self.base.scheme() != "http" || url.scheme() != "https" {
            return false;
        }
        let port = url.port_or_known_default();
        if port != self.base.port_or_known_default() {
            return false;
        }
        let mut plain = url.clone();
        plain.set_scheme("http").is_ok()
            && plain.set_port(port).is_ok()
            && super::confine::is_within(&plain, &self.base)
    }
}

/// Production transport.
pub struct ReqwestTransport {
    inner: reqwest::Client,
    /// For a hop a redirect led off the instance ([`Reach::Elsewhere`]): certificate checks on,
    /// the system's roots, no client certificate, and only the stall timeout of the connection.
    elsewhere: reqwest::Client,
    redirects: Redirects,
    /// Whether a client certificate is configured, so a handshake the server refused for want
    /// of one can say how to configure it.
    has_identity: bool,
}

/// Where a hop goes, which decides what TLS identity goes with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// The configured instance: its extra CA roots and client certificate apply.
    Instance,
    /// Another origin a redirect led to (object storage, a CDN): reached with the system's roots
    /// alone and no client certificate, so neither the user's identity nor a private CA's trust
    /// reaches a host the user did not configure.
    Elsewhere,
}

/// Who follows a redirect.
#[derive(Debug, Clone)]
enum Redirects {
    /// This transport, in [`ReqwestTransport::follow`], under the TLS policy the client was
    /// built with, for the instance it was built for (`None`: whichever origin a request starts
    /// on); the inner client follows none.
    Followed(TlsPolicy, Option<InstanceScope>),
    /// The inner client, under whatever policy its builder gave it
    /// ([`ReqwestTransport::from_client`]).
    ByClient,
}

impl fmt::Debug for ReqwestTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReqwestTransport")
    }
}

impl ReqwestTransport {
    /// Sensible CLI defaults: a short connect timeout (a wrong host should fail fast, not hang
    /// for 60 seconds) and **no** whole-request timeout, because a release-asset download or a
    /// repository migration legitimately runs for minutes. Per-request deadlines are set by the
    /// caller through [`HttpRequest::timeout`].
    pub fn new(user_agent: &str) -> Result<Self> {
        Self::with_connection(user_agent, &Connection::default())
    }

    /// As [`ReqwestTransport::new`], reaching the instance as `conn` says: its certificate
    /// checks, extra roots, client certificate and stall timeout.
    ///
    /// Redirects are followed by this transport, not by reqwest; see the module documentation.
    ///
    /// Without an [`InstanceScope`], the instance is whatever origin a request starts on; a
    /// client that knows its instance builds with [`ReqwestTransport::for_instance`].
    pub fn with_connection(user_agent: &str, conn: &Connection) -> Result<Self> {
        Self::build(user_agent, conn, None)
    }

    /// As [`ReqwestTransport::with_connection`], for the instance `scope` describes: a redirect
    /// that leaves it carries nothing of gea's, and a request is followed off it only without a
    /// body. What [`Client`](crate::http::Client) builds when it is not given a transport.
    pub fn for_instance(user_agent: &str, conn: &Connection, scope: InstanceScope) -> Result<Self> {
        Self::build(user_agent, conn, Some(scope))
    }

    fn build(user_agent: &str, conn: &Connection, scope: Option<InstanceScope>) -> Result<Self> {
        let builder = reqwest::Client::builder()
            .user_agent(user_agent)
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        let inner = conn
            .configure(builder)
            .build()
            .map_err(|e| local_failure("could not initialise the HTTP client", e))?;
        Ok(Self {
            inner,
            elsewhere: elsewhere(user_agent, conn)?,
            redirects: Redirects::Followed(conn.tls().clone(), scope),
            has_identity: conn.has_identity(),
        })
    }

    /// A transport over a client built elsewhere. Redirects are that client's business: this
    /// transport follows none itself, so a client built with `Policy::none()` sees every `3xx`.
    pub fn from_client(inner: reqwest::Client) -> Self {
        Self {
            elsewhere: inner.clone(),
            inner,
            redirects: Redirects::ByClient,
            has_identity: false,
        }
    }

    /// Send `req` once, as it is, with the TLS identity `reach` calls for.
    async fn send(&self, req: HttpRequest, reach: Reach) -> Result<reqwest::Response> {
        let host = host_of(&req.url);
        let scheme = scheme_of(&req.url);
        let client = match reach {
            Reach::Instance => &self.inner,
            Reach::Elsewhere => &self.elsewhere,
        };
        let mut rb = client.request(req.method.clone(), &req.url).headers(req.headers);
        if let Some(t) = req.timeout {
            rb = rb.timeout(t);
        }
        rb = match req.body {
            OutBody::Empty => rb,
            OutBody::Bytes { mime, data } => rb.header(http::header::CONTENT_TYPE, mime).body(data),
            OutBody::Stream { mime, src, progress } => {
                let (stream, len) = multipart::source_stream(&src, &progress).await?;
                let mut rb = rb.header(http::header::CONTENT_TYPE, mime);
                if let Some(n) = len {
                    rb = rb.header(http::header::CONTENT_LENGTH, n);
                }
                rb.body(reqwest::Body::wrap_stream(stream))
            }
            OutBody::Multipart { parts, progress } => {
                rb.multipart(multipart::build_form(&parts, &progress).await?)
            }
        };
        rb.send().await.map_err(|e| classify_reqwest(&e, &host, &scheme, self.has_identity))
    }

    /// Send `req`, following redirects the way the module documentation describes.
    async fn follow(
        &self,
        req: HttpRequest,
        tls: &TlsPolicy,
        scope: Option<&InstanceScope>,
    ) -> Result<Response> {
        let Ok(start) = reqwest::Url::parse(&req.url) else {
            // Not a URL: reqwest refuses it, with the error every other caller sees.
            return Ok(into_response(self.send(req, Reach::Instance).await?, None));
        };
        let origin;
        let scope = match scope {
            Some(scope) => scope,
            None => {
                origin = InstanceScope::of_origin(&start);
                &origin
            }
        };
        let deadline = req.timeout.map(|t| Instant::now() + t);
        let mut current = start.clone();
        let mut hop = req;
        let mut followed = 0;
        let mut off_instance = false;
        let mut reach = Reach::Instance;
        loop {
            // Kept for a `307`/`308`, which repeats the body. Only what reqwest could repeat:
            // a buffered body. A streamed one would be read again from its source, and its
            // progress counted twice.
            let replay = match &hop.body {
                OutBody::Empty | OutBody::Bytes { .. } => Some(hop.body.clone()),
                OutBody::Stream { .. } | OutBody::Multipart { .. } => None,
            };
            let (method, headers) = (hop.method.clone(), hop.headers.clone());
            if let Some(deadline) = deadline {
                hop.timeout = Some(deadline.saturating_duration_since(Instant::now()));
            }
            let resp = self.send(hop, reach).await?;

            let redirected_to = (current != start).then(|| current.to_string());
            let Some(next) = redirect_target(&resp, &current) else {
                return Ok(into_response(resp, redirected_to));
            };
            let Some((method, body, headers)) = redirected(resp.status(), method, replay, headers)
            else {
                return Ok(into_response(resp, redirected_to));
            };
            if followed == MAX_REDIRECTS {
                return Err(redirect_refused(
                    RedirectRefusal::TooMany { limit: MAX_REDIRECTS },
                    &next,
                ));
            }
            if !matches!(next.scheme(), "http" | "https") {
                let scheme = next.scheme().to_owned();
                return Err(redirect_refused(RedirectRefusal::NotHttp { scheme }, &next));
            }
            // Once off the instance, off for good: a host gea was sent to without credentials
            // does not get to choose where they are spent on the way back.
            off_instance = off_instance || !scope.holds(&next);
            // A body is the request itself, a secret's value or an issue's text, and the
            // instance is the only place it was meant for. The caller gets the redirect.
            if off_instance && !matches!(body, OutBody::Empty) {
                return Ok(into_response(resp, redirected_to));
            }
            if tls.accepts_invalid_certs() && !may_follow(&start, &next) {
                return Err(Error::new(ErrorKind::InsecureRedirectRefused {
                    from: origin_of(&start),
                    to: origin_of(&next),
                }));
            }
            followed += 1;

            let (next, headers) = if off_instance {
                (without_credential_query(next, &scope.credential_query), portable(headers))
            } else {
                (next, headers)
            };
            // The instance's CA and client certificate go to the instance alone.
            reach = if scope.holds(&next) { Reach::Instance } else { Reach::Elsewhere };
            hop = HttpRequest { method, url: next.to_string(), headers, body, timeout: None };
            current = next;
        }
    }
}

/// The client for [`Reach::Elsewhere`]: what `conn` says of the instance stays with it. Only its
/// stall timeout carries over; certificate checks stay on, as with them off a redirect off the
/// instance is refused before it gets here.
fn elsewhere(user_agent: &str, conn: &Connection) -> Result<reqwest::Client> {
    let mut b = reqwest::Client::builder()
        .user_agent(user_agent)
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(t) = conn.read_timeout() {
        b = b.read_timeout(t);
    }
    b.build().map_err(|e| local_failure("could not initialise the HTTP client", e))
}

/// How many redirects one request follows, the same as reqwest's own default.
const MAX_REDIRECTS: usize = 10;

/// The headers a request keeps on a redirect off its origin: content negotiation and transport.
/// Everything else gea set — the token, `X-Gitea-OTP`, `Sudo`, a configured `headers` entry,
/// a `-H` — is for the instance and stays there.
const PORTABLE_HEADERS: [http::HeaderName; 10] = [
    http::header::ACCEPT,
    http::header::ACCEPT_ENCODING,
    http::header::ACCEPT_LANGUAGE,
    http::header::USER_AGENT,
    http::header::RANGE,
    http::header::IF_MATCH,
    http::header::IF_NONE_MATCH,
    http::header::IF_MODIFIED_SINCE,
    http::header::IF_UNMODIFIED_SINCE,
    http::header::IF_RANGE,
];

/// The headers that describe a body, dropped with it when a redirect turns a request into a
/// `GET`.
const PAYLOAD_HEADERS: [http::HeaderName; 4] = [
    http::header::CONTENT_TYPE,
    http::header::CONTENT_LENGTH,
    http::header::CONTENT_ENCODING,
    http::header::TRANSFER_ENCODING,
];

/// Where `resp` redirects to, resolved against `current`; `None` when it is not a redirect a
/// client follows, or names nowhere readable, in which case it is the answer.
fn redirect_target(resp: &reqwest::Response, current: &reqwest::Url) -> Option<reqwest::Url> {
    let followable = [
        StatusCode::MOVED_PERMANENTLY,
        StatusCode::FOUND,
        StatusCode::SEE_OTHER,
        StatusCode::TEMPORARY_REDIRECT,
        StatusCode::PERMANENT_REDIRECT,
    ];
    if !followable.contains(&resp.status()) {
        return None;
    }
    let location = resp.headers().get(http::header::LOCATION)?.to_str().ok()?;
    current.join(location).ok()
}

/// The method, body and headers a redirect with `status` is followed with, as reqwest followed
/// it (RFC 9110 §15.4): a `303` becomes a `GET` (a `HEAD` stays one) without the body, a
/// `301` or `302` turns only a `POST` into a `GET`, and anything else repeats the method and
/// the body. `None` when the body would have to be repeated and `replay` has none to repeat:
/// the redirect itself is then the answer.
fn redirected(
    status: StatusCode,
    method: Method,
    replay: Option<OutBody>,
    mut headers: HeaderMap,
) -> Option<(Method, OutBody, HeaderMap)> {
    let to_get = match status {
        StatusCode::SEE_OTHER => {
            Some(if method == Method::HEAD { Method::HEAD } else { Method::GET })
        }
        StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND if method == Method::POST => {
            Some(Method::GET)
        }
        _ => None,
    };
    match to_get {
        Some(method) => {
            for name in &PAYLOAD_HEADERS {
                headers.remove(name);
            }
            Some((method, OutBody::Empty, headers))
        }
        None => replay.map(|body| (method, body, headers)),
    }
}

/// `headers` reduced to [`PORTABLE_HEADERS`].
fn portable(mut headers: HeaderMap) -> HeaderMap {
    let mut kept = HeaderMap::new();
    for name in &PORTABLE_HEADERS {
        for value in headers.get_all(name) {
            kept.append(name.clone(), value.clone());
        }
        headers.remove(name);
    }
    kept
}

/// `next` without the pairs of the credential's query parameters
/// ([`InstanceScope::with_credential_query`]), so a `sudo` the instance echoed into a redirect
/// does not leave it. The others are kept byte for byte: a signed download URL is signed over
/// them.
fn without_credential_query(mut next: reqwest::Url, keys: &[&str]) -> reqwest::Url {
    let Some(query) = next.query().filter(|_| !keys.is_empty()) else {
        return next;
    };
    let kept = super::encode::query_without(query, keys);
    next.set_query((!kept.is_empty()).then_some(kept.as_str()));
    next
}

/// The refusal of a redirect to `next`, which names it masked.
fn redirect_refused(reason: RedirectRefusal, next: &reqwest::Url) -> Error {
    Error::new(ErrorKind::RedirectRefused {
        reason,
        location: redact::url(next.as_str()).into_owned(),
    })
}

/// Whether a redirect from `start` to `next` stays on the instance: the same origin, or the
/// same host moving from `http` to `https` — on the default https port, or on the port it was
/// already on. Any other port on that host is another service.
///
/// Not [`confine`](crate::http::confine()), which judges the URLs a response *names* against
/// the instance's base. A redirect sees only the URL the request started at, which is not the
/// base, and this question is a different one: how far `--insecure-skip-tls-verify` reaches,
/// which is an origin, upgrade included. What a followed redirect *carries* is decided
/// separately, by [`InstanceScope`]; see the module documentation. A followed upgrade is
/// reported once by the client that sent a credential through it (see `Client::note_upgrade`),
/// since the token crossed plain http to reach it.
fn may_follow(start: &reqwest::Url, next: &reqwest::Url) -> bool {
    let upgrade = start.scheme() == "http"
        && next.scheme() == "https"
        && start.host_str() == next.host_str()
        && (next.port_or_known_default() == Some(443) || next.port() == start.port());
    origin_of(start) == origin_of(next) || upgrade
}

/// `scheme://host:port`, with the port made explicit so `https://h` and `https://h:443` agree.
fn origin_of(url: &reqwest::Url) -> String {
    format!(
        "{}://{}:{}",
        url.scheme(),
        url.host_str().unwrap_or_default(),
        url.port_or_known_default().unwrap_or_default()
    )
}

/// The [`Response`] for what reqwest answered: status, headers and the body as a stream, and
/// [`Response::redirected_to`].
fn into_response(resp: reqwest::Response, redirected_to: Option<String>) -> Response {
    let host = host_of(resp.url().as_str());
    let status = resp.status();
    let headers = resp.headers().clone();
    // `bytes_stream` keeps large downloads out of RAM. A mid-body failure becomes a
    // `Timeout { phase: Body }` rather than a connect error, which matters because the
    // retry policy treats them differently: bytes already delivered means the request
    // *was* processed.
    let body = resp.bytes_stream().map_err(move |e| classify_reqwest_body(&e, &host)).boxed();
    Response { redirected_to, ..Response::new(status, headers, body) }
}

impl Transport for ReqwestTransport {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        Box::pin(async move {
            match &self.redirects {
                Redirects::Followed(tls, scope) => self.follow(req, tls, scope.as_ref()).await,
                Redirects::ByClient => {
                    let sent = reqwest::Url::parse(&req.url).ok();
                    let resp = self.send(req, Reach::Instance).await?;
                    let redirected_to =
                        sent.filter(|sent| sent != resp.url()).map(|_| resp.url().to_string());
                    Ok(into_response(resp, redirected_to))
                }
            }
        })
    }

    fn name(&self) -> &'static str {
        "ReqwestTransport"
    }
}

/// Best-effort authority extraction, for error messages only. Never used for routing, so a
/// malformed URL yielding a slightly odd host string is harmless.
fn scheme_of(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, _)) if !scheme.is_empty() => scheme.to_ascii_lowercase(),
        // A URL we cannot read a scheme from is https as far as advice is concerned, which is
        // what the client would have used anyway.
        _ => "https".to_owned(),
    }
}

fn host_of(url: &str) -> String {
    crate::types::typed_url::authority_of(url)
}

/// Split a reqwest failure into the taxonomy the renderer can give advice for.
///
/// reqwest's own predicates only distinguish connect/timeout/body, so the finer distinctions —
/// DNS versus TCP versus certificate, and specifically *private CA* — come from walking the
/// source chain. String matching on an error chain is unlovely, but the alternative is telling
/// a user behind a corporate CA "connection failed", which sends them to debug their network
/// instead of their trust store.
fn classify_reqwest(e: &reqwest::Error, host: &str, scheme: &str, has_identity: bool) -> Error {
    let chain = error_chain(e);
    // What the failure was is read from its causes alone. reqwest's own message names the
    // request URL, and a repository called `certificate-manager` or `proxy` must not decide it.
    let lower =
        std::error::Error::source(e).map(error_chain).unwrap_or_default().to_ascii_lowercase();

    if e.is_timeout() {
        // A timeout opening the connection (the TCP connect or the TLS handshake) sent nothing.
        // Any other came before a response head, so nothing was necessarily processed. Both are
        // retryable for idempotent methods; only the first is safe to repeat for a write.
        let phase = if e.is_connect() { Phase::Connect } else { Phase::Headers };
        return Error::new(ErrorKind::Timeout {
            host: host.to_owned(),
            after: Duration::ZERO,
            phase,
        });
    }

    if is_dns(&lower) {
        return Error::new(ErrorKind::Dns { host: host.to_owned() });
    }

    // The server's alert when it wants a client certificate and was sent none (TLS 1.3 names
    // it). Told apart from other handshake failures because its remedy is a setting.
    if !has_identity
        && (lower.contains("certificaterequired") || lower.contains("certificate required"))
    {
        return Error::new(ErrorKind::Tls {
            host: host.to_owned(),
            cause: chain,
            problem: TlsProblem::ClientCertificateRequired,
        });
    }

    // A TLS failure that a second attempt would meet again is `Tls`, which is never retried.
    // A handshake that was only interrupted (cut short, reset, timed out) falls through to
    // `Connect`, which the retry policy may repeat.
    if let Some(problem) = tls_problem(&lower) {
        return Error::new(ErrorKind::Tls { host: host.to_owned(), cause: chain, problem });
    }

    if lower.contains("proxy") {
        return Error::new(ErrorKind::Proxy { proxy: host.to_owned(), cause: chain });
    }

    if e.is_connect() || e.is_request() {
        let (h, port) = split_port(host);
        return Error::new(ErrorKind::Connect {
            host: h,
            port,
            cause: chain,
            scheme: scheme.to_owned(),
        });
    }

    Error::new(ErrorKind::Connect {
        host: host.to_owned(),
        port: 0,
        cause: chain,
        scheme: scheme.to_owned(),
    })
}

/// A failure *after* the response head arrived. The request reached the server and was
/// processed, so this is never safely retryable for a mutating method.
fn classify_reqwest_body(e: &reqwest::Error, host: &str) -> Error {
    if e.is_timeout() {
        return Error::new(ErrorKind::Timeout {
            host: host.to_owned(),
            after: Duration::ZERO,
            phase: Phase::Body,
        });
    }
    Error::new(ErrorKind::Io(std::io::Error::other(error_chain(e))))
}

fn is_dns(lower: &str) -> bool {
    lower.contains("dns error")
        || lower.contains("failed to lookup address")
        || lower.contains("name or service not known")
        || lower.contains("nodename nor servname")
        || lower.contains("temporary failure in name resolution")
        || lower.contains("no such host")
}

/// The TLS failure an error chain (lowercased) records, when it is one a second attempt would
/// meet again: a certificate this machine does not accept, a server answering in plain HTTP, or
/// two ends that cannot agree on a handshake.
///
/// `None` for anything else, including a handshake that was only interrupted (the peer closed
/// or reset the connection, or it ran out of time) or an alert such as `InternalError`: those
/// may go differently on the next attempt, and are connection failures the retry policy can
/// repeat.
fn tls_problem(lower: &str) -> Option<TlsProblem> {
    // Before the trust failures, whose `certificate` match these alerts would otherwise meet:
    // the server refusing the certificate this end did not present is no fault of its own.
    if asks_for_a_client_certificate(lower) {
        return Some(TlsProblem::ClientCertificate);
    }
    if is_trust_failure(lower) {
        // `UnknownIssuer` is what rustls reports for a certificate signed by a CA that is not in
        // the trust store — i.e. the corporate/self-hosted case, which has a completely
        // different remedy from an expired or mismatched certificate.
        let private_ca = lower.contains("unknownissuer")
            || lower.contains("unknown issuer")
            || lower.contains("self-signed")
            || lower.contains("self signed")
            || lower.contains("unable to get local issuer");
        return Some(if private_ca {
            TlsProblem::UntrustedIssuer
        } else {
            TlsProblem::Certificate
        });
    }
    if reads_as_plaintext(lower) {
        return Some(TlsProblem::Plaintext);
    }
    let refused = [
        "handshakefailure",
        "handshake failure",
        "protocolversion",
        "protocol version",
        "peer is incompatible",
        "peerincompatible",
        "corrupt message",
        "no shared cipher",
        "insufficientsecurity",
    ];
    refused.iter().any(|sign| lower.contains(sign)).then_some(TlsProblem::Handshake)
}

/// Whether an error chain (lowercased) is the server's alert that it wants a client
/// certificate: rustls names the alerts `CertificateRequired` and `BadCertificate`, OpenSSL
/// `tlsv13 alert certificate required` and `sslv3 alert bad certificate`.
fn asks_for_a_client_certificate(lower: &str) -> bool {
    ["certificaterequired", "certificate required", "badcertificate", "bad certificate"]
        .iter()
        .any(|alert| lower.contains(alert))
}

/// Whether an error chain (lowercased) is a certificate or trust failure.
fn is_trust_failure(lower: &str) -> bool {
    lower.contains("certificate")
        || lower.contains("invalid peer")
        || lower.contains("unknownissuer")
        || lower.contains("unknown issuer")
        || lower.contains("self-signed")
        || lower.contains("self signed")
        || lower.contains("unable to get local issuer")
        || lower.contains("notvalidforname")
}

/// Flatten a `source()` chain into one line, deduplicating the repetition that
/// reqwest/hyper/rustls layering produces.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut cur: Option<&dyn std::error::Error> = Some(e);
    while let Some(err) = cur {
        let s = err.to_string();
        if !parts.iter().any(|p| p == &s || p.contains(&s)) {
            parts.push(s);
        }
        cur = err.source();
    }
    parts.join(": ")
}

/// `host[:port]` as the host and the port, with `0` for no port or one that does not parse:
/// the error names the host either way, and `0` reads as "not given".
fn split_port(authority: &str) -> (String, u16) {
    match hosts::split_port(authority) {
        Ok((h, port)) => (h.to_owned(), port.unwrap_or(0)),
        Err(_) => (authority.to_owned(), 0),
    }
}

// ------------------------------------------------------------------------------------- fake

/// A canned response.
#[derive(Clone, Debug)]
pub struct Canned {
    pub status: StatusCode,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    /// Where a redirect the fake pretends to have followed landed: the response's
    /// [`Response::redirected_to`].
    pub redirected_to: Option<String>,
}

impl Canned {
    pub fn new(status: u16) -> Self {
        Self {
            status: StatusCode::from_u16(status).expect("test used an invalid status code"),
            headers: Vec::new(),
            body: Bytes::new(),
            redirected_to: None,
        }
    }

    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self::new(status)
            .with_header("content-type", "application/json;charset=utf-8")
            .with_body(body.into())
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self::new(status)
            .with_header("content-type", "text/plain;charset=utf-8")
            .with_body(body.into())
    }

    pub fn html(status: u16, body: impl Into<String>) -> Self {
        Self::new(status).with_header("content-type", "text/html").with_body(body.into())
    }

    pub fn bytes(status: u16, mime: &str, body: impl Into<Bytes>) -> Self {
        Self::new(status).with_header("content-type", mime).with_body(body)
    }

    pub fn with_body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    /// Answer as if a redirect to `url` had been followed.
    pub fn with_redirect_to(mut self, url: impl Into<String>) -> Self {
        self.redirected_to = Some(url.into());
        self
    }
}

/// One request the fake saw, kept so tests can assert on what we *would* have sent.
#[derive(Clone, Debug)]
pub struct RecordedCall {
    pub method: Method,
    pub url: String,
    /// Path only, no query — the same key routes match on.
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    /// Present for buffered bodies; `None` for streamed ones, which the fake does not read.
    pub body: Option<Bytes>,
}

impl RecordedCall {
    /// A query parameter's value, or `None`. Repeated keys return the first.
    pub fn query_param(&self, key: &str) -> Option<&str> {
        self.query.split('&').find_map(|p| {
            let (k, v) = p.split_once('=')?;
            (k == key).then_some(v)
        })
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn body_str(&self) -> String {
        self.body.as_deref().map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_default()
    }
}

type Handler = Box<dyn Fn(&RecordedCall) -> Canned + Send + Sync>;

struct Route {
    method: Method,
    path: String,
    handler: Handler,
}

/// In-memory transport for unit tests: match on `(method, path)`, return a canned response.
///
/// Routes match the **path only**, deliberately. Pagination varies only the query string, so a
/// query-sensitive match would force every pagination test to spell out three nearly identical
/// route keys; instead, [`FakeTransport::on_fn`] hands the whole call to a closure that can
/// branch on `?page=`.
pub struct FakeTransport {
    routes: Vec<Route>,
    fallback: Option<Canned>,
    calls: Mutex<Vec<RecordedCall>>,
}

impl fmt::Debug for FakeTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeTransport").field("routes", &self.routes.len()).finish()
    }
}

impl Default for FakeTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeTransport {
    pub fn new() -> Self {
        Self { routes: Vec::new(), fallback: None, calls: Mutex::new(Vec::new()) }
    }

    /// Answer `(method, path)` with a fixed response, every time.
    pub fn on(self, method: Method, path: &str, canned: Canned) -> Self {
        self.on_fn(method, path, move |_| canned.clone())
    }

    /// Answer `(method, path)` from a closure that sees the whole request.
    pub fn on_fn<F>(mut self, method: Method, path: &str, f: F) -> Self
    where
        F: Fn(&RecordedCall) -> Canned + Send + Sync + 'static,
    {
        self.routes.push(Route { method, path: path.to_owned(), handler: Box::new(f) });
        self
    }

    /// Answer `(method, path)` with each response in turn; the last repeats once exhausted.
    ///
    /// Repeating rather than erroring is deliberate: a pagination bug that requests one page
    /// too many should be caught by an assertion on the item count or the call count, with a
    /// message about pagination — not by an opaque "no canned response left".
    pub fn on_sequence(self, method: Method, path: &str, replies: Vec<Canned>) -> Self {
        assert!(!replies.is_empty(), "on_sequence needs at least one reply");
        let n = Mutex::new(0usize);
        self.on_fn(method, path, move |_| {
            let mut i = n.lock().unwrap_or_else(PoisonError::into_inner);
            let idx = (*i).min(replies.len() - 1);
            *i += 1;
            replies[idx].clone()
        })
    }

    /// Answer anything unmatched. Without this, an unmatched request is a loud error naming the
    /// registered routes.
    pub fn fallback(mut self, canned: Canned) -> Self {
        self.fallback = Some(canned);
        self
    }

    /// Everything that was requested, in order.
    pub fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn call_count(&self) -> usize {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).len()
    }

    /// Calls matching a `(method, path)` pair, which is what most assertions want.
    pub fn calls_to(&self, method: &Method, path: &str) -> Vec<RecordedCall> {
        self.calls().into_iter().filter(|c| c.method == method && c.path == path).collect()
    }
}

/// Does this error chain (lowercased) look like TLS talking to a plain-HTTP server?
///
/// rustls reports it as `received corrupt message of type InvalidContentType`: it read the first
/// bytes of an HTTP response where a TLS record should have been. The distinction is worth
/// drawing because the usual remedy for a failed connect is to check the port, and here the port
/// is right — it is `https://` that is wrong.
fn reads_as_plaintext(lower: &str) -> bool {
    lower.contains("invalidcontenttype") || lower.contains("invalid content type")
}

impl Transport for FakeTransport {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        let (path, query) = split_path_query(&req.url);
        let call = RecordedCall {
            method: req.method.clone(),
            url: req.url.clone(),
            path: path.clone(),
            query,
            headers: req
                .headers
                .iter()
                .map(|(n, v)| {
                    (n.as_str().to_owned(), v.to_str().unwrap_or("<non-utf8>").to_owned())
                })
                .collect(),
            body: match &req.body {
                OutBody::Bytes { data, .. } => Some(data.clone()),
                _ => None,
            },
        };
        self.calls.lock().unwrap_or_else(PoisonError::into_inner).push(call.clone());

        let reply = self
            .routes
            .iter()
            .find(|r| r.method == req.method && r.path == path)
            .map(|r| (r.handler)(&call))
            .or_else(|| self.fallback.clone());

        Box::pin(async move {
            let Some(reply) = reply else {
                let known: Vec<String> =
                    self.routes.iter().map(|r| format!("{} {}", r.method, r.path)).collect();
                return Err(usage(format!(
                    "FakeTransport has no canned response for {} {path}; registered: [{}]",
                    req.method,
                    known.join(", ")
                )));
            };
            let mut headers = HeaderMap::new();
            for (n, v) in &reply.headers {
                headers.append(
                    http::HeaderName::from_bytes(n.as_bytes()).expect("test header name"),
                    http::HeaderValue::from_str(v).expect("test header value"),
                );
            }
            Ok(Response {
                redirected_to: reply.redirected_to,
                ..Response::from_bytes(reply.status, headers, reply.body)
            })
        })
    }

    fn name(&self) -> &'static str {
        "FakeTransport"
    }
}

/// Split an absolute URL into (path, query). Used only by the fake, so it stays simple.
fn split_path_query(url: &str) -> (String, String) {
    let after_scheme = url.split_once("://").map_or(url, |(_, r)| r);
    let from_path = after_scheme.find('/').map_or("/", |i| &after_scheme[i..]);
    let from_path = from_path.split('#').next().unwrap_or(from_path);
    match from_path.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (from_path.to_owned(), String::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::InsecureSource;

    /// A plain-HTTP server on `127.0.0.1` that redirects `/start` to `location` (with `{port}`
    /// filled in) and answers anything else `200 ok`. Plain HTTP is enough: the redirect policy
    /// is chosen by the TLS policy, not by the scheme of the request.
    fn redirecting_server(location: &'static str) -> u16 {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let reply = if first.contains("/start") {
                    let to = location.replace("{port}", &port.to_string());
                    // `Connection: close` on every reply: the server answers one request per
                    // connection, and without it the client may reuse a socket this thread has
                    // already dropped, which fails intermittently with "connection reset".
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_owned()
                };
                let mut out = stream;
                let _ = out.write_all(reply.as_bytes());
            }
        });
        port
    }

    /// A server whose every path redirects to the next one, `/0` → `/1` → …, on the same origin,
    /// counting the requests it served.
    fn endless_redirects() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let served = std::sync::Arc::new(AtomicUsize::new(0));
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
                let n = count.fetch_add(1, Ordering::SeqCst) + 1;
                let reply = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/{n}\r\n\
                     Content-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let mut out = stream;
                let _ = out.write_all(reply.as_bytes());
            }
        });
        (port, served)
    }

    /// Bug this prevents: one TLS policy stopping a hop earlier (or later) than the other, or
    /// than reqwest's default of ten, so the same redirect chain succeeds with the flag and
    /// fails without it.
    #[tokio::test]
    async fn both_policies_follow_the_same_number_of_redirects() {
        use std::sync::atomic::Ordering;
        let mut counts = Vec::new();
        for tls in [TlsPolicy::Verify, TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag)] {
            let (port, served) = endless_redirects();
            let t =
                ReqwestTransport::with_connection("gitea-core/test", &Connection::with_tls(tls))
                    .expect("transport");
            t.execute(get(&format!("http://127.0.0.1:{port}/0"))).await.expect_err("endless");
            counts.push(served.load(Ordering::SeqCst));
        }
        assert_eq!(counts[0], counts[1], "same hop count with the policy on and off");
        assert_eq!(counts[0], MAX_REDIRECTS + 1, "the original request plus MAX_REDIRECTS hops");
    }

    /// Bug this prevents: a redirect loop, or a redirect to a `file:` URL, reported as a refused
    /// connection to port 0 — network advice for a server's answer, and retried as though the
    /// network might clear it. Each is its own refusal, which names where it was pointed.
    #[tokio::test]
    async fn a_redirect_chain_gea_will_not_follow_is_its_own_refusal() {
        let (port, _) = endless_redirects();
        let t = ReqwestTransport::new("gitea-core/test").expect("t");
        let err = t.execute(get(&format!("http://127.0.0.1:{port}/0"))).await.expect_err("loop");
        let ErrorKind::RedirectRefused { reason, location } = err.kind() else {
            panic!("{:?}", err.kind())
        };
        assert_eq!(reason, &RedirectRefusal::TooMany { limit: MAX_REDIRECTS });
        assert_eq!(location, &format!("http://127.0.0.1:{port}/{}", MAX_REDIRECTS + 1));
        assert_eq!(err.exit_code(), 1);

        let (port, seen) = recording_server(302, "file:///etc/passwd?token=s3cret");
        let req = credentialed(Method::GET, port, OutBody::Empty);
        let err = t.execute(req).await.expect_err("not http");
        let ErrorKind::RedirectRefused { reason, location } = err.kind() else {
            panic!("{:?}", err.kind())
        };
        assert_eq!(reason, &RedirectRefusal::NotHttp { scheme: "file".to_owned() });
        assert_eq!(location, "file:///etc/passwd?token=<redacted>");
        assert_eq!(seen.lock().expect("log").len(), 1);
    }

    async fn fetch(tls: TlsPolicy, port: u16) -> Result<Response> {
        let t = ReqwestTransport::with_connection("gitea-core/test", &Connection::with_tls(tls))
            .expect("transport");
        t.execute(get(&format!("http://127.0.0.1:{port}/start"))).await
    }

    /// Bug this prevents: a TLS failure other than an untrusted certificate (a handshake the
    /// server cut short, a protocol error, an alert such as `InternalError`) classified as `Tls`,
    /// which is never retried, so one blip failed an idempotent read a second attempt would have
    /// answered. Only a certificate or trust failure, the same on every attempt, is `Tls`.
    ///
    /// And the other way: a handshake the two ends can never agree on (no common protocol
    /// version, a handshake-failure alert, a reply that is not TLS, plain HTTP on a TLS port)
    /// was a retried `Connect`, so every attempt met the same refusal and the advice was about
    /// the network. Those are `Tls`, never retried, with advice about TLS.
    #[test]
    fn only_an_interrupted_handshake_is_retried() {
        use TlsProblem::*;
        let classes = [
            ("invalid peer certificate: unknownissuer", Some(UntrustedIssuer)),
            (
                "error:0a000086:ssl routines::certificate verify failed: self-signed certificate",
                Some(UntrustedIssuer),
            ),
            ("invalid peer certificate: expired", Some(Certificate)),
            // The server's alerts about the certificate this end did not present.
            ("received fatal alert: certificaterequired", Some(ClientCertificate)),
            ("received fatal alert: badcertificate", Some(ClientCertificate)),
            ("error:0a000412:ssl routines::sslv3 alert bad certificate", Some(ClientCertificate)),
            (
                "error:0a00045c:ssl routines::tlsv13 alert certificate required",
                Some(ClientCertificate),
            ),
            ("tls handshake eof: invalid peer certificate: notvalidforname", Some(Certificate)),
            ("received corrupt message of type invalidcontenttype", Some(Plaintext)),
            ("received fatal alert: handshakefailure", Some(Handshake)),
            ("received fatal alert: protocolversion", Some(Handshake)),
            ("tls: peer is incompatible: protocol version", Some(Handshake)),
            ("peer is incompatible: nocipherSuitesInCommon", Some(Handshake)),
            ("received corrupt message of type messagetoolarge", Some(Handshake)),
            ("tls handshake eof", None),
            (
                "client error (connect): tls handshake: connection reset by peer (os error 104)",
                None,
            ),
            ("tls: unexpected eof while reading", None),
            ("connection closed before message completed", None),
            ("received fatal alert: internalerror", None),
            ("connection refused (os error 111)", None),
        ];
        for (chain, want) in classes {
            assert_eq!(tls_problem(&chain.to_ascii_lowercase()), want, "{chain}");
        }
    }

    /// End to end: a server that answers the ClientHello in plain HTTP is a `Tls` failure that
    /// says so, and the retry policy does not repeat it.
    #[tokio::test]
    async fn a_plain_http_server_on_a_tls_port_is_tls_and_not_retried() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut hello = [0u8; 512];
                let _ = stream.read(&mut hello);
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
            }
        });
        let t = ReqwestTransport::new("gitea-core/test").expect("transport");
        let err = t.execute(get(&format!("https://127.0.0.1:{port}/"))).await.expect_err("plain");
        let ErrorKind::Tls { problem, host, .. } = err.kind() else { panic!("{:?}", err.kind()) };
        assert_eq!(
            (*problem, host.as_str()),
            (TlsProblem::Plaintext, &*format!("127.0.0.1:{port}"))
        );
        let policy = crate::http::retry::RetryPolicy::default();
        let decision = policy.on_transport(&http::Method::GET, err.kind(), 1, true, 0.5);
        assert!(!decision.is_retry(), "{decision:?}");
    }

    /// Bug this prevents: a connection that never finished opening reported as a timeout waiting
    /// for a response, whose advice says the request was sent and a write may have completed,
    /// when nothing was sent at all.
    #[tokio::test]
    async fn a_timeout_opening_the_connection_is_a_connect_phase_timeout() {
        // Accepts, then never answers the ClientHello: the TLS handshake, part of opening the
        // connection, runs into the connect timeout.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let held: Vec<_> = listener.incoming().take(4).flatten().collect();
            std::thread::sleep(Duration::from_secs(5));
            drop(held);
        });
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(200))
            .build()
            .expect("client");
        let t = ReqwestTransport::from_client(client);
        let err = t.execute(get(&format!("https://127.0.0.1:{port}/"))).await.expect_err("timeout");
        match err.kind() {
            ErrorKind::Timeout { phase, .. } => assert_eq!(*phase, Phase::Connect),
            other => panic!("{other:?}"),
        }
        let rendered = crate::error::render::render(&err, crate::error::render::Color::Never);
        assert!(rendered.contains("nothing was sent"), "{rendered}");
    }

    /// The same, end to end: a listener that closes every connection before answering the
    /// ClientHello is a `Connect` failure, which the retry policy repeats for an idempotent read.
    #[tokio::test]
    async fn a_server_closing_during_the_handshake_is_a_retryable_connect_failure() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                drop(stream);
            }
        });
        let t = ReqwestTransport::new("gitea-core/test").expect("transport");
        let err = t.execute(get(&format!("https://127.0.0.1:{port}/"))).await.expect_err("closed");
        assert!(matches!(err.kind(), ErrorKind::Connect { .. }), "{:?}", err.kind());
        let policy = crate::http::retry::RetryPolicy::default();
        let decision = policy.on_transport(&http::Method::GET, err.kind(), 1, true, 0.5);
        assert!(decision.is_retry(), "{decision:?}");
    }

    /// Bug this prevents: the request URL, which reqwest's own message carries, steering the
    /// classification. A repository named `certificate-manager` whose connection was reset was
    /// read as a certificate failure, never retried, with advice about the trust store; one named
    /// like a proxy was read as a proxy failure. Only the error's causes are read.
    #[tokio::test]
    async fn the_request_url_never_decides_what_a_transport_failure_was() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                drop(stream);
            }
        });
        let t = ReqwestTransport::new("gitea-core/test").expect("transport");
        for path in [
            "api/v1/repos/o/certificate-manager",
            "api/v1/repos/o/unknownissuer-self-signed",
            "api/v1/repos/o/proxy",
        ] {
            let url = format!("https://127.0.0.1:{port}/{path}");
            let err = t.execute(get(&url)).await.expect_err("closed");
            assert!(matches!(err.kind(), ErrorKind::Connect { .. }), "{path}: {:?}", err.kind());
            let policy = crate::http::retry::RetryPolicy::default();
            let decision = policy.on_transport(&http::Method::GET, err.kind(), 1, true, 0.5);
            assert!(decision.is_retry(), "{path}: {decision:?}");
        }
    }

    #[test]
    fn only_the_same_origin_or_an_https_upgrade_of_the_host_is_followed() {
        let u = |s: &str| reqwest::Url::parse(s).expect("a url");
        assert!(may_follow(&u("https://git.example.org/a"), &u("https://git.example.org:443/b")));
        assert!(may_follow(&u("http://git.example.org/a"), &u("https://git.example.org/b")));
        assert!(may_follow(&u("http://git.example.org:8080/a"), &u("https://git.example.org/b")));
        assert!(may_follow(
            &u("http://git.example.org:8080/a"),
            &u("https://git.example.org:8080/")
        ));
        assert!(!may_follow(&u("http://git.example.org/a"), &u("https://git.example.org:8443/b")));
        assert!(!may_follow(&u("http://git.example.org:8080/a"), &u("https://git.example.org:9/")));
        assert!(!may_follow(&u("https://git.example.org/a"), &u("http://git.example.org/b")));
        assert!(!may_follow(&u("https://git.example.org/a"), &u("https://git.example.org:8443/")));
        assert!(!may_follow(&u("https://git.example.org/a"), &u("https://cdn.example.net/x")));
    }

    /// Bug this prevents: an instance on `http://h:3000` that upgrades to `https://h:3000` losing
    /// the credential on the way, so every request after the upgrade failed as anonymous. An
    /// upgrade stays on the instance when only the scheme changed: the same host, and the same
    /// port once each scheme's default is filled in. `http://h` to `https://h` moves from 80 to
    /// 443, another service as far as gea can tell, and is off it.
    #[test]
    fn an_https_upgrade_on_the_same_host_and_port_stays_on_the_instance() {
        let u = |s: &str| reqwest::Url::parse(s).expect("a url");
        let on = |base: &str, url: &str| InstanceScope::new(u(base)).holds(&u(url));
        assert!(on("http://h:3000", "https://h:3000/x"));
        assert!(on("http://h:3000/gitea", "https://h:3000/gitea/x"));
        assert!(on("http://h:443", "https://h/x"));
        assert!(on("http://h", "https://h:80/x"));
        assert!(!on("http://h", "https://h/x"), "80 to 443 is a port change");
        assert!(!on("http://h:3000", "https://h/x"));
        assert!(!on("http://h:3000/gitea", "https://h:3000/other-app"));
        assert!(!on("http://h:3000", "https://other:3000/x"));
        assert!(!on("https://h:3000", "http://h:3000/x"), "a downgrade is never on it");
        let origin = InstanceScope::of_origin(&u("http://h:3000/api/v1/user?sudo=bob"));
        assert!(origin.holds(&u("https://h:3000/elsewhere")));
        assert!(!origin.holds(&u("https://h/elsewhere")));
    }

    /// Bug this prevents: `--insecure-skip-tls-verify` following a redirect to another host with
    /// certificate checks still off, extending the relaxation — and the token — to a host the
    /// user never named. `localhost` and `127.0.0.1` are different origins, which is the point.
    #[tokio::test]
    async fn with_verification_off_a_redirect_to_another_origin_is_refused() {
        let port = redirecting_server("http://localhost:{port}/next");
        let err = fetch(TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag), port)
            .await
            .expect_err("refused");
        let ErrorKind::InsecureRedirectRefused { from, to } = err.kind() else {
            panic!("{:?}", err.kind())
        };
        assert_eq!(from, &format!("http://127.0.0.1:{port}"));
        assert_eq!(to, &format!("http://localhost:{port}"));

        // With verification on, the same redirect is followed as before.
        let ok = fetch(TlsPolicy::Verify, port).await.expect("followed");
        assert_eq!(ok.status, 200);
    }

    #[tokio::test]
    async fn with_verification_off_a_redirect_within_the_instance_is_followed() {
        let port = redirecting_server("http://127.0.0.1:{port}/next");
        let ok = fetch(TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag), port)
            .await
            .expect("same origin");
        assert_eq!(ok.status, 200);
    }

    /// One request as a [`recording_server`] read it.
    #[derive(Debug, Clone)]
    struct Seen {
        /// `GET /next?x=1`: the method and the request target.
        line: String,
        /// Header names lowercased.
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Seen {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
        }
    }

    /// A plain-HTTP server on `127.0.0.1` that answers `/start` with `status` and `Location:
    /// location` (`{port}` filled in) and anything else with `200` and a `payload` body,
    /// recording every request it reads. `localhost:{port}` reaches the same server under
    /// another origin, which is how a test redirects "to another host" without a second one.
    fn recording_server(
        status: u16,
        location: &'static str,
    ) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut headers = Vec::new();
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    if let Some((n, v)) = line.trim_end().split_once(':') {
                        headers.push((n.trim().to_ascii_lowercase(), v.trim().to_owned()));
                    }
                    line.clear();
                }
                let len = headers
                    .iter()
                    .find(|(n, _)| n == "content-length")
                    .and_then(|(_, v)| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = vec![0; len];
                let _ = reader.read_exact(&mut body);
                let target = first.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
                let start = target.contains("/start");
                log.lock().expect("log").push(Seen {
                    line: target,
                    headers,
                    body: String::from_utf8_lossy(&body).into_owned(),
                });
                let reply = if start {
                    let to = location.replace("{port}", &port.to_string());
                    format!(
                        "HTTP/1.1 {status} Moved\r\nLocation: {to}\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                    )
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload"
                        .to_owned()
                };
                let mut out = stream;
                let _ = out.write_all(reply.as_bytes());
            }
        });
        (port, seen)
    }

    /// The request gea sends to an instance: a token, a one-time code, `Sudo` as a header and as
    /// a query parameter, a configured or `-H` header, and the standard headers a download needs.
    fn credentialed(method: Method, port: u16, body: OutBody) -> HttpRequest {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("authorization", "token s3cret"),
            ("x-gitea-otp", "123456"),
            ("sudo", "bob"),
            ("x-configured", "from-config"),
            ("accept", "application/octet-stream"),
            ("range", "bytes=0-"),
        ] {
            headers.insert(name, value.parse().expect("header value"));
        }
        HttpRequest {
            method,
            url: format!("http://127.0.0.1:{port}/start?sudo=bob&page=2"),
            headers,
            body,
            timeout: None,
        }
    }

    async fn follow(
        tls: TlsPolicy,
        req: HttpRequest,
        seen: &std::sync::Mutex<Vec<Seen>>,
    ) -> (Response, Seen) {
        let t = ReqwestTransport::with_connection("gitea-core/test", &Connection::with_tls(tls))
            .expect("transport");
        let resp = t.execute(req).await.expect("followed");
        let last = seen.lock().expect("log").last().cloned().expect("a request reached it");
        (resp, last)
    }

    /// Bug this prevents: a redirect to another host (an S3 or CDN release download) carrying
    /// `X-Gitea-OTP`, `Sudo`, a configured header and a query-style `sudo` with it. reqwest
    /// drops only `Authorization` and `Cookie`; every other credential gea added went along.
    /// The download itself must still arrive.
    #[tokio::test]
    async fn a_redirect_to_another_origin_carries_no_credential_and_still_delivers() {
        let (port, seen) =
            recording_server(302, "http://localhost:{port}/next?sudo=bob&X-Amz-Signature=abc");
        let req = credentialed(Method::GET, port, OutBody::Empty);
        let (resp, seen) = send_in(scope(port, ""), req, &seen).await;
        let hop = seen.last().expect("followed");

        assert_eq!(resp.status, 200);
        assert_eq!(&resp.bytes().await.expect("body")[..], b"payload");
        assert_eq!(hop.header("host"), Some(format!("localhost:{port}").as_str()));
        for credential in ["authorization", "x-gitea-otp", "sudo", "x-configured", "cookie"] {
            assert_eq!(hop.header(credential), None, "{credential} reached another origin");
        }
        assert_eq!(hop.header("accept"), Some("application/octet-stream"));
        assert_eq!(hop.header("range"), Some("bytes=0-"));
        assert!(hop.header("referer").is_none(), "the instance URL named to another origin");
        assert_eq!(hop.line, "GET /next?X-Amz-Signature=abc", "sudo= dropped, the CDN's kept");
    }

    /// The instance at `base` on a [`recording_server`]'s port, whose credential puts `sudo` in
    /// the query.
    fn scope(port: u16, base: &str) -> InstanceScope {
        let base = format!("http://127.0.0.1:{port}{base}");
        InstanceScope::new(reqwest::Url::parse(&base).expect("a base"))
            .with_credential_query(["sudo"])
    }

    /// `req` sent through a transport for `scope`, and every request the server read.
    async fn send_in(
        scope: InstanceScope,
        req: HttpRequest,
        seen: &std::sync::Mutex<Vec<Seen>>,
    ) -> (Response, Vec<Seen>) {
        let t = ReqwestTransport::for_instance("gitea-core/test", &Connection::default(), scope)
            .expect("transport");
        let resp = t.execute(req).await.expect("answered");
        (resp, seen.lock().expect("log").clone())
    }

    /// Bug this prevents: "off the instance" read as "off the origin", so on a subpath install
    /// (`example.org/gitea`) a redirect to another application on the same host
    /// (`example.org/other-app`) went with the token. The instance is its base path, as
    /// [`confine`](crate::http::confine()) reads it; within it, everything goes along.
    #[tokio::test]
    async fn a_redirect_out_of_a_subpath_install_is_off_the_instance() {
        for (location, kept) in [
            ("/other-app/next?sudo=bob", false),
            ("/gitea-admin/next?sudo=bob", false),
            ("/gitea/next?sudo=bob", true),
        ] {
            let (port, seen) = recording_server(302, location);
            let mut req = credentialed(Method::GET, port, OutBody::Empty);
            req.url = format!("http://127.0.0.1:{port}/gitea/start?sudo=bob");
            let (resp, seen) = send_in(scope(port, "/gitea"), req, &seen).await;
            let hop = seen.last().expect("followed");

            assert_eq!(resp.status, 200, "{location}");
            for credential in ["authorization", "x-gitea-otp", "sudo", "x-configured"] {
                assert_eq!(hop.header(credential).is_some(), kept, "{location}: {credential}");
            }
            let sent = if kept { location } else { location.trim_end_matches("?sudo=bob") };
            assert_eq!(hop.line, format!("GET {sent}"), "{location}");
        }
    }

    /// Bug this prevents: every pair of the original URL stripped from a redirect off the
    /// instance, so a signed CDN URL that happened to share one (`page=2`) arrived without it
    /// and its signature no longer matched. Only the credential's own pairs are gea's to keep
    /// back; a transport given no instance knows of none and strips no query.
    #[tokio::test]
    async fn off_the_instance_only_the_credential_query_is_stripped() {
        let location = "http://localhost:{port}/next?page=2&sudo=bob&sudo=eve&X-Amz-Signature=abc";
        let (port, seen) = recording_server(302, location);
        let req = credentialed(Method::GET, port, OutBody::Empty);
        let (_, seen) = send_in(scope(port, ""), req, &seen).await;
        assert_eq!(seen[1].line, "GET /next?page=2&X-Amz-Signature=abc");

        let (port, seen) = recording_server(302, location);
        let req = credentialed(Method::GET, port, OutBody::Empty);
        let (_, hop) = follow(TlsPolicy::Verify, req, &seen).await;
        assert_eq!(hop.line, "GET /next?page=2&sudo=bob&sudo=eve&X-Amz-Signature=abc");
        assert_eq!(hop.header("authorization"), None);
    }

    /// The same redirect within the instance keeps everything, under both TLS policies.
    #[tokio::test]
    async fn a_redirect_within_the_origin_keeps_every_credential() {
        for tls in [TlsPolicy::Verify, TlsPolicy::AcceptInvalidCerts(InsecureSource::Flag)] {
            let (port, seen) = recording_server(302, "/next?sudo=bob&page=2");
            let req = credentialed(Method::GET, port, OutBody::Empty);
            let (resp, hop) = follow(tls.clone(), req, &seen).await;

            assert_eq!(resp.status, 200, "{tls:?}");
            for (name, value) in [
                ("authorization", "token s3cret"),
                ("x-gitea-otp", "123456"),
                ("sudo", "bob"),
                ("x-configured", "from-config"),
            ] {
                assert_eq!(hop.header(name), Some(value), "{tls:?}: {name}");
            }
            assert_eq!(hop.line, "GET /next?sudo=bob&page=2", "{tls:?}");
        }
    }

    /// Method and body across a redirect, as reqwest treated them: `303` becomes a `GET` without
    /// the body, `307` repeats the method and the body, and a `POST` answered `301` or `302`
    /// becomes a `GET` too, which off the instance is followed like any download.
    #[tokio::test]
    async fn a_redirect_keeps_or_drops_the_method_and_body_by_status() {
        let json = || OutBody::Bytes {
            mime: "application/json".to_owned(),
            data: Bytes::from_static(br#"{"a":1}"#),
        };
        for (status, location, line, body, content_type) in [
            (303, "/next", "GET /next", "", None),
            (307, "/next", "POST /next", r#"{"a":1}"#, Some("application/json")),
            (303, "http://localhost:{port}/next", "GET /next", "", None),
            (301, "http://localhost:{port}/next", "GET /next", "", None),
        ] {
            let (port, seen) = recording_server(status, location);
            let req = credentialed(Method::POST, port, json());
            let (resp, hop) = follow(TlsPolicy::Verify, req, &seen).await;

            assert_eq!(resp.status, 200, "{status} {location}");
            assert_eq!(hop.line, line, "{status} {location}");
            assert_eq!(hop.body, body, "{status} {location}");
            if let Some(mime) = content_type {
                assert_eq!(hop.header("content-type"), Some(mime), "{status} {location}");
            }
        }
    }

    /// Bug this prevents: a write answered with a redirect to another host repeating its body
    /// there. The headers stayed behind, but the body is the request — `secret set` sends the
    /// secret's value in it. A redirect that would carry a body off the instance is not
    /// followed: the caller gets the redirect, and the other host gets nothing.
    #[tokio::test]
    async fn a_body_is_never_repeated_off_the_instance() {
        let secret = || OutBody::Bytes {
            mime: "application/json".to_owned(),
            data: Bytes::from_static(br#"{"data":"hunter2"}"#),
        };
        for (status, method) in
            [(307, Method::PUT), (308, Method::POST), (301, Method::PUT), (302, Method::DELETE)]
        {
            let (port, seen) = recording_server(status, "http://localhost:{port}/next");
            let req = credentialed(method.clone(), port, secret());
            let (resp, seen) = send_in(scope(port, ""), req, &seen).await;

            assert_eq!(resp.status, status, "{status} {method}");
            assert_eq!(seen.len(), 1, "{status} {method}: followed to {:?}", seen.last());
            assert!(seen[0].body.contains("hunter2"), "the instance got the body");
        }
    }

    /// A body that cannot be sent twice is not followed: the redirect itself is the answer, as
    /// it was from reqwest.
    #[tokio::test]
    async fn a_307_with_a_body_read_once_is_answered_not_followed() {
        let (port, seen) = recording_server(307, "/next");
        let body = OutBody::Stream {
            mime: "application/octet-stream".to_owned(),
            src: Source::Bytes(b"data".to_vec()),
            progress: Progress::default(),
        };
        let req = credentialed(Method::PUT, port, body);
        let t = ReqwestTransport::new("gitea-core/test").expect("t");
        let resp = t.execute(req).await.expect("answered");
        assert_eq!(resp.status, 307);
        assert_eq!(seen.lock().expect("log").len(), 1, "nothing followed");
    }

    fn get(url: &str) -> HttpRequest {
        HttpRequest {
            method: Method::GET,
            url: url.to_owned(),
            headers: HeaderMap::new(),
            body: OutBody::Empty,
            timeout: None,
        }
    }

    #[tokio::test]
    async fn fake_matches_on_method_and_path_ignoring_query() {
        let t =
            FakeTransport::new().on(Method::GET, "/api/v1/user", Canned::json(200, r#"{"id":1}"#));
        let r = t.execute(get("https://h/api/v1/user?page=2")).await.unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(&r.bytes().await.unwrap()[..], br#"{"id":1}"#);
        assert_eq!(t.calls()[0].query_param("page"), Some("2"));
    }

    /// An unmatched route must say what *was* registered. The alternative — a bare 404 — sends
    /// you hunting through client code for a bug that is a typo in the test.
    #[tokio::test]
    async fn unmatched_route_names_the_registered_routes() {
        let t = FakeTransport::new().on(Method::GET, "/api/v1/user", Canned::new(200));
        let e = t.execute(get("https://h/api/v1/orgs")).await.unwrap_err();
        let msg = format!("{:?}", e.kind());
        assert!(msg.contains("/api/v1/orgs"), "{msg}");
        assert!(msg.contains("GET /api/v1/user"), "{msg}");
    }

    #[tokio::test]
    async fn sequences_advance_then_repeat_the_last() {
        let t = FakeTransport::new().on_sequence(
            Method::GET,
            "/p",
            vec![Canned::text(200, "a"), Canned::text(200, "b")],
        );
        for expect in ["a", "b", "b"] {
            let r = t.execute(get("https://h/p")).await.unwrap();
            assert_eq!(String::from_utf8(r.bytes().await.unwrap().to_vec()).unwrap(), expect);
        }
    }

    /// A stdin body cannot be replayed; the retry loop keys off exactly this, and getting it
    /// wrong sends a truncated body on attempt two.
    #[test]
    fn stdin_bodies_are_not_replayable() {
        let stream = |src| OutBody::Stream {
            mime: "application/octet-stream".into(),
            src,
            progress: Progress::default(),
        };
        assert!(OutBody::Empty.is_replayable());
        assert!(stream(Source::Path("/tmp/x".into())).is_replayable());
        assert!(stream(Source::Bytes(vec![1, 2, 3])).is_replayable());
        assert!(!stream(Source::Stdin).is_replayable());
    }

    #[test]
    fn debug_of_a_request_redacts_the_authorization_header() {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::AUTHORIZATION, "token s3cret-value-here".parse().unwrap());
        let req = HttpRequest {
            method: Method::GET,
            url: "https://h/api/v1/user?token=s3cret-value-here".into(),
            headers,
            body: OutBody::Bytes {
                mime: "application/json".into(),
                data: Bytes::from_static(b"{}"),
            },
            timeout: None,
        };
        let d = format!("{req:?}");
        assert!(!d.contains("s3cret"), "{d}");
    }

    #[test]
    fn host_extraction_handles_ports_credentials_and_subpaths() {
        assert_eq!(host_of("https://git.example.org/api/v1/user"), "git.example.org");
        assert_eq!(host_of("http://localhost:3000/api/v1"), "localhost:3000");
        assert_eq!(host_of("https://a:b@git.example.org/x"), "git.example.org");
        // Bug this prevents: the part of a password after an `@` named as the host.
        assert_eq!(host_of("https://u:P@ssW0rdQ@git.example.org/x"), "git.example.org");
        assert_eq!(split_port("localhost:3000"), ("localhost".to_owned(), 3000));
        assert_eq!(split_port("git.example.org"), ("git.example.org".to_owned(), 0));
        assert_eq!(split_port("[::1]:3000"), ("[::1]".to_owned(), 3000));
        assert_eq!(split_port("host:junk"), ("host:junk".to_owned(), 0));
    }
}
