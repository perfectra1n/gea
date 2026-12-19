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

use std::fmt;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{Stream, StreamExt, TryStreamExt};
use http::{HeaderMap, HeaderName, Method, StatusCode};

use super::connection::{Connection, TlsPolicy};
use super::multipart::{self, Part, Progress};
use super::{Source, redact};
use crate::config::hosts;
use crate::error::{Error, ErrorKind, Phase, Result, TlsProblem, local_failure, usage};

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
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status.as_u16())
            .field("headers", &redact::header_map(&self.headers))
            .finish_non_exhaustive()
    }
}

impl Response {
    pub fn new(status: StatusCode, headers: HeaderMap, body: ByteStream) -> Self {
        Self { status, headers, body }
    }

    /// Build a fully-buffered response. Used by fakes and by anything that has already read
    /// the body.
    pub fn from_bytes(status: StatusCode, headers: HeaderMap, body: Bytes) -> Self {
        Self { status, headers, body: once_stream(body) }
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

/// Production transport.
pub struct ReqwestTransport {
    inner: reqwest::Client,
    /// The configured instance headers' names: removed, with `Authorization`, from a request
    /// re-issued to another origin after a redirect. Empty means reqwest follows redirects
    /// itself. See [`ReqwestTransport::with_connection`].
    strip: Arc<[HeaderName]>,
    /// Whether a client certificate is configured, so a handshake the server refused for want
    /// of one can say how to configure it.
    has_identity: bool,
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
    /// # Redirects and what may follow them
    ///
    /// reqwest drops `Authorization` and `Cookie` when a redirect leaves the origin, but forwards
    /// every other header — so a release asset redirected to object storage would carry `Sudo`,
    /// `X-Gitea-OTP`, a request signature, or an access proxy's `CF-Access-Client-Secret` there.
    /// The policy therefore stops at a redirect to another origin, and [`Transport::execute`]
    /// re-issues a `GET` or `HEAD` itself without any header [`redact::SENSITIVE_HEADERS`] names
    /// and without the configured headers.
    pub fn with_connection(user_agent: &str, conn: &Connection) -> Result<Self> {
        let strip: Arc<[HeaderName]> = redact::SENSITIVE_HEADERS
            .iter()
            .filter_map(|n| HeaderName::from_bytes(n.as_bytes()).ok())
            .chain(conn.header_names().cloned())
            .collect();
        let builder = reqwest::Client::builder()
            .user_agent(user_agent)
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(30))
            .redirect(redirect_policy(conn.tls()));
        let inner = conn
            .configure(builder)
            .build()
            .map_err(|e| local_failure("could not initialise the HTTP client", e))?;
        Ok(Self { inner, strip, has_identity: conn.has_identity() })
    }

    /// As [`ReqwestTransport::with_connection`], following no redirect at all: every `3xx` is
    /// returned as it is, for a caller that follows them itself (a signing [`super::Client`]).
    pub fn without_redirects(user_agent: &str, conn: &Connection) -> Result<Self> {
        let builder = reqwest::Client::builder()
            .user_agent(user_agent)
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none());
        let inner = conn
            .configure(builder)
            .build()
            .map_err(|e| local_failure("could not initialise the HTTP client", e))?;
        Ok(Self { inner, strip: Arc::new([]), has_identity: conn.has_identity() })
    }

    pub fn from_client(inner: reqwest::Client) -> Self {
        Self { inner, strip: Arc::new([]), has_identity: false }
    }

