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
//!   only when nothing but the scheme changed: the same host, and either both ports the
//!   schemes' defaults (`http://h` to `https://h`) or the same port written out
//!   (`http://h:3000` to `https://h:3000`). `http://h:3000` to `https://h` is another origin,
//!   perhaps another instance, and leaves it. A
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
//! - **How it is reached.** A hop off the instance goes through a client with the system's
//!   roots alone and no client certificate: the instance's `ca_file` and client certificate are
//!   for it, not for wherever it points, and a TLS failure there is
//!   [`ErrorKind::TlsElsewhere`]. Never from `https` down to plain `http` off the instance
//!   ([`RedirectRefusal::Downgrade`]). A hop that a chain brings back to the instance is
//!   reached as the instance again, with its configured headers but still no credential.
//! - **Reads.** Method and body as reqwest treated them (see `redirected`): a `303` becomes a
//!   bodiless `GET`, anything else repeats the method.
//! - **Writes** (any method but `GET` and `HEAD`) are never rewritten into a `GET` whose answer
//!   would stand in for them, and never leave the instance (see `write_redirect`). A `303` to
//!   the instance's API is the server's "done, see there": its result is read with a `GET`, and
//!   [`Course::confirmed`] says it was done whatever that read answers. A `301`, `302`, `307`
//!   or `308` to the instance's API (a renamed repository) keeps the method and the body. Any
//!   other redirect of a write is not followed: the response is that redirect, and
//!   [`Course::stopped_write`] says why ([`WriteStop`]). A body is repeated only when it is
//!   buffered: a streamed one (an upload, or stdin, which is gone) is never sent twice.
//! - **Signatures.** A signature ([`super::sign`]) is made only for what gea asked itself: a
//!   signed request goes on to the same path and query, over `https` or with a slash more or
//!   less at its end (a write only on a `307` or `308`, which keep its method and body), signed
//!   afresh for itself by the scope's [`HopSigner`] off the runtime's
//!   threads, and off the instance unsigned. Any other redirect of one on the instance is
//!   refused ([`RedirectRefusal::Signed`]), naming a renamed repository's new name.
//! - **What answered.** A hop sent without gea's credentials is [`Course::bare_hop`]: its answer
//!   is that host's to an anonymous request, never the instance's API's, which the client
//!   judges it by. A hop's failure names that host.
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
use http::{HeaderMap, HeaderName, Method, StatusCode};

use super::connection::{Connection, TlsPolicy};
use super::multipart::{self, Part, Progress};
use super::{Source, redact, stall};
use crate::config::hosts;
use crate::error::{
    Error, ErrorKind, Phase, RedirectRefusal, RequestCtx, Result, TlsProblem, WriteStop,
    local_failure, usage,
};
use crate::types::RepoSlug;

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
    /// What the redirects did with the request beyond moving it: see [`Course`].
    pub course: Course,
}

/// What the redirects a request went through did with it, beyond where it landed
/// ([`Response::redirected_to`]): what the client needs to judge the answer by. Empty for a
/// request answered where it was sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Course {
    /// The hop that answered, when it was sent without gea's credentials: a host a redirect led
    /// to, or the instance again after such a detour. Its answer is that host's to an anonymous
    /// request, never the instance's API's.
    pub bare_hop: Option<HopAnswer>,
    /// The redirect a write stopped at, unfollowed: the response *is* that redirect. See
    /// [`ErrorKind::RedirectedWrite`].
    pub stopped_write: Option<RedirectedTo>,
    /// A write the server answered with a `303` to its result on the instance's API, which was
    /// followed: done, or maybe done, whatever the read that followed answered.
    pub confirmed: Option<RedirectedTo>,
    /// The `created` of the signature of the request that answered, when it was signed: a hop
    /// on the instance is signed afresh, so not always the first request's.
    pub created: Option<jiff::Timestamp>,
}

/// The bare hop a response came from: where, and by which method (a `GET` after a `303`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HopAnswer {
    /// Masked, as every URL gea shows is.
    pub url: String,
    pub method: String,
}

/// Where a write was redirected, which it was not followed to (or, for
/// [`Course::confirmed`], whose answer is all it was followed to).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirectedTo {
    pub status: u16,
    /// Absolute and masked, and without its query, which may carry a signature (see
    /// `shown_hop`), on the instance as off it.
    pub location: String,
    pub why: WriteStop,
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status.as_u16())
            .field("headers", &redact::header_map(&self.headers))
            .field("redirected_to", &self.redirected_to.as_deref().map(redact::url))
            .field("course", &self.course)
            .finish_non_exhaustive()
    }
}

impl Response {
    pub fn new(status: StatusCode, headers: HeaderMap, body: ByteStream) -> Self {
        Self { status, headers, body, redirected_to: None, course: Course::default() }
    }

    /// Build a fully-buffered response. Used by fakes and by anything that has already read
    /// the body.
    pub fn from_bytes(status: StatusCode, headers: HeaderMap, body: Bytes) -> Self {
        Self {
            status,
            headers,
            body: once_stream(body),
            redirected_to: None,
            course: Course::default(),
        }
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
    /// The instance's web root, `https://host[/subpath]`, with the instances known below it,
    /// which are not on it.
    instance: super::confine::Instance,
    /// The query parameters the credential adds to a request, by name.
    credential_query: Vec<&'static str>,
    /// What signs a hop on the instance afresh, for a client whose requests are signed.
    signer: Option<Resigner>,
}

/// Signs a request for where it is sent: what a hop on the instance needs when the request it
/// follows was signed, since a signature covers one method, path and host, and a hop that kept
/// the first one would be refused (a renamed repository's old path, say).
pub trait HopSigner: Send + Sync {
    /// Sign `req` afresh, in place, for its own method, URL and body. May block (an ssh-agent
    /// round trip that waits for the user), so the transport calls it off the runtime's threads.
    fn sign(&self, req: &mut HttpRequest) -> Result<()>;
}

/// An [`InstanceScope`]'s [`HopSigner`], shared by every request the transport follows.
#[derive(Clone)]
struct Resigner(std::sync::Arc<dyn HopSigner>);

impl fmt::Debug for Resigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HopSigner")
    }
}

impl InstanceScope {
    /// The instance whose web root is `base` ([`Client::web_base`](crate::http::Client::web_base)):
    /// a URL is on it when [`confine`](crate::http::confine()) would accept it under `base`, so
    /// on a subpath install another path of the same host is not.
    pub fn new(base: reqwest::Url) -> Self {
        let instance = super::confine::Instance::new(base);
        Self { instance, credential_query: Vec::new(), signer: None }
    }