    /// Follow a redirect to another origin that the policy stopped at, without the sensitive and
    /// configured headers: see [`ReqwestTransport::with_connection`]. Anything but a
    /// `GET`/`HEAD`, a downgrade to `http`, or a missing `Location` returns the redirect as it is.
    async fn follow_across_origins(
        &self,
        method: &Method,
        headers: HeaderMap,
        timeout: Option<Duration>,
        mut resp: reqwest::Response,
        host: &str,
        scheme: &str,
    ) -> Result<reqwest::Response> {
        if self.strip.is_empty() || !matches!(*method, Method::GET | Method::HEAD) {
            return Ok(resp);
        }
        let headers = self.for_another_origin(headers);
        for _ in 0..MAX_REDIRECTS {
            let Some(next) = cross_origin_location(&resp) else { return Ok(resp) };
            let mut rb = self.inner.request(method.clone(), next).headers(headers.clone());
            if let Some(t) = timeout {
                rb = rb.timeout(t);
            }
            resp = rb.send().await.map_err(|e| self.classify(&e, host, scheme))?;
        }
        // The same answer the policy gives a same-origin chain that will not end.
        match cross_origin_location(&resp) {
            Some(_) => Err(too_many_redirects(host, scheme)),
            None => Ok(resp),
        }
    }

    /// `headers` without anything that must stay with the instance: every name the redaction
    /// list or the connection's configured headers name, and every value marked sensitive
    /// where it was made (a `gea api -H` header among them).
    fn for_another_origin(&self, headers: HeaderMap) -> HeaderMap {
        let mut kept = HeaderMap::new();
        for (name, value) in &headers {
            if !value.is_sensitive() && !self.strip.contains(name) {
                kept.append(name.clone(), value.clone());
            }
        }
        kept
    }

    fn classify(&self, e: &reqwest::Error, host: &str, scheme: &str) -> Error {
        classify_reqwest(e, host, scheme, self.has_identity)
    }
}

/// The error for a redirect chain longer than [`MAX_REDIRECTS`], wherever it is counted.
pub(crate) fn too_many_redirects(host: &str, scheme: &str) -> Error {
    let (h, port) = split_port(host);
    Error::new(ErrorKind::Connect {
        host: h,
        port,
        cause: format!("more than {MAX_REDIRECTS} redirects"),
        scheme: scheme.to_owned(),
    })
}

/// How many redirects one request follows, the same as reqwest's own default.
pub(crate) const MAX_REDIRECTS: usize = 10;

/// Where a redirect response points, when that is another origin reached by a scheme the
/// request may move to (the same one, or `http` to `https`).
fn cross_origin_location(resp: &reqwest::Response) -> Option<reqwest::Url> {
    if !resp.status().is_redirection() {
        return None;
    }
    let location = resp.headers().get(http::header::LOCATION)?.to_str().ok()?;
    let next = resp.url().join(location).ok()?;
    let from = resp.url();
    let scheme_ok =
        next.scheme() == from.scheme() || (from.scheme() == "http" && next.scheme() == "https");
    (scheme_ok && !may_follow(from, &next)).then_some(next)
}

/// Redirects under `tls`: up to [`MAX_REDIRECTS`] within the origin (or that host upgraded to
/// `https`, see [`may_follow`]).
///
/// A redirect elsewhere stops, for [`ReqwestTransport::follow_across_origins`] to re-issue
/// without the credentials and configured headers. With verification off it is refused instead:
/// certificate checks off is a statement about one instance's certificate, and following a
/// redirect elsewhere with them still off would extend it to a host nobody vouched for.
fn redirect_policy(tls: &TlsPolicy) -> reqwest::redirect::Policy {
    let refuse = tls.accepts_invalid_certs();
    reqwest::redirect::Policy::custom(move |attempt| {
        // Exactly `Policy::limited`'s test (reqwest 0.13.1, `redirect.rs`): `previous` starts
        // with the original URL, which is not a redirect, so the limit is `> max`.
        if attempt.previous().len() > MAX_REDIRECTS {
            return attempt.error(format!("more than {MAX_REDIRECTS} redirects"));
        }
        match attempt.previous().first() {
            Some(start) if !may_follow(start, attempt.url()) => {
                if refuse {
                    let refused = CrossOriginRedirect {
                        from: origin_of(start),
                        to: origin_of(attempt.url()),
                    };
                    attempt.error(refused)
                } else {
                    attempt.stop()
                }
            }
            _ => attempt.follow(),
        }
    })
}

/// Whether a redirect from `start` to `next` stays on the instance: the same origin, or the
/// same host moving from `http` to `https` — on the default https port, or on the port it was
/// already on. Any other port on that host is another service.
pub(crate) fn may_follow(start: &reqwest::Url, next: &reqwest::Url) -> bool {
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

/// A redirect refused by [`redirect_policy`]; found again in the error chain by
/// [`classify_reqwest`], which turns it into [`ErrorKind::InsecureRedirectRefused`].
#[derive(Debug)]
struct CrossOriginRedirect {
    from: String,
    to: String,
}

impl fmt::Display for CrossOriginRedirect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "refused a redirect from {} to {} with certificate checks off",
            self.from, self.to
        )
    }
}

impl std::error::Error for CrossOriginRedirect {}

impl Transport for ReqwestTransport {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        Box::pin(async move {
            let host = host_of(&req.url);
            let scheme = scheme_of(&req.url);
            let method = req.method.clone();
            // Kept for a request re-issued across origins; only then is the copy needed.
            let headers = (!self.strip.is_empty()).then(|| req.headers.clone());
            let mut rb = self.inner.request(req.method.clone(), &req.url).headers(req.headers);
            if let Some(t) = req.timeout {
                rb = rb.timeout(t);
            }
            rb = match req.body {
                OutBody::Empty => rb,
                OutBody::Bytes { mime, data } => {
                    rb.header(http::header::CONTENT_TYPE, mime).body(data)
                }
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

            let resp = rb.send().await.map_err(|e| self.classify(&e, &host, &scheme))?;
            let resp = match headers {
                Some(headers) => {
                    self.follow_across_origins(&method, headers, req.timeout, resp, &host, &scheme)
                        .await?
                }
                None => resp,
            };
            let status = resp.status();
            let headers = resp.headers().clone();
            // `bytes_stream` keeps large downloads out of RAM. A mid-body failure becomes a
            // `Timeout { phase: Body }` rather than a connect error, which matters because the
            // retry policy treats them differently: bytes already delivered means the request
            // *was* processed.
            let body =
                resp.bytes_stream().map_err(move |e| classify_reqwest_body(&e, &host)).boxed();
            Ok(Response::new(status, headers, body))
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
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let rest = rest.split_once('@').map_or(rest, |(_, r)| r);
    rest.split(['/', '?', '#']).next().unwrap_or(rest).to_owned()
}

/// Split a reqwest failure into the taxonomy the renderer can give advice for.
///
/// reqwest's own predicates only distinguish connect/timeout/body, so the finer distinctions —
/// DNS versus TCP versus certificate, and specifically *private CA* — come from walking the
/// source chain. String matching on an error chain is unlovely, but the alternative is telling
/// a user behind a corporate CA "connection failed", which sends them to debug their network
/// instead of their trust store.
fn classify_reqwest(e: &reqwest::Error, host: &str, scheme: &str, has_identity: bool) -> Error {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = source {
        if let Some(refused) = err.downcast_ref::<CrossOriginRedirect>() {
            return Error::new(ErrorKind::InsecureRedirectRefused {
                from: refused.from.clone(),
                to: refused.to.clone(),
            });
        }
        source = err.source();
    }
    if e.is_redirect() {
        return too_many_redirects(host, scheme);
    }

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
}

impl Canned {
    pub fn new(status: u16) -> Self {
        Self {
            status: StatusCode::from_u16(status).expect("test used an invalid status code"),
            headers: Vec::new(),
            body: Bytes::new(),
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
            Ok(Response::from_bytes(reply.status, headers, reply.body))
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

    /// Bug this prevents: the relaxed policy stopping one hop earlier (or later) than
    /// `Policy::limited`, so the same redirect chain succeeds with the flag and fails without it.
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

    /// A plain-HTTP server that answers each request with `reply(request head)` and records the
    /// heads it was sent, lowercased.
    fn recording_server(
        reply: impl Fn(&str) -> String + Send + 'static,
    ) -> (u16, Arc<Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut head = String::new();
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    head.push_str(&line);
                    line.clear();
                }
                let head = head.to_ascii_lowercase();
                let out = reply(&head);
                log.lock().unwrap_or_else(PoisonError::into_inner).push(head);
                let mut stream = stream;
                let _ = stream.write_all(out.as_bytes());
            }
        });
        (port, seen)
    }

    fn ok_reply(_: &str) -> String {
        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_owned()
    }

    fn redirect_reply(to: String) -> impl Fn(&str) -> String {
        move |head: &str| {
            if head.starts_with("get /start") {
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            } else {
                ok_reply(head)
            }
        }
    }

    fn with_headers() -> Connection {
        let mut settings = crate::config::InstanceSettings::default();
        settings.headers.set("CF-Access-Client-Secret: s3cr3t".parse().expect("header"));
        let host = crate::config::HostKey::parse("127.0.0.1").expect("host");
        let spec = crate::http::ConnectionSpec {
            host: Some(&host),
            settings: Some(&settings),
            ..Default::default()
        };
        Connection::resolve(spec, &crate::config::MapEnv::new()).expect("connection").0
    }

    fn get_with(url: &str, conn: &Connection) -> HttpRequest {
        let mut req = get(url);
        req.headers.insert(http::header::AUTHORIZATION, "token t0k".parse().expect("value"));
        req.headers.insert("sudo", "someone".parse().expect("value"));
        req.headers.insert("x-gitea-otp", "123456".parse().expect("value"));
        req.headers.insert("x-keep", "plain".parse().expect("value"));
        conn.apply_headers(&mut req.headers);
        req
    }

    /// Bug this prevents: an access proxy's secret header following a release-asset redirect to
    /// object storage, which reqwest would forward: it strips only `Authorization` and `Cookie`.
    #[tokio::test]
    async fn a_cross_origin_redirect_drops_configured_headers_and_authorization() {
        let (b, b_seen) = recording_server(ok_reply);
        let (a, a_seen) = recording_server(redirect_reply(format!("http://localhost:{b}/x")));
        let conn = with_headers();
        let t = ReqwestTransport::with_connection("gitea-core/test", &conn).expect("transport");
        let resp = t
            .execute(get_with(&format!("http://127.0.0.1:{a}/start"), &conn))
            .await
            .expect("followed");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.bytes().await.expect("body"), "ok");
        let a_head = a_seen.lock().unwrap().join("");
        assert!(a_head.contains("cf-access-client-secret: s3cr3t"), "{a_head}");
        let b_head = b_seen.lock().unwrap().join("");
        assert!(b_head.starts_with("get /x"), "{b_head}");
        assert!(!b_head.contains("cf-access-client-secret"), "{b_head}");
        for name in redact::SENSITIVE_HEADERS {
            assert!(!b_head.contains(&format!("\n{name}:")), "{name} followed: {b_head}");
        }
        assert!(b_head.contains("x-keep: plain"), "an ordinary header still goes: {b_head}");
    }