    /// The instance, with the roots of the others known below it on the same address: a hop to
    /// one of them is off this instance ([`Instance::with_below`](super::Instance::with_below)).
    #[must_use]
    pub fn with_below<'a>(mut self, roots: impl IntoIterator<Item = &'a str>) -> Self {
        self.instance = self.instance.with_below(roots);
        self
    }

    /// What signs a hop that stays on the instance, when the request it follows was signed (it
    /// carries a `Signature` header). A request that was not, such as an
    /// [`anonymous`](crate::http::Client::anonymous) one sharing the transport, is not.
    #[must_use]
    pub fn with_signer(mut self, signer: std::sync::Arc<dyn HopSigner>) -> Self {
        self.signer = Some(Resigner(signer));
        self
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

    /// The instance's web root.
    fn base(&self) -> &reqwest::Url {
        self.instance.base()
    }

    /// The scope of a transport not given one: the origin `start` is on, every path of it.
    fn of_origin(start: &reqwest::Url) -> Self {
        let mut base = start.clone();
        base.set_path("/");
        base.set_query(None);
        base.set_fragment(None);
        let instance = super::confine::Instance::new(base);
        Self { instance, credential_query: Vec::new(), signer: None }
    }

    /// Whether `url` is the instance's API: on the instance ([`InstanceScope::holds`]), under
    /// its `/api/v1`, by whole segments. Where a write's redirect may take it.
    pub(crate) fn on_api(&self, url: &reqwest::Url) -> bool {
        let api = format!("{}/api/v1", self.base().path().trim_end_matches('/'));
        self.holds(url)
            && url
                .path()
                .strip_prefix(api.as_str())
                .is_some_and(|r| r.is_empty() || r.starts_with('/'))
    }

    /// Whether `url` is on the instance, as [`confine`](crate::http::confine()) judges it, or is
    /// an `https` upgrade of a URL that is: an `http` instance's own host and port (each scheme's
    /// default filled in) under `https`.
    pub(crate) fn holds(&self, url: &reqwest::Url) -> bool {
        (super::confine::is_within(url, self.base()) || self.upgraded(url))
            && !self.instance.is_below(url)
    }

    /// Whether `url` is an `https` URL that, read as `http` on the same port, is on an `http`
    /// instance.
    fn upgraded(&self, url: &reqwest::Url) -> bool {
        if self.base().scheme() != "http" || url.scheme() != "https" {
            return false;
        }
        if !super::confine::same_port_upgraded(self.base(), url) {
            return false;
        }
        // Read as `http` on the base's own port, so the host and path are judged as for it.
        let mut plain = url.clone();
        plain.set_scheme("http").is_ok()
            && plain.set_port(self.base().port()).is_ok()
            && super::confine::is_within(&plain, self.base())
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
    /// The connection's configured headers, by name: what a hop that a redirect chain brings
    /// back to the instance carries again (an access proxy's id and secret), as the request set
    /// them.
    configured: Vec<HeaderName>,
    /// How long a request may go without moving, in either direction: see [`super::stall`].
    stall: Option<Duration>,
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
        let builder = stall::watch_connects(reqwest::Client::builder())
            .user_agent(user_agent)
            .connect_timeout(stall::CONNECT_TIMEOUT)
            .pool_idle_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        let inner = conn
            .configure(builder, scope.as_ref().map(InstanceScope::base))?
            .build()
            .map_err(|e| local_failure("could not initialise the HTTP client", e))?;
        Ok(Self {
            inner,
            elsewhere: elsewhere(user_agent)?,
            redirects: Redirects::Followed(conn.tls().clone(), scope),
            has_identity: conn.has_identity(),
            configured: conn.header_names().cloned().collect(),
            stall: conn.read_timeout(),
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
            configured: Vec::new(),
            stall: None,
        }
    }

    /// Give up on a request once nothing of it has moved, in either direction, for `limit`
    /// ([`Connection::read_timeout`]): see [`super::stall`].
    #[must_use]
    pub(crate) fn stalling(mut self, limit: Option<Duration>) -> Self {
        self.stall = limit;
        self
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
        let failed = |e: reqwest::Error| match reach {
            Reach::Instance => classify_reqwest(&e, &host, &scheme, self.has_identity),
            Reach::Elsewhere => classify_elsewhere(&e, &host, &scheme),
        };
        let request = rb.build().map_err(failed)?;
        match self.stall {
            Some(limit) => stall::execute(client, request, limit)
                .await
                .map_err(|phase| stall::stalled(&host, limit, phase))?,
            None => client.execute(request).await,
        }
        .map_err(failed)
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
            return Ok(into_response(
                self.send(req, Reach::Instance).await?,
                None,
                Course::default(),
            ));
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
        // A signed request is signed afresh on each hop that keeps its credential.
        let signed = req.headers.contains_key("signature");
        // What a hop back on the instance after a detour carries again: the configured headers,
        // as this request set them (a `gea api -H` override included).
        let home_headers = self.home_headers(&req.headers);
        let asked = req.method.clone();
        let mut current = start.clone();
        let mut hop = req;
        let mut followed = 0;
        let mut off_instance = false;
        let mut reach = Reach::Instance;
        let mut course = Course::default();
        loop {
            // Kept for a `307`/`308`, which repeats the body. Only what reqwest could repeat:
            // a buffered body. A streamed one would be read again from its source, and its
            // progress counted twice; one read from stdin is gone.
            let replay = match &hop.body {
                OutBody::Empty | OutBody::Bytes { .. } => Some(hop.body.clone()),
                OutBody::Stream { .. } | OutBody::Multipart { .. } => None,
            };
            let (method, headers) = (hop.method.clone(), hop.headers.clone());
            let sent_as = method.clone();
            if let Some(deadline) = deadline {
                hop.timeout = Some(deadline.saturating_duration_since(Instant::now()));
            }
            // The signature this hop carries, which its answer's `Date` is read against.
            course.created = super::sign::created_of(&hop.headers);
            let resp = match self.send(hop, reach).await {
                Ok(resp) => resp,
                Err(e) => return Err(hop_failed(e, &course, &current, &method, &asked)),
            };

            let redirected_to = (current != start).then(|| current.to_string());
            let write = writes(&method);
            let Some(next) = redirect_target(&resp, &current) else {
                // A write's "done, see there" with nowhere to see: done, its result unread.
                if write && resp.status() == StatusCode::SEE_OTHER && course.confirmed.is_none() {
                    course.confirmed = Some(RedirectedTo {
                        status: 303,
                        location: "(none given)".to_owned(),
                        why: WriteStop::ConfirmedAnswerUnread,
                    });
                }
                return Ok(into_response(resp, redirected_to, course));
            };
            let status = resp.status();
            // A confirmed write's result is read on the instance's API, and nowhere else: a
            // login page elsewhere is not it. Stopped here, its redirect is the unread result.
            if course.confirmed.is_some() && (off_instance || !scope.on_api(&next)) {
                return Ok(into_response(resp, redirected_to, course));
            }
            let followed_as = if write {
                match write_redirect(status, &next, scope, off_instance, replay) {
                    // Kept: the same method and body, on the instance's API.
                    Ok(Some(body)) => Some((method, body, headers)),
                    // Answered `303`: done, and its result is read with a `GET`.
                    Ok(None) => {
                        course.confirmed = Some(RedirectedTo {
                            status: 303,
                            location: shown_hop(next.as_str()),
                            why: WriteStop::ConfirmedAnswerUnread,
                        });
                        redirected(StatusCode::SEE_OTHER, method, None, headers)
                    }
                    Err(why) => {
                        let location = shown_hop(next.as_str());
                        course.stopped_write =
                            Some(RedirectedTo { status: status.as_u16(), location, why });
                        return Ok(into_response(resp, redirected_to, course));
                    }
                }
            } else {
                redirected(status, method, replay, headers)
            };
            let Some((method, body, headers)) = followed_as else {
                return Ok(into_response(resp, redirected_to, course));
            };
            if followed == MAX_REDIRECTS {
                return Err(unread(
                    redirect_refused(RedirectRefusal::TooMany { limit: MAX_REDIRECTS }, &next),
                    &course,
                    &asked,
                ));
            }
            if !matches!(next.scheme(), "http" | "https") {
                let scheme = next.scheme().to_owned();
                return Err(unread(
                    redirect_refused(RedirectRefusal::NotHttp { scheme }, &next),
                    &course,
                    &asked,
                ));
            }
            let home = scope.holds(&next);
            if leaves_https(&current, &next, scope) {
                return Err(unread(
                    redirect_refused(RedirectRefusal::Downgrade, &next),
                    &course,
                    &asked,
                ));
            }
            // Once off the instance, off for good: a host gea was sent to without credentials
            // does not get to choose where they are spent on the way back.
            off_instance = off_instance || !home;
            // A body is the request itself, a secret's value or an issue's text, and the
            // instance is the only place it was meant for. The caller gets the redirect.
            if off_instance && !matches!(body, OutBody::Empty) {
                return Ok(into_response(resp, redirected_to, course));
            }
            // Certificate checks off vouch for the instance alone: not for wherever it points.
            if tls.accepts_invalid_certs() && (!home || !may_follow(&start, &next)) {
                let source = match &tls {
                    TlsPolicy::AcceptInvalidCerts(source) => source.clone(),
                    TlsPolicy::Verify => crate::http::InsecureSource::Flag,
                };
                let refused = Error::new(ErrorKind::InsecureRedirectRefused {
                    from: origin_of(&start),
                    to: origin_of(&next),
                    source,
                });
                return Err(unread(refused, &course, &asked));
            }
            // A server that chose what the key signs could use the signature on another
            // instance that has the key: only a read of the same path and query goes on signed.
            if signed && !off_instance && !same_request(&sent_as, status, &current, &next) {
                // A link that carries its own authorisation, or a read sent on to a page of the
                // instance that is not its API (an attachment or an archive in object storage
                // served directly, a web route), is followed bare, as a hop off the instance is:
                // no signature, no credential, and an answer that is nobody's.
                let read = matches!(sent_as, Method::GET | Method::HEAD);
                if read && (self_authorised(scope, &next) || !scope.on_api(&next)) {
                    off_instance = true;
                } else {
                    let renamed = renamed(scope, &current, &next);
                    let refused = redirect_refused(RedirectRefusal::Signed { renamed }, &next);
                    return Err(unread(refused, &course, &asked));
                }
            }
            followed += 1;

            let (next, headers) = if off_instance {
                let mut headers = portable(headers);
                if home {
                    headers.extend(home_headers.clone());
                }
                (without_credential_query(next, &scope.credential_query), headers)
            } else {
                (next, headers)
            };
            // The instance's CA and client certificate go to the instance alone.
            reach = if home { Reach::Instance } else { Reach::Elsewhere };
            hop = HttpRequest { method, url: next.to_string(), headers, body, timeout: None };
            if off_instance {
                course.bare_hop = Some(HopAnswer {
                    url: shown_hop(next.as_str()),
                    method: hop.method.to_string(),
                });
            } else if signed {
                match &scope.signer {
                    Some(signer) => {
                        hop = resign(signer, hop).await.map_err(|e| unread(e, &course, &asked))?;
                    }
                    // Nothing to sign it with: the last hop's signature is for another
                    // request, and is not sent as if it were this one's.
                    None => {
                        hop.headers.remove("signature");
                        hop.headers.remove("digest");
                    }
                }
            }
            current = next;
        }
    }

    /// The configured headers among `headers`, as the request set them.
    fn home_headers(&self, headers: &HeaderMap) -> HeaderMap {
        let mut kept = HeaderMap::new();
        for name in &self.configured {
            for value in headers.get_all(name) {
                kept.append(name.clone(), value.clone());
            }
        }
        kept
    }
}

/// The client for [`Reach::Elsewhere`]: what the connection says of the instance stays with it.
/// Only its stall timeout carries over, which the transport keeps for both clients ([`stall`]);
/// certificate checks stay on, as with them off a redirect off the instance is refused before it
/// gets here.
fn elsewhere(user_agent: &str) -> Result<reqwest::Client> {
    let b = stall::watch_connects(reqwest::Client::builder())
        .user_agent(user_agent)
        .connect_timeout(stall::CONNECT_TIMEOUT)
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none());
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

/// `e`, the failure of the hop at `url` sent with `method`, as the caller should see it.
///
/// A hop sent bare is that host's failure: it names that host and path and none of the
/// instance's login, which did not go there. A write's result read after its `303` failed
/// to come back, which is no reason to run the write again: it may well have been done.
fn hop_failed(
    e: Error,
    course: &Course,
    url: &reqwest::Url,
    method: &Method,
    asked: &Method,
) -> Error {
    if course.confirmed.is_some() {
        return unread(e, course, asked);
    }
    match &course.bare_hop {
        Some(_) => off_instance(e, url).with_ctx(RequestCtx {
            host: Some(host_of(url.as_str())),
            method: Some(method.to_string()),
            path: Some(url.path().to_owned()),
            // Not the instance's API: no `gea api` reaches it.
            route: crate::error::Route::Web,
            ..RequestCtx::default()
        }),
        None => e,
    }
}

/// `e`, a failure to reach `url`, a host a redirect led to, as that: a network failure there
/// is [`ErrorKind::RedirectTargetUnreachable`], whose advice is this machine's network and never
/// the instance's login or settings. Any other failure (a TLS one is already
/// [`ErrorKind::TlsElsewhere`]) as it is.
fn off_instance(e: Error, url: &reqwest::Url) -> Error {
    match *e.kind {
        kind @ (ErrorKind::Dns { .. }
        | ErrorKind::Connect { .. }
        | ErrorKind::Timeout { .. }
        | ErrorKind::Proxy { .. }) => Error::new(ErrorKind::RedirectTargetUnreachable {
            url: shown_hop(url.as_str()),
            failure: Box::new(kind),
        }),
        kind => Error { kind: Box::new(kind), ctx: e.ctx },
    }
}

/// `e`, a failure on the way to a confirmed write's result, as what it is: the write (`asked`)
/// was done, or may have been, and its result was not read. Not a failure to run it again.
/// Any other failure as it is.
fn unread(e: Error, course: &Course, asked: &Method) -> Error {
    let Some(to) = &course.confirmed else { return e };
    let headline = crate::error::render::headline(&e.kind);
    Error::new(ErrorKind::RedirectedWrite {
        method: asked.to_string(),
        status: to.status,
        location: to.location.clone(),
        why: to.why,
        see: None,
    })
    .with_hint(format!("reading it failed: {headline}"))
}

/// Whether a redirect from `current` to `next` goes down from `https` to plain `http` off the
/// instance: never followed, since whatever the request carries from there on, anything on the
/// path could read or change. An `http` instance's own address is not a step down.
fn leaves_https(current: &reqwest::Url, next: &reqwest::Url, scope: &InstanceScope) -> bool {
    current.scheme() == "https" && next.scheme() == "http" && !scope.holds(next)
}

/// Whether `method` may change something: any method but `GET`/`HEAD`. A render (a `POST` that
/// changes nothing) counts too: nothing tells it apart that a caller could not also set.
fn writes(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD)
}