    /// Bug this prevents: `Sudo` and `X-Gitea-OTP` following a redirect to another host on a
    /// client with no configured headers, because reqwest strips only `Authorization`.
    #[tokio::test]
    async fn a_cross_origin_redirect_drops_credentials_with_no_configured_headers() {
        let (b, b_seen) = recording_server(ok_reply);
        let (a, _) = recording_server(redirect_reply(format!("http://localhost:{b}/x")));
        let conn = Connection::default();
        let t = ReqwestTransport::with_connection("gitea-core/test", &conn).expect("transport");
        let resp = t
            .execute(get_with(&format!("http://127.0.0.1:{a}/start"), &conn))
            .await
            .expect("followed");
        assert_eq!(resp.status, 200);
        let b_head = b_seen.lock().unwrap().join("");
        for name in ["authorization", "sudo", "x-gitea-otp"] {
            assert!(!b_head.contains(name), "{name} followed: {b_head}");
        }
    }

    /// Bug this prevents: a chain of redirects between origins ending in whatever the last hop
    /// answered, where a same-origin chain of the same length is an error.
    #[tokio::test]
    async fn too_many_cross_origin_hops_is_the_same_error_as_too_many_redirects() {
        // Two servers that send every request to each other.
        let ports = Arc::new(Mutex::new((0u16, 0u16)));
        let (pa, pb) = (ports.clone(), ports.clone());
        let (a, _) = recording_server(move |_| {
            let b = pa.lock().unwrap().1;
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://localhost:{b}/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        let (b, _) = recording_server(move |_| {
            let a = pb.lock().unwrap().0;
            format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{a}/x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        *ports.lock().unwrap() = (a, b);
        let t = ReqwestTransport::new("gitea-core/test").expect("transport");
        let across = t.execute(get(&format!("http://127.0.0.1:{a}/x"))).await.expect_err("endless");
        let (port, _) = endless_redirects();
        let within =
            t.execute(get(&format!("http://127.0.0.1:{port}/0"))).await.expect_err("endless");
        for e in [&across, &within] {
            match e.kind() {
                ErrorKind::Connect { cause, .. } => assert!(cause.contains("redirects"), "{cause}"),
                other => panic!("{other:?}"),
            }
        }
    }

    /// Bug this prevents: a header typed with `gea api -H` (often a credential gea cannot
    /// recognise by name) following a redirect to another host.
    #[tokio::test]
    async fn a_sensitive_marked_value_is_not_sent_to_another_origin() {
        let (b, b_seen) = recording_server(ok_reply);
        let (a, _) = recording_server(redirect_reply(format!("http://localhost:{b}/x")));
        let t = ReqwestTransport::new("gitea-core/test").expect("transport");
        let mut req = get(&format!("http://127.0.0.1:{a}/start"));
        let mut v = http::HeaderValue::from_static("own-secret");
        v.set_sensitive(true);
        req.headers.insert("x-custom-auth", v);
        let resp = t.execute(req).await.expect("followed");
        assert_eq!(resp.status, 200);
        let b_head = b_seen.lock().unwrap().join("");
        assert!(!b_head.contains("own-secret"), "{b_head}");
    }

    /// Bug this prevents: a request signature (good for about twenty seconds, for this path) and
    /// its digest following a redirect to object storage, where they could be replayed.
    #[tokio::test]
    async fn a_cross_origin_redirect_drops_a_request_signature() {
        let (b, b_seen) = recording_server(ok_reply);
        let (a, _) = recording_server(redirect_reply(format!("http://localhost:{b}/x")));
        let t = ReqwestTransport::new("gitea-core/test").expect("transport");
        let mut req = get(&format!("http://127.0.0.1:{a}/start"));
        req.headers
            .insert("signature", "keyId=\"SHA256:x\",signature=\"s\"".parse().expect("value"));
        req.headers.insert("digest", "SHA-512=abc".parse().expect("value"));
        let resp = t.execute(req).await.expect("followed");
        assert_eq!(resp.status, 200);
        let b_head = b_seen.lock().unwrap().join("");
        assert!(!b_head.contains("signature") && !b_head.contains("digest"), "{b_head}");
    }

    #[tokio::test]
    async fn a_same_origin_redirect_keeps_configured_headers() {
        let (a, seen) = recording_server(redirect_reply("/next".to_owned()));
        let conn = with_headers();
        let t = ReqwestTransport::with_connection("gitea-core/test", &conn).expect("transport");
        let resp = t
            .execute(get_with(&format!("http://127.0.0.1:{a}/start"), &conn))
            .await
            .expect("followed");
        assert_eq!(resp.status, 200);
        let heads = seen.lock().unwrap().clone();
        assert_eq!(heads.len(), 2, "{heads:?}");
        assert!(
            heads[1].starts_with("get /next") && heads[1].contains("cf-access-client-secret"),
            "{heads:?}"
        );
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
        assert_eq!(split_port("localhost:3000"), ("localhost".to_owned(), 3000));
        assert_eq!(split_port("git.example.org"), ("git.example.org".to_owned(), 0));
        assert_eq!(split_port("[::1]:3000"), ("[::1]".to_owned(), 3000));
        assert_eq!(split_port("host:junk"), ("host:junk".to_owned(), 0));
    }
}