/// How a write answered `status` with a redirect to `next` is followed: `Ok(Some(body))` with
/// its method and body (`replay`), `Ok(None)` as a `GET` for its result, or not at all (`Err`,
/// why). A write is never rewritten into a `GET` of a page whose answer would stand in for it,
/// and never leaves the instance.
///
/// - `303` to the instance's API is the server's "done, see there": its result is read.
///   Anywhere else, it may have been done, and is not followed.
/// - `301`/`302` to the instance's API (a renamed repository) keeps the method and the body.
///   Anywhere else, following it as reqwest and browsers do would make it a `GET`.
/// - `307`/`308` keeps the method and the body, to the instance's API only.
///
/// A body that cannot be sent again (`replay` is `None`: streamed, or read from stdin) is not
/// sent again, and the write stops at the redirect.
fn write_redirect(
    status: StatusCode,
    next: &reqwest::Url,
    scope: &InstanceScope,
    off_instance: bool,
    replay: Option<OutBody>,
) -> std::result::Result<Option<OutBody>, WriteStop> {
    let to_api = !off_instance && scope.on_api(next);
    match status {
        StatusCode::SEE_OTHER if to_api => Ok(None),
        StatusCode::SEE_OTHER => Err(WriteStop::AnsweredOffTheApi),
        _ if off_instance || !scope.holds(next) => Err(WriteStop::LeftTheInstance),
        // On the instance but off its API: a login page, say, whose answer is no write's.
        _ if !to_api => Err(WriteStop::OffTheApi),
        _ => replay.map(Some).ok_or(WriteStop::BodyNotResendable),
    }
}

/// `hop` signed afresh by `signer`, off the runtime's threads: a signature through ssh-agent is
/// a socket round trip that may wait for the user to confirm it.
async fn resign(signer: &Resigner, mut hop: HttpRequest) -> Result<HttpRequest> {
    let signer = std::sync::Arc::clone(&signer.0);
    tokio::task::spawn_blocking(move || {
        // The last hop's, for another method, path or body.
        hop.headers.remove("signature");
        hop.headers.remove("digest");
        signer.sign(&mut hop).map(|()| hop)
    })
    .await
    .map_err(|e| local_failure("the request could not be signed", e))?
}

/// A hop's URL as an error may show it: without its query or fragment, where an object
/// store's presigned URL keeps its signature and credential, which [`redact::url`] does not know
/// by name; masked as every shown URL is.
pub(crate) fn shown_hop(url: &str) -> String {
    let mut u = match reqwest::Url::parse(url) {
        Ok(u) => u,
        Err(_) => return redact::url(url).into_owned(),
    };
    u.set_query(None);
    u.set_fragment(None);
    redact::url(u.as_str()).into_owned()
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

/// Whether `next`, where a request (`method`) to `current` on the instance is redirected with
/// `status`, is that request again, so that signing it says nothing the server chose: the same
/// path and query on the same host and port, over `https` instead of `http`, or with or without a slash at
/// its end. A read goes on so after any redirect; a write only after a `307` or `308`, which
/// keep its method and body (any other makes it a `GET` the server chose).
fn same_request(
    method: &Method,
    status: StatusCode,
    current: &reqwest::Url,
    next: &reqwest::Url,
) -> bool {
    let as_itself = matches!(*method, Method::GET | Method::HEAD)
        || matches!(status, StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT);
    // Another port is another origin, and may be another instance: `http://h:3000` moving to
    // `https://h` is not the instance moving to https.
    as_itself
        && current.host_str() == next.host_str()
        && super::confine::same_port_upgraded(current, next)
        && current.query() == next.query()
        && if origin_of(current) == origin_of(next) {
            let bare = |url: &reqwest::Url| url.path().strip_suffix('/').map(str::to_owned);
            bare(current).as_deref() == Some(next.path())
                || bare(next).as_deref() == Some(current.path())
        } else {
            current.path() == next.path()
        }
}

/// Whether `url`, on the instance of `scope`, is an address that carries its own authorisation,
/// so it can be read with none of gea's: an Actions artifact's raw download, which Gitea checks by
/// its `sig` and `expires` alone (`/repos/{owner}/{repo}/actions/artifacts/{id}/zip/raw`,
/// routers/api/v1/api.go; `DownloadArtifactRaw` and `buildSigURL` in
/// routers/api/v1/repo/action.go), where a `GET` of the artifact's `zip` route sends a reader.
fn self_authorised(scope: &InstanceScope, url: &reqwest::Url) -> bool {
    let repos = format!("{}/api/v1/repos/", scope.base().path().trim_end_matches('/'));
    let Some(rest) = url.path().strip_prefix(repos.as_str()) else { return false };
    let route = matches!(
        rest.split('/').collect::<Vec<_>>().as_slice(),
        [owner, name, "actions", "artifacts", id, "zip", "raw"]
            if !owner.is_empty() && !name.is_empty() && !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
    );
    let has = |key: &str| url.query_pairs().any(|(k, v)| k == key && !v.is_empty());
    route && has("sig") && has("expires")
}

/// The repository's name in `next`, when it is `current` with another one: what Gitea answers
/// for a renamed or transferred repository (`RedirectToRepo` in services/context/repo.go).
fn renamed(scope: &InstanceScope, current: &reqwest::Url, next: &reqwest::Url) -> Option<RepoSlug> {
    let repos = format!("{}/api/v1/repos/", scope.base().path().trim_end_matches('/'));
    let split = |url: &reqwest::Url| {
        let mut parts = url.path().strip_prefix(repos.as_str())?.splitn(3, '/');
        let (owner, name) = (parts.next()?, parts.next()?);
        let rest = format!("/{}?{}", parts.next().unwrap_or_default(), url.query().unwrap_or(""));
        Some((format!("{owner}/{name}"), rest))
    };
    let ((from, rest), (to, same)) = (split(current)?, split(next)?);
    (from != to && rest == same).then(|| to.parse().ok())?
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
fn into_response(
    resp: reqwest::Response,
    redirected_to: Option<String>,
    course: Course,
) -> Response {
    let host = host_of(resp.url().as_str());
    let status = resp.status();
    let headers = resp.headers().clone();
    // `bytes_stream` keeps large downloads out of RAM. A mid-body failure becomes a
    // `Timeout { phase: Body }` rather than a connect error, which matters because the
    // retry policy treats them differently: bytes already delivered means the request
    // *was* processed.
    let body = resp.bytes_stream().map_err(move |e| classify_reqwest_body(&e, &host)).boxed();
    Response { redirected_to, course, ..Response::new(status, headers, body) }
}

impl Transport for ReqwestTransport {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        Box::pin(async move {
            let asked_of = host_of(&req.url);
            let mut resp = match &self.redirects {
                Redirects::Followed(tls, scope) => self.follow(req, tls, scope.as_ref()).await?,
                Redirects::ByClient => {
                    let sent = reqwest::Url::parse(&req.url).ok();
                    let resp = self.send(req, Reach::Instance).await?;
                    let redirected_to =
                        sent.filter(|sent| sent != resp.url()).map(|_| resp.url().to_string());
                    into_response(resp, redirected_to, Course::default())
                }
            };
            if let Some(limit) = self.stall {
                let host = resp.redirected_to.as_deref().map_or(asked_of, host_of);
                let body = std::mem::replace(&mut resp.body, futures::stream::empty().boxed());
                resp.body = stall::body(body, host, limit);
            }
            Ok(resp)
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

/// [`classify_reqwest`] for a request to `host` that a redirect led off the instance: a TLS
/// failure there is [`ErrorKind::TlsElsewhere`], whose remedy is not the instance's settings.
fn classify_elsewhere(e: &reqwest::Error, host: &str, scheme: &str) -> Error {
    let mut err = classify_reqwest(e, host, scheme, false);
    // reqwest's message names the URL, a presigned one with its signature: shown without its
    // query, as a hop's URL is everywhere.
    if let Some(url) = e.url() {
        let mut shown = url.clone();
        shown.set_query(None);
        shown.set_fragment(None);
        let full = url.as_str();
        // The cause was masked already ([`masked_chain`]), which keeps a query it does not
        // read as a credential, such as a signature: both forms are replaced.
        let masked = super::redact::url(full);
        if let ErrorKind::Connect { cause, .. }
        | ErrorKind::Tls { cause, .. }
        | ErrorKind::Proxy { cause, .. } = &mut *err.kind
        {
            *cause = cause.replace(full, shown.as_str()).replace(masked.as_ref(), shown.as_str());
        }
    }
    match *err.kind {
        ErrorKind::Tls { host, cause, problem } => {
            Error::new(ErrorKind::TlsElsewhere { host, cause, problem })
        }
        // Every other failure (DNS, a refused connection, a timeout) names the host it was
        // for already, and its advice does not lean on the instance's settings.
        _ => err,
    }
}

/// Split a reqwest failure into the taxonomy the renderer can give advice for.
///
/// reqwest's own predicates only distinguish connect/timeout/body, so the finer distinctions —
/// DNS versus TCP versus certificate, and specifically *private CA* — come from walking the
/// source chain. String matching on an error chain is unlovely, but the alternative is telling
/// a user behind a corporate CA "connection failed", which sends them to debug their network
/// instead of their trust store.
fn classify_reqwest(e: &reqwest::Error, host: &str, scheme: &str, has_identity: bool) -> Error {
    let chain = masked_chain(e);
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
        let failed = Error::new(ErrorKind::Connect {
            host: h,
            port,
            cause: chain,
            scheme: scheme.to_owned(),
        });
        // Only a connection that did not open is known to have carried nothing.
        return if e.is_connect() { failed.unsent() } else { failed };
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
    Error::new(ErrorKind::Io(std::io::Error::other(masked_chain(e))))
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

/// [`error_chain`] of a request's failure, with the URL reqwest quotes in it masked: it is one
/// the user or the server gave, and may carry credentials, a URL named in its path included.
fn masked_chain(e: &reqwest::Error) -> String {
    let chain = error_chain(e);
    match e.url() {
        Some(url) => chain.replace(url.as_str(), &super::redact::url(url.as_str())),
        None => chain,
    }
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
    /// What the redirects the fake pretends to have followed did: the response's
    /// [`Response::course`].
    pub course: Course,
}

impl Canned {
    pub fn new(status: u16) -> Self {
        Self {
            status: StatusCode::from_u16(status).expect("test used an invalid status code"),
            headers: Vec::new(),
            body: Bytes::new(),
            redirected_to: None,
            course: Course::default(),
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

    /// Answer as if the redirects followed had done `course`.
    pub fn with_course(mut self, course: Course) -> Self {
        self.course = course;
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
                course: reply.course,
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

    /// Bug this prevents: an instance on `http://h:3000` that upgrades to `https://h:3000`, or on
    /// `http://h` that upgrades to `https://h`, losing the credential on the way, so every request
    /// after the upgrade failed as anonymous (and a signed one was refused). An upgrade stays on
    /// the instance when only the scheme changed: the same host, and either both ports the
    /// schemes' defaults or the same port written out. `http://h:3000` to `https://h` is another
    /// origin, perhaps another instance, and is off it.
    #[test]
    fn an_https_upgrade_on_the_same_host_and_port_stays_on_the_instance() {
        let u = |s: &str| reqwest::Url::parse(s).expect("a url");
        let on = |base: &str, url: &str| InstanceScope::new(u(base)).holds(&u(url));
        assert!(on("http://h:3000", "https://h:3000/x"));
        assert!(on("http://h:3000/gitea", "https://h:3000/gitea/x"));
        assert!(on("http://h", "https://h/x"), "80 to 443, both the defaults");
        assert!(on("http://h/gitea", "https://h/gitea/x"));
        assert!(!on("http://h/gitea", "https://h/other-app/x"));
        assert!(!on("http://h:443", "https://h/x"), "a port written out is not the default");
        assert!(!on("http://h", "https://h:80/x"));
        assert!(!on("http://h:3000", "https://h/x"));
        assert!(!on("http://h:3000/gitea", "https://h:3000/other-app"));
        assert!(!on("http://h:3000", "https://other:3000/x"));
        assert!(!on("https://h:3000", "http://h:3000/x"), "a downgrade is never on it");
        let origin = InstanceScope::of_origin(&u("http://h:3000/api/v1/user?sudo=bob"));
        assert!(origin.holds(&u("https://h:3000/elsewhere")));
        assert!(!origin.holds(&u("https://h/elsewhere")));
        let origin = InstanceScope::of_origin(&u("http://h/api/v1/user"));
        assert!(origin.holds(&u("https://h/elsewhere")));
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
        let ErrorKind::InsecureRedirectRefused { from, to, .. } = err.kind() else {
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

    /// Bug this prevents: a presigned URL's signature printed in a failed hop's cause: the cause
    /// was masked first, so the URL it held was no longer the one the query was cut from.
    #[tokio::test]
    async fn a_failed_hop_elsewhere_never_prints_its_query() {
        let client = reqwest::Client::builder().build().unwrap();
        let url = "http://127.0.0.1:1/bucket/a.tgz?X-Amz-Credential=AKIAEXAMPLE%2F2026&\
                   X-Amz-Date=1&X-Amz-Signature=deadbeefcafe";
        let e = client.get(url).send().await.expect_err("nothing listens on port 1");
        let err = classify_elsewhere(&e, "127.0.0.1:1", "http");
        let shown =
            crate::error::render::render(&err, crate::error::render::Color::from_tty(false));
        assert!(!shown.contains("deadbeefcafe") && !shown.contains("X-Amz"), "{shown}");
        assert!(shown.contains("127.0.0.1"), "{shown}");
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

    /// A write is followed only on the instance's API: a `303` there as a `GET` for its result
    /// (confirmed done), a `301`/`302`/`307` there with its method and body (a renamed
    /// repository). A read is followed as reqwest followed it.
    #[tokio::test]
    async fn a_write_is_followed_only_on_the_api_and_a_303_reads_its_result() {
        let json = || OutBody::Bytes {
            mime: "application/json".to_owned(),
            data: Bytes::from_static(br#"{"a":1}"#),
        };
        for (status, line, body, confirmed) in [
            (303, "GET /api/v1/next", "", true),
            (307, "POST /api/v1/next", r#"{"a":1}"#, false),
            (301, "POST /api/v1/next", r#"{"a":1}"#, false),
            (302, "POST /api/v1/next", r#"{"a":1}"#, false),
        ] {
            let (port, seen) = recording_server(status, "/api/v1/next");
            let req = credentialed(Method::POST, port, json());
            let (resp, hop) = follow(TlsPolicy::Verify, req, &seen).await;

            assert_eq!(resp.status, 200, "{status}");
            assert_eq!(hop.line, line, "{status}");
            assert_eq!(hop.body, body, "{status}");
            assert_eq!(resp.course.confirmed.is_some(), confirmed, "{status}");
            assert_eq!(resp.course.stopped_write, None, "{status}");
            if !body.is_empty() {
                assert_eq!(hop.header("content-type"), Some("application/json"), "{status}");
            }
        }
    }

    /// Bug this prevents: a write that a redirect turned into a `GET` reported as done. A `301`
    /// or `302` off the instance's API (an http-to-https move, a login page in front of the
    /// instance) made it a `GET` of that page, which answered `200` while nothing was written.
    /// It stops at the redirect, which says why; nothing is sent where it pointed.
    #[tokio::test]
    async fn a_write_redirected_off_the_api_stops_at_the_redirect() {
        let json = || OutBody::Bytes {
            mime: "application/json".to_owned(),
            data: Bytes::from_static(br#"{"a":1}"#),
        };
        for (status, location, why) in [
            (301, "/user/login", WriteStop::OffTheApi),
            (302, "http://localhost:{port}/api/v1/next", WriteStop::LeftTheInstance),
            (303, "/user/login", WriteStop::AnsweredOffTheApi),
            (303, "http://localhost:{port}/api/v1/next", WriteStop::AnsweredOffTheApi),
            (307, "http://localhost:{port}/api/v1/next", WriteStop::LeftTheInstance),
            (308, "http://localhost:{port}/user/login", WriteStop::LeftTheInstance),
            (307, "/user/login", WriteStop::OffTheApi),
        ] {
            let (port, seen) = recording_server(status, location);
            let mut req = credentialed(Method::POST, port, json());
            req.url = format!("http://127.0.0.1:{port}/api/v1/start");
            let (resp, seen) = send_in(scope(port, ""), req, &seen).await;

            assert_eq!(resp.status, status, "{status} {location}");
            let stopped = resp.course.stopped_write.expect("stopped");
            assert_eq!((stopped.status, stopped.why), (status, why), "{status} {location}");
            let tail = location.rsplit('/').next().expect("a path");
            assert!(stopped.location.ends_with(tail), "{stopped:?}");
            assert_eq!(seen.len(), 1, "{status} {location}: followed to {:?}", seen.last());
        }
    }

    /// A write without a body is a write all the same: a redirect to another origin is not
    /// followed, whatever the status, so another host's `200` never stands in for a `DELETE`
    /// that was not done (fjo found `repo delete` saying done that way).
    #[tokio::test]
    async fn a_bodiless_write_is_never_followed_to_another_origin() {
        for method in [Method::DELETE, Method::POST, Method::PUT] {
            for status in [301, 302, 307, 308] {
                let (port, seen) = recording_server(status, "http://localhost:{port}/api/v1/x");
                let mut req = credentialed(method.clone(), port, OutBody::Empty);
                req.url = format!("http://127.0.0.1:{port}/api/v1/start");
                let (resp, seen) = send_in(scope(port, ""), req, &seen).await;
                let stopped = resp.course.stopped_write.expect("stopped");
                assert_eq!(stopped.why, WriteStop::LeftTheInstance, "{method} {status}");
                assert_eq!(seen.len(), 1, "{method} {status}: followed to {:?}", seen.last());
            }
        }
    }

    /// Bug this prevents: a signed request's redirect followed with its first signature, which
    /// Gitea refuses for the new path (a renamed repository's old name), or sent with it to
    /// another host. A hop on the instance is signed afresh for itself; a hop off it carries
    /// no signature at all.
    #[tokio::test]
    async fn a_signed_hop_is_signed_afresh_on_the_instance_and_bare_off_it() {
        struct Stamp;
        impl HopSigner for Stamp {
            fn sign(&self, req: &mut HttpRequest) -> Result<()> {
                let path = reqwest::Url::parse(&req.url).expect("url").path().to_owned();
                let value = format!("for {} {path}", req.method);
                req.headers.insert("signature", value.parse().expect("value"));
                Ok(())
            }
        }
        for (location, signature) in [
            ("/api/v1/start/", Some("for GET /api/v1/start/")),
            ("http://localhost:{port}/asset", None),
        ] {
            let (port, seen) = recording_server(301, location);
            let mut req = get(&format!("http://127.0.0.1:{port}/api/v1/start"));
            req.headers.insert("signature", "for GET /api/v1/start".parse().expect("value"));
            req.headers.insert("digest", "SHA-512=abc".parse().expect("value"));
            let scope = scope(port, "").with_signer(std::sync::Arc::new(Stamp));
            let t =
                ReqwestTransport::for_instance("gitea-core/test", &Connection::default(), scope)
                    .expect("transport");
            let resp = t.execute(req).await;
            let seen = seen.lock().expect("log").clone();

            // `/start/` is answered with itself again: no longer the same request with a slash
            // more or less, so not signed again.
            assert_eq!(resp.is_ok(), signature.is_none(), "{location}: {resp:?}");
            let hop = &seen[1];
            assert_eq!(hop.header("signature"), signature, "{location}");
            assert_eq!(hop.header("digest"), None, "{location}: the first request's digest");
            assert_eq!(seen.len(), 2, "{location}");
        }
    }

    /// Bug this prevents: the `Date` of a redirected signed request's answer read against the
    /// `created` of its first signature, not that of the hop signed afresh that it answers, so
    /// the clock was judged by a signature Gitea never saw. The course says which answered.
    #[tokio::test]
    async fn the_course_names_the_signature_its_answer_is_to() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        struct Later;
        impl HopSigner for Later {
            fn sign(&self, req: &mut HttpRequest) -> Result<()> {
                let value = r#"keyId="k",created=2000000000,signature="x""#;
                req.headers.insert("signature", value.parse().expect("value"));
                Ok(())
            }
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            for answer in [
                "HTTP/1.1 301 Moved\r\nLocation: /start/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ] {
                let Ok((mut tcp, _)) = listener.accept().await else { return };
                let mut buf = [0u8; 4096];
                let _ = tcp.read(&mut buf).await;
                let _ = tcp.write_all(answer.as_bytes()).await;
            }
        });
        let mut req = get(&format!("http://127.0.0.1:{port}/start"));
        let first = r#"keyId="k",created=1000000000,signature="x""#;
        req.headers.insert("signature", first.parse().expect("value"));
        let scope = scope(port, "").with_signer(std::sync::Arc::new(Later));
        let t = ReqwestTransport::for_instance("gitea-core/test", &Connection::default(), scope)
            .expect("transport");
        let resp = t.execute(req).await.expect("answered");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.course.created, jiff::Timestamp::from_second(2_000_000_000).ok());
    }

    /// `req`, carrying a signature, sent through a transport for the instance on `port` that
    /// signs a hop afresh; what it answered, and every request the server read.
    async fn send_signed(
        mut req: HttpRequest,
        port: u16,
        seen: &std::sync::Mutex<Vec<Seen>>,
    ) -> (Result<Response>, Vec<Seen>) {
        struct Stamp;
        impl HopSigner for Stamp {
            fn sign(&self, req: &mut HttpRequest) -> Result<()> {
                req.headers.insert("signature", "afresh".parse().expect("value"));
                Ok(())
            }
        }
        req.headers.insert("signature", "first".parse().expect("value"));
        let scope = scope(port, "").with_signer(std::sync::Arc::new(Stamp));
        let t = ReqwestTransport::for_instance("gitea-core/test", &Connection::default(), scope)
            .expect("transport");
        let resp = t.execute(req).await;
        (resp, seen.lock().expect("log").clone())
    }

    /// Bug this prevents: a server choosing, with a redirect, what the user's key signs. Gitea
    /// compares neither the signed `Host` with its own address nor the digest with the body, so
    /// a server a signed request is sent to can pass the signature on to another Gitea that has
    /// the same key, and with a redirect it would choose the path and method signed as well.
    #[tokio::test]
    async fn a_signed_request_is_never_signed_again_for_what_the_server_chose() {
        let json = || OutBody::Bytes {
            mime: "application/json".to_owned(),
            data: Bytes::from_static(b"{}"),
        };
        for (method, status, location) in [
            (Method::GET, 307, "/api/v1/user/emails"),
            (Method::GET, 302, "/api/v1/start"),
            (Method::POST, 307, "/api/v1/next"),
            (Method::POST, 308, "/api/v1/start/"),
            (Method::DELETE, 307, "/api/v1/start"),
        ] {
            let (port, seen) = recording_server(status, location);
            let mut req = get(&format!("http://127.0.0.1:{port}/start"));
            req.method = method.clone();
            if method == Method::POST {
                req.body = json();
            }
            let (resp, seen) = send_signed(req, port, &seen).await;
            let e = resp.expect_err(location);
            let ErrorKind::RedirectRefused { reason, location: to } = e.kind() else {
                panic!("{method} {location}: {e:?}")
            };
            assert_eq!(reason, &RedirectRefusal::Signed { renamed: None }, "{location}");
            assert!(to.ends_with(location), "{to}");
            assert_eq!(seen.len(), 1, "{method} {location}: followed to {:?}", seen.last());
        }
        // A write the server says is done, with its result elsewhere: done, the result unread.
        let (port, seen) = recording_server(303, "/api/v1/next");
        let mut req = get(&format!("http://127.0.0.1:{port}/start"));
        (req.method, req.body) = (Method::POST, json());
        let (resp, seen) = send_signed(req, port, &seen).await;
        let e = resp.expect_err("not followed");
        assert!(matches!(e.kind(), ErrorKind::RedirectedWrite { .. }), "{e:?}");
        assert_eq!(seen.len(), 1, "{seen:?}");
    }

    /// Bug this prevents: a signed read refused when Gitea sends it on to a page of the instance
    /// that is not its API (an attachment or an archive served from object storage with
    /// `SERVE_DIRECT`, a web route), which a token's read follows. It is followed bare, as a
    /// hop off the instance is: no signature, no credential, and an answer that is nobody's
    /// account's view.
    #[tokio::test]
    async fn a_signed_read_sent_off_the_api_is_followed_bare() {
        for method in [Method::GET, Method::HEAD] {
            for location in ["/attachments/next", "/o/r/archive/main.zip"] {
                let (port, seen) = recording_server(302, location);
                let mut req = get(&format!("http://127.0.0.1:{port}/api/v1/start"));
                req.method = method.clone();
                req.headers.insert("authorization", "token t".parse().expect("value"));
                let (resp, seen) = send_signed(req, port, &seen).await;
                let resp = resp.unwrap_or_else(|e| panic!("{method} {location}: {e}"));
                let hop = resp.course.bare_hop.expect("a bare hop");
                assert!(hop.url.ends_with(location), "{hop:?}");
                assert_eq!(seen.len(), 2, "{method} {location}");
                let bare = &seen[1];
                assert_eq!(bare.header("signature"), None, "{method} {location}");
                assert_eq!(bare.header("authorization"), None, "{method} {location}");
            }
        }
    }

    /// Bug this prevents: `gea run download` failing for an SSH-key login. Gitea answers an
    /// artifact download with a redirect to a raw route that carries its own authorisation
    /// (`sig` and `expires`), which is followed without the signature or any credential. Any
    /// other address the server chose is still refused.
    #[tokio::test]
    async fn a_signed_read_follows_an_artifact_link_bare() {
        let raw = "/api/v1/repos/o/r/actions/artifacts/7/zip/raw?sig=abc&expires=123";
        let (port, seen) = recording_server(302, raw);
        let req = get(&format!("http://127.0.0.1:{port}/api/v1/start"));
        let (resp, seen) = send_signed(req, port, &seen).await;
        let resp = resp.expect("followed");
        assert_eq!(resp.status, 200);
        assert!(resp.course.bare_hop.is_some(), "its answer is no account's");
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[1].line, format!("GET {raw}"));
        assert_eq!(seen[1].header("signature"), None);
        assert_eq!(seen[1].header("authorization"), None);
        for other in [
            "/api/v1/repos/o/r/actions/artifacts/7/zip/raw",
            "/api/v1/repos/o/r/actions/artifacts/7/zip/raw?sig=abc",
            "/api/v1/repos/o/r/actions/artifacts/7/zip?sig=abc&expires=123",
            "/api/v1/orgs/o/members?sig=abc&expires=123",
        ] {
            let (port, seen) = recording_server(302, other);
            let req = get(&format!("http://127.0.0.1:{port}/api/v1/start"));
            let (resp, seen) = send_signed(req, port, &seen).await;
            assert!(resp.is_err(), "{other}");
            assert_eq!(seen.len(), 1, "{other}");
        }
    }

    /// Bug this prevents: a signed write redirected to itself again (over https, or with a
    /// slash more or less) refused although the server chose nothing new. A `307` keeps the
    /// method and the body, and the hop is signed for itself.
    #[tokio::test]
    async fn a_signed_write_follows_a_307_to_the_same_request() {
        let (port, seen) = recording_server(307, "/api/v1/start/");
        let mut req = get(&format!("http://127.0.0.1:{port}/api/v1/start"));
        req.method = Method::POST;
        req.body =
            OutBody::Bytes { mime: "application/json".to_owned(), data: Bytes::from_static(b"{}") };
        let (resp, seen) = send_signed(req, port, &seen).await;
        // The server answers `/start/` with itself again, which is no longer the same request
        // with a slash more or less.
        assert!(resp.is_err(), "{resp:?}");
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[1].line, "POST /api/v1/start/");
        assert_eq!(seen[1].header("signature"), Some("afresh"));
        assert_eq!(seen[1].body, "{}");
    }

    /// The redirects that ask for the same thing again are still followed, and signed for where
    /// they lead; a renamed repository is told by its new name.
    #[test]
    fn a_signed_read_follows_a_slash_and_an_upgrade_to_https() {
        let u = |s: &str| reqwest::Url::parse(s).expect("a url");
        let (get, head, post, put) = (Method::GET, Method::HEAD, Method::POST, Method::PUT);
        for (method, status, from, to, same) in [
            (&get, 301, "http://h:3000/api/v1/a?x=1", "https://h:3000/api/v1/a?x=1", true),
            // Both the schemes' default ports: the canonical upgrade.
            (&get, 301, "http://h/api/v1/a?x=1", "https://h/api/v1/a?x=1", true),
            (&post, 308, "http://h/api/v1/a", "https://h/api/v1/a", true),
            (&head, 302, "https://h/api/v1/a", "https://h/api/v1/a/", true),
            (&get, 301, "https://h/api/v1/a/", "https://h/api/v1/a", true),
            (&get, 301, "http://h/api/v1/a?x=1", "https://h/api/v1/b?x=1", false),
            (&get, 301, "http://h/api/v1/a?x=1", "https://h/api/v1/a?x=2", false),
            (&get, 301, "https://h/api/v1/a", "https://h/api/v1/a//", false),
            (&get, 301, "https://h/api/v1/a", "https://h/api/v1/a", false),
            (&get, 301, "http://h/api/v1/a", "https://other/api/v1/a", false),
            // Another port is another origin, perhaps another instance: no upgrade.
            (&get, 301, "http://h:3000/api/v1/a", "https://h/api/v1/a", false),
            (&post, 307, "http://h:3000/api/v1/a", "https://h:443/api/v1/a", false),
            (&get, 301, "http://h:3000/api/v1/a", "https://h:3000/api/v1/a", true),
            // A write goes on only as itself, method and body: a `307` or `308`.
            (&post, 307, "http://h:3000/api/v1/a?x=1", "https://h:3000/api/v1/a?x=1", true),
            (&put, 308, "https://h/api/v1/a", "https://h/api/v1/a/", true),
            (&post, 301, "https://h/api/v1/a", "https://h/api/v1/a/", false),
            (&post, 302, "http://h/api/v1/a", "https://h/api/v1/a", false),
            (&post, 303, "https://h/api/v1/a", "https://h/api/v1/a/", false),
            (&post, 307, "https://h/api/v1/a", "https://h/api/v1/b", false),
        ] {
            let status = StatusCode::from_u16(status).expect("a status");
            let found = same_request(method, status, &u(from), &u(to));
            assert_eq!(found, same, "{method} {status} {from} {to}");
        }
        let scope = InstanceScope::new(u("https://h/f"));
        let new = |from: &str, to: &str| {
            let at = |p: &str| u(&format!("https://h/f/api/v1{p}"));
            renamed(&scope, &at(from), &at(to)).map(|slug| slug.to_string())
        };
        assert_eq!(new("/repos/o/r", "/repos/o/new").as_deref(), Some("o/new"));
        assert_eq!(new("/repos/o/r?a=1", "/repos/p/new?a=1").as_deref(), Some("p/new"));
        assert_eq!(new("/repos/o/r/pulls/3?a=1", "/repos/p/r/pulls/3?a=1").as_deref(), Some("p/r"));
        for (from, to) in [
            ("/repos/o/r/pulls/3", "/repos/o/new/issues/3"),
            ("/repos/o/r?a=1", "/repos/o/new"),
            ("/repos/o/r", "/repos/o/r/keys"),
            ("/users/o", "/users/p"),
        ] {
            assert_eq!(new(from, to), None, "{from} {to}");
        }
    }

    /// An unsigned request sharing the transport (an anonymous client of a signing one) is not
    /// signed on the way.
    #[tokio::test]
    async fn an_unsigned_request_is_not_signed_on_a_hop() {
        struct Refuse;
        impl HopSigner for Refuse {
            fn sign(&self, _: &mut HttpRequest) -> Result<()> {
                Err(usage("signed a request that was not signed"))
            }
        }
        let (port, seen) = recording_server(301, "/api/v1/moved");
        let req = get(&format!("http://127.0.0.1:{port}/start"));
        let scope = scope(port, "").with_signer(std::sync::Arc::new(Refuse));
        let (resp, seen) = send_in(scope, req, &seen).await;
        assert_eq!(resp.status, 200);
        assert_eq!(seen.last().expect("followed").header("signature"), None);
    }

    /// A redirect chain that leaves the instance and comes back: the hop back carries the
    /// configured headers again (an access proxy in front of the instance wants them), as the
    /// request set them, and still no credential. Its answer is a bare hop's.
    #[tokio::test]
    async fn a_hop_back_on_the_instance_carries_its_configured_headers_and_no_credential() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut head = String::new();
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    head.push_str(&line.to_ascii_lowercase());
                    line.clear();
                }
                let reply = if head.starts_with("get /start") {
                    format!("HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/away\r\n")
                } else if head.starts_with("get /away") {
                    format!("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/back\r\n")
                } else {
                    "HTTP/1.1 200 OK\r\n".to_owned()
                };
                log.lock().expect("log").push(head);
                let mut out = stream;
                let _ = out.write_all(
                    format!("{reply}Content-Length: 0\r\nConnection: close\r\n\r\n").as_bytes(),
                );
            }
        });
        let mut settings = crate::config::InstanceSettings::default();
        settings.headers.set("X-Configured: from-config".parse().expect("header"));
        let host = crate::config::HostKey::parse("127.0.0.1").expect("host");
        let spec = crate::http::ConnectionSpec {
            host: Some(&host),
            flag_insecure: false,
            settings: Some(&settings),
            timeout: crate::types::HttpTimeout::NONE,
        };
        let conn = Connection::resolve(spec, &crate::config::MapEnv::new()).expect("conn").0;
        let t = ReqwestTransport::for_instance("gitea-core/test", &conn, scope(port, ""))
            .expect("transport");
        let req = credentialed(Method::GET, port, OutBody::Empty);
        let resp = t.execute(req).await.expect("followed");

        assert_eq!(resp.status, 200);
        let hop = resp.course.bare_hop.expect("answered bare");
        assert!(hop.url.ends_with("/back"), "{hop:?}");
        let heads = seen.lock().expect("log").clone();
        let (away, back) = (&heads[1], &heads[2]);
        assert!(!away.contains("x-configured") && !away.contains("authorization"), "{away}");
        assert!(back.contains("x-configured: from-config"), "{back}");
        assert!(!back.contains("authorization") && !back.contains("sudo"), "{back}");
    }

    /// Bug this prevents: a write the server confirmed with a `303` reported as plainly failed
    /// when the way to its result was refused (one redirect too many, a signer that did not
    /// answer), so the user ran it again and it was done twice.
    #[test]
    fn a_failure_after_a_confirmed_write_says_it_may_be_done() {
        let refused = || {
            redirect_refused(
                RedirectRefusal::TooMany { limit: MAX_REDIRECTS },
                &reqwest::Url::parse("https://git.example.org/api/v1/x").expect("url"),
            )
        };
        let plain = unread(refused(), &Course::default(), &Method::POST);
        assert!(matches!(plain.kind(), ErrorKind::RedirectRefused { .. }), "{:?}", plain.kind());

        let course = Course {
            confirmed: Some(RedirectedTo {
                status: 303,
                location: "https://git.example.org/api/v1/repos/o/r/issues/5".into(),
                why: WriteStop::ConfirmedAnswerUnread,
            }),
            ..Course::default()
        };
        let e = unread(refused(), &course, &Method::POST);
        let ErrorKind::RedirectedWrite { method, why, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!((method.as_str(), *why), ("POST", WriteStop::ConfirmedAnswerUnread));
        assert!(e.ctx.hint.as_deref().is_some_and(|h| h.starts_with("reading it failed: ")));
    }

    /// Bug this prevents: a storage host or CDN that a download was redirected to, unreachable,
    /// reported as the instance's connection failure, whose advice logs in again at that host
    /// (`gea auth login --host <cdn>`). It is the redirect target's failure, named without the
    /// presigned URL's query, and placed at that host.
    #[tokio::test]
    async fn an_unreachable_redirect_target_is_named_as_that() {
        // Bound and never listened on, and held for the whole test: every connection is refused,
        // and no other process can take the port meanwhile. (Bound and dropped, it was free for
        // anything to take, and on CI something did.)
        let held = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
            .expect("a socket");
        held.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into()).expect("bind");
        let dead = held.local_addr().expect("addr").as_socket().expect("an IP address").port();
        let location: &'static str =
            Box::leak(format!("http://localhost:{dead}/bucket/a?X-Amz-Signature=s3cret").into());
        let (port, _seen) = recording_server(302, location);
        let req = credentialed(Method::GET, port, OutBody::Empty);
        let t = ReqwestTransport::for_instance(
            "gitea-core/test",
            &Connection::default(),
            scope(port, ""),
        )
        .expect("transport");
        let e = t.execute(req).await.expect_err("unreachable");

        let ErrorKind::RedirectTargetUnreachable { url, failure } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert!(matches!(**failure, ErrorKind::Connect { .. }), "{failure:?}");
        assert_eq!(url, &format!("http://localhost:{dead}/bucket/a"));
        assert_eq!(e.ctx.host.as_deref(), Some(format!("localhost:{dead}").as_str()));
        let shown = crate::error::render::render(&e, crate::error::render::Color::Never);
        assert!(
            !shown.contains("gea auth") && !shown.contains("--host"),
            "CDN given instance advice: {shown}"
        );
        assert!(!shown.contains("s3cret"), "{shown}");
        assert!(e.kind().is_transient(), "a storage host's outage can clear");
    }

    /// Never from `https` down to plain `http` off the instance; an `http` instance's own
    /// address stays reachable.
    #[test]
    fn a_redirect_down_to_http_leaves_https_only_off_the_instance() {
        let url = |u: &str| reqwest::Url::parse(u).expect("url");
        let scope = InstanceScope::new(url("https://git.example.org"));
        let from = url("https://git.example.org/api/v1/x");
        assert!(leaves_https(&from, &url("http://cdn.example.org/a"), &scope));
        assert!(leaves_https(&from, &url("http://git.example.org/a"), &scope));
        assert!(!leaves_https(&from, &url("https://cdn.example.org/a"), &scope));
        let plain = InstanceScope::new(url("http://git.example.org"));
        assert!(!leaves_https(
            &url("https://git.example.org/x"),
            &url("http://git.example.org/y"),
            &plain
        ));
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
        let (port, seen) = recording_server(307, "/api/v1/next");
        let body = OutBody::Stream {
            mime: "application/octet-stream".to_owned(),
            src: Source::Bytes(b"data".to_vec()),
            progress: Progress::default(),
        };
        let req = credentialed(Method::PUT, port, body);
        let t = ReqwestTransport::new("gitea-core/test").expect("t");
        let resp = t.execute(req).await.expect("answered");
        assert_eq!(resp.status, 307);
        let stopped = resp.course.stopped_write.expect("a write stopped");
        assert_eq!(stopped.why, WriteStop::BodyNotResendable);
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

    /// Bug this prevents: the transport and the credential helper judging an http instance's
    /// move to https by two rules, so a redirect a request followed was refused the token git
    /// asked for, or the other way round; and a move from https down to http taken as the
    /// same request.
    #[test]
    fn one_rule_judges_a_move_to_https() {
        for (from, to, same) in [
            ("http://h", "https://h", true),
            ("http://h:3000", "https://h:3000", true),
            ("http://h:443", "https://h", false),
            ("http://h:3000", "https://h", false),
            ("http://h", "https://h:80", false),
            ("https://h", "http://h", false),
            ("https://h:3000", "http://h:3000", false),
            ("https://h", "https://h:443", true),
            ("http://h", "http://h:3000", false),
        ] {
            let url = |s: &str| reqwest::Url::parse(s).expect("a URL");
            let (a, b) = (url(from), url(to));
            assert_eq!(crate::http::confine::same_port_upgraded(&a, &b), same, "{from} -> {to}");
        }
    }
}
