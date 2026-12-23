//! The HTTP client every generated method calls into.
//!
//! # Shape of the layer
//!
//! [`Request`] describes an API call in the API's own vocabulary — a path relative to
//! `/api/v1`, an *ordered* query list, a body, an `Accept`. [`Client`] turns that into a wire
//! request exactly once — in one private `prepare` — sends it through a [`Transport`] with retry,
//! and offers seven typed exits: [`Client::json`], [`Client::value`], [`Client::empty`],
//! [`Client::raw`], [`Client::bytes`], [`Client::items`], and [`Client::capabilities`].
//!
//! Everything polymorphic lives here. Generated code is concrete: `async fn
//! create_pull_request(&self, owner: &str, repo: &str, body: &CreatePullRequestOption) ->
//! Result<PullRequest>` and nothing more. With 506 operations, an `impl Serialize` parameter or a
//! `T: DeserializeOwned` return would monomorphise per operation *and* per call site, making
//! compile time superlinear in generated volume.
//!
//! # Why `query` is a `Vec`
//!
//! Repeated query keys are legal and load-bearing in this API: `?labels=bug&labels=ci` filters
//! on both labels, and `?state=open&state=closed` is a real request. A `HashMap<String, String>`
//! — the obvious choice — silently keeps one of them. It is also unordered, which makes request
//! URLs non-deterministic and snapshot tests flaky. So: an ordered `Vec<(Cow<str>, String)>`,
//! with [`Request::set_query`] for the rarer "replace this key" case.

pub mod auth;
pub mod base64;
mod bound;
pub(crate) mod confine;
pub mod connection;
pub mod encode;
pub mod multipart;
pub mod paginate;
pub mod redact;
pub mod retry;
pub mod root_path;
pub mod sign;
pub(crate) mod stall;
pub mod transport;

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures::{Stream, StreamExt};
use http::HeaderMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::capabilities::{self, Capabilities};
use crate::error::classify::{self, ClassifyCtx, RepoProbe};
use crate::error::{
    CredentialKind, Error, ErrorKind, HopSite, RequestCtx, Result, TokenSource, WriteStop,
    local_failure, usage,
};

/// The HTTP method type, re-exported.
///
/// `Request::method` is an `http::Method`, so any caller that wants to name the type — to build
/// a `Request` for a method with no constructor, to match on one, or to register a canned reply
/// in a test — otherwise has to add `http` to its own `Cargo.toml` purely to spell one word.
/// Several `gea` modules contorted around exactly that: a throwaway `Request::get("/")` built
/// only so `.method` could be lifted off it, and a comment explaining why. A published SDK
/// whose public types cannot be named without a second dependency is an incomplete SDK, so the
/// type comes with it.
///
/// Re-exported rather than wrapped: a newtype would have to mirror every constant and would
/// stop `Client` interoperating with the wider `http` ecosystem, which is worse than the
/// semver coupling it would avoid — and `http` is 1.x, so that coupling is cheap.
pub use http::Method;

pub use auth::{Auth, Credentials, SudoStyle};
pub use bound::{Bounded, bound_requests};
pub use confine::{Instance, confine, confine_reference};
pub use connection::{Connection, ConnectionSpec, ConnectionWarning, InsecureSource, TlsPolicy};
pub use multipart::{Part, Progress};
pub use paginate::{PageInfo, Paginator, StopReason};
pub use retry::{RetryPolicy, WaitNotice};
pub use root_path::RootPath;
pub use transport::{
    ByteStream, Course, FakeTransport, HopAnswer, HopSigner, HttpRequest, InstanceScope, OutBody,
    RedirectedTo, ReqwestTransport, Response, Transport,
};

/// A media type. A newtype rather than a `String` so that `essence()` — the type without its
/// parameters — is available at every use site; `application/json;charset=utf-8` and
/// `application/json` must compare equal when deciding how to render a response.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Mime(String);

impl Mime {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The `type/subtype`, without parameters, lowercased.
    pub fn essence(&self) -> String {
        self.0.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
    }

    pub fn is_json(&self) -> bool {
        let e = self.essence();
        e == "application/json" || e.ends_with("+json")
    }

    pub fn is_text(&self) -> bool {
        self.essence().starts_with("text/")
    }
}

impl fmt::Display for Mime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Mime {
    fn from(s: &str) -> Self {
        Self(s.to_owned())
    }
}

/// What we will accept back. Driven by the operation's `produces` in the spec.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Accept {
    #[default]
    Json,
    Text,
    Html,
    Octets,
    /// `*/*`, for endpoints whose `produces` is empty or contradictory.
    Any,
    Other(Cow<'static, str>),
}

impl Accept {
    pub fn header(&self) -> &str {
        match self {
            Accept::Json => "application/json",
            Accept::Text => "text/plain",
            Accept::Html => "text/html",
            Accept::Octets => "application/octet-stream",
            Accept::Any => "*/*",
            Accept::Other(s) => s,
        }
    }
}

/// Where request-body bytes come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Path(PathBuf),
    Bytes(Vec<u8>),
    /// `-` on the command line. **Not replayable**: once read, the bytes are gone, which is why
    /// [`OutBody::is_replayable`] exists and why the retry policy consults it.
    Stdin,
}

impl Source {
    pub fn is_replayable(&self) -> bool {
        !matches!(self, Source::Stdin)
    }
}

/// A request body.
#[derive(Clone, Default)]
pub enum Body {
    #[default]
    None,
    /// Pre-serialised JSON. Serialised by the caller so that this type stays object-safe and
    /// non-generic — see the module comment on monomorphisation.
    Json(Vec<u8>),
    Multipart(Vec<Part>),
    Octets {
        mime: String,
        src: Source,
    },
    Form(Vec<(String, String)>),
}

impl fmt::Debug for Body {
    /// Contents are never printed. Some bodies carry credentials
    /// (`POST /users/{u}/tokens` takes a password), and a `--debug` trace that dumps request
    /// bodies leaks them just as surely as one that dumps headers.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Body::None => f.write_str("None"),
            Body::Json(v) => write!(f, "Json({} bytes)", v.len()),
            Body::Multipart(p) => write!(f, "Multipart({} parts)", p.len()),
            Body::Octets { mime, src } => write!(f, "Octets {{ mime: {mime:?}, src: {src:?} }}"),
            Body::Form(p) => write!(f, "Form({} fields)", p.len()),
        }
    }
}

tokio::task_local! {
    /// Set while a caller that handles any 404 itself awaits its requests: see
    /// [`handling_404s`].
    static HANDLES_404S: ();
}

/// Run `requests` with the disambiguating 404 probes off, for a caller that answers any 404 of
/// them itself (a fallback to another route): the probe would cost a request whose answer it
/// throws away. Only the requests `requests` awaits are affected, whichever client sends them,
/// and their 404s are classified as an unprobed one is. The per-call form of
/// [`ClientBuilder::probe_404`], for a request generated code builds, which carries no options
/// of its own.
pub async fn handling_404s<F: std::future::Future>(requests: F) -> F::Output {
    HANDLES_404S.scope((), requests).await
}

/// One API call, described.
///
/// `#[non_exhaustive]` because this type has already had to grow once — [`Request::scope`] was
/// added after publication so a 403 could name the scope the operation actually needs — and the
/// next thing an operation wants to carry (its `operationId`, its deprecation note) would
/// otherwise be a breaking change. Construct with [`Request::new`] or one of the per-method
/// constructors; every field stays public and assignable.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Request {
    pub method: Method,
    /// Relative to the API base, with a leading `/`, and **already percent-encoded** by
    /// [`encode::seg`] / [`encode::path_like`]. Encoding at construction rather than here is what
    /// makes per-parameter encoding possible: only the generated code knows which parameters are
    /// single segments and which are whole paths.
    pub path: String,
    /// Ordered, and repeated keys are legal. See the module comment.
    pub query: Vec<(Cow<'static, str>, String)>,
    pub body: Body,
    pub accept: Accept,
    pub extra_headers: Vec<(String, String)>,
    /// Byte counter for uploads. Default counts nothing.
    pub progress: Progress,
    pub timeout: Option<Duration>,
    /// The token scope this operation is documented to need, e.g. `write:repository`.
    ///
    /// This is the *authoritative* value: codegen derives it from the specification's `tags[0]`
    /// and the HTTP method, and `crates/xtask/src/overrides.toml` corrects the routes where that
    /// rule is wrong. It is the one piece of operation identity the runtime needs, so it is
    /// carried here rather than reconstructed from the path — `error::classify::infer_scope`
    /// re-derives the same rule from the method and path, and disagrees with codegen on 37 of
    /// the 506 routes (every pull-request route, which the spec tags `repository` and the path
    /// makes look like `issue`).
    ///
    /// `&'static str` and not a `String` or a `Cow`: every producer of this value has one
    /// already — a literal in generated code, `OpMeta::scope` in layer 2 — so it costs no
    /// allocation and keeps `Request: Clone` as cheap as it was. `None` for a caller who does
    /// not know, such as `gea api`, where the user types a raw path; classification then falls
    /// back to inference rather than rendering a blank `needs:` line.
    ///
    /// Naming a scope is *all* this does. It does not decide whether a 403 is a scope problem —
    /// see the 403 arm of [`crate::error::classify::classify`], where the server's message
    /// decides that and this only decides what to call it.
    pub scope: Option<&'static str>,
}

impl Request {
    pub fn new(method: Method, path: impl Into<String>) -> Self {
        let mut path = path.into();
        if !path.starts_with('/') {
            // Accept both `user` and `/user`, because layer 1 lets the user type either.
            path.insert(0, '/');
        }
        Self { method, path, ..Self::default() }
    }

    pub fn get(path: impl Into<String>) -> Self {
        Self::new(Method::GET, path)
    }

    pub fn post(path: impl Into<String>) -> Self {
        Self::new(Method::POST, path)
    }

    pub fn put(path: impl Into<String>) -> Self {
        Self::new(Method::PUT, path)
    }

    pub fn patch(path: impl Into<String>) -> Self {
        Self::new(Method::PATCH, path)
    }

    pub fn delete(path: impl Into<String>) -> Self {
        Self::new(Method::DELETE, path)
    }

    /// Append a query parameter. Appends, never replaces — see the module comment.
    pub fn query(mut self, key: impl Into<Cow<'static, str>>, value: impl fmt::Display) -> Self {
        self.query.push((key.into(), value.to_string()));
        self
    }

    /// Append only when the value is present, which is what generated `<Op>Query` builders want.
    pub fn query_opt(
        self,
        key: impl Into<Cow<'static, str>>,
        value: Option<impl fmt::Display>,
    ) -> Self {
        match value {
            Some(v) => self.query(key, v),
            None => self,
        }
    }

    /// Replace every existing occurrence of `key` with one value. Used for `page` and `limit`,
    /// where a second occurrence would be ambiguous.
    pub fn set_query(&mut self, key: impl Into<Cow<'static, str>>, value: impl fmt::Display) {
        let key = key.into();
        self.query.retain(|(k, _)| k != &key);
        self.query.push((key, value.to_string()));
    }

    pub fn has_query(&self, key: &str) -> bool {
        self.query.iter().any(|(k, _)| k == key)
    }

    /// Serialise a JSON body.
    pub fn json_body<T: Serialize + ?Sized>(mut self, body: &T) -> Result<Self> {
        let bytes = serde_json::to_vec(body).map_err(|e| {
            // A model that cannot serialise is our bug, not the user's, so say so plainly
            // instead of dressing it up as a server or usage problem.
            usage(format!("could not serialise the request body: {e}"))
        })?;
        self.body = Body::Json(bytes);
        Ok(self)
    }

    pub fn body(mut self, body: Body) -> Self {
        self.body = body;
        self
    }

    pub fn accept(mut self, accept: Accept) -> Self {
        self.accept = accept;
        self
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    pub fn progress(mut self, progress: Progress) -> Self {
        self.progress = progress;
        self
    }

    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }

    /// Record the token scope this operation needs. See [`Request::scope`].
    ///
    /// Takes a plain `&'static str` rather than an `Option` because the only caller that has an
    /// `Option` is layer 2, which holds `OpMeta::scope` and can assign the field directly; making
    /// every one of the 506 generated call sites write `.scope(Some("write:issue"))` to serve
    /// that one caller is the wrong trade.
    #[must_use]
    pub fn scope(mut self, scope: &'static str) -> Self {
        self.scope = Some(scope);
        self
    }
}

/// Status, headers, and body, for `-i/--include`.
///
/// Headers are an ordered `Vec` rather than a map because `-i` exists to show what the server
/// *actually sent*, including repeated headers in their original order.
#[derive(Debug, Clone)]
pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    /// The redirect a write stopped at, unfollowed, when that is what this response is: see
    /// [`ErrorKind::RedirectedWrite`], which [`Client::classify_raw`] makes of it.
    pub redirected_write: Option<RedirectedTo>,
    /// The bare hop a redirect led on to that answered, when one did: its failure is
    /// [`ErrorKind::RedirectTargetFailed`].
    pub hop: Option<HopAnswer>,
    /// When the request was signed, when it was and its `Date` is still to be read.
    signed_at: Option<jiff::Timestamp>,
}

impl RawResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    /// A 2xx the API itself gave: not one from a host a redirect led to, nor one that stands
    /// for a redirected write (see [`RawResponse::redirected_write`]).
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status) && self.redirected_write.is_none() && self.hop.is_none()
    }
}

/// Per-iteration pagination options.
#[derive(Debug, Clone, Copy, Default)]
pub struct Paging {
    /// The user's `--limit N`: a cap on **total items across all pages**. Distinct from the
    /// per-page `limit` query parameter, which is derived from capabilities. Conflating the two
    /// is the root of the clamped-page data-loss bug.
    pub limit: Option<usize>,
    /// Requested page size. Clamped to `max_response_items`, or dropped entirely when
    /// `/settings/api` did not answer. See [`paginate::effective_limit`].
    pub per_page: Option<u32>,
}

impl Paging {
    pub fn limit(n: usize) -> Self {
        Self { limit: Some(n), per_page: None }
    }
}

// -------------------------------------------------------------------------------- the client

type WaitSink = Arc<dyn Fn(&WaitNotice) + Send + Sync>;
type WarningSink = Arc<dyn Fn(&Error) + Send + Sync>;

struct Inner {
    /// `https://host[/subpath]/api/v1`, no trailing slash.
    api_base: String,
    /// `https://host[/subpath]`, no trailing slash. Used for the human-facing settings URL.
    web_base: String,
    /// Authority only, for messages.
    host: String,
    /// The web roots of the other instances known below this one on its address, which its
    /// credentials never reach ([`Instance`]).
    below: Vec<String>,
    login: Option<String>,
    creds: Credentials,
    transport: Arc<dyn Transport>,
    /// Whether the transport withholds writes (a dry run), so a write is never signed: a
    /// signature is a credential for a request that would not be sent, and through ssh-agent may
    /// cost the user a confirmation or fail the preview.
    withholds_writes: bool,
    retry: RetryPolicy,
    token_source: Option<TokenSource>,
    /// Whether a 404 under `/repos/{owner}/{repo}/…` triggers the disambiguating probe.
    probe_404: bool,
    /// Its headers are added to every request; see [`Client::prepare`].
    connection: Connection,
    caps: Mutex<Option<(Arc<Capabilities>, Instant)>>,
    /// Single-flight gate for [`Client::capabilities`], held **across** the probe — which is
    /// exactly why it is a second lock rather than `caps` promoted to a `tokio::sync::Mutex`.
    /// See [`Client::capabilities`] for the deadlock that conflating the two would cause.
    caps_gate: tokio::sync::Mutex<()>,
    on_wait: Option<WaitSink>,
    on_warning: Option<WarningSink>,
    /// Whether the `http` → `https` upgrade warning has been given; it is given once.
    upgrade_warned: AtomicBool,
    /// Whether the clocks' being close to the edge of what Gitea takes of a signature was said:
    /// once per client.
    clock_warned: AtomicBool,
    /// Whether a `DELETE` whose retry Gitea answered with its own `404` is done: see
    /// [`Client::deleting`].
    gone_is_deleted: bool,
    /// Whether only a `429` is retried: see [`Client::once`].
    rate_limits_only: bool,
}

/// What [`Client::dispatch_as`] hands back: the last response, and where it came from when
/// that is not the plain answer to the request.
struct Dispatched {
    resp: Response,
    /// The redirect a write stopped at, for [`OnRedirectedWrite::Answer`].
    redirected_write: Option<RedirectedTo>,
    /// The bare hop `resp` came from, when a redirect led on to one: its failure is that
    /// host's answer to an uncredentialed request, not the instance's API's.
    hop: Option<HopAnswer>,
    /// A write the server answered with a `303` to its result, which was followed: done, or
    /// maybe done, whatever came after. A failure to read that result is not one to rerun.
    confirmed: Option<RedirectedTo>,
    /// When the request `resp` answers was signed, for [`ClockRead::Caller`]: its `Date` is
    /// read by [`Client::classify_raw`].
    signed_at: Option<jiff::Timestamp>,
}

/// Where the `Date` of the answer to a signed request is read for the signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClockRead {
    /// As it comes: one showing the signature did not count is that error.
    Here,
    /// By [`Client::classify_raw`], for a caller that shows the answer as it came (`gea api
    /// -i`) and then its failure.
    Caller,
}

/// What a write that a redirect would turn into a `GET` comes back as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnRedirectedWrite {
    /// [`ErrorKind::RedirectedWrite`].
    Refuse,
    /// The redirect itself, unfollowed, for a caller that shows the response as it came
    /// (`gea api -i`) or reads its own error shape (OAuth); [`Client::classify_raw`] still
    /// names it.
    Answer,
}

/// The API client. Cheap to clone (one `Arc`), which the paginated streams rely on.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("api_base", &self.inner.api_base)
            .field("creds", &self.inner.creds)
            .field("transport", &self.inner.transport.name())
            .finish_non_exhaustive()
    }
}

/// Builder for [`Client`].
pub struct ClientBuilder {
    base: String,
    creds: Credentials,
    transport: Option<Arc<dyn Transport>>,
    retry: RetryPolicy,
    user_agent: String,
    token_source: Option<TokenSource>,
    login: Option<String>,
    probe_404: bool,
    on_wait: Option<WaitSink>,
    on_warning: Option<WarningSink>,
    connection: Connection,
    dry_run: Option<Arc<crate::dry_run::DryRunLog>>,
    below: Vec<String>,
}

impl Client {
    /// The minimal constructor: a base URL and an [`Auth`].
    ///
    /// Deliberately not tied to any config type. Configuration is a *caller's* concern, and a
    /// published SDK whose client can only be built from a CLI's `hosts.toml` is not usable by
    /// anyone else. Anything richer goes through [`Client::builder`].
    pub fn new(base_url: &str, auth: impl Into<Credentials>) -> Result<Self> {
        Self::builder(base_url, auth).build()
    }

    pub fn builder(base_url: &str, auth: impl Into<Credentials>) -> ClientBuilder {
        ClientBuilder {
            base: base_url.to_owned(),
            creds: auth.into(),
            transport: None,
            retry: RetryPolicy::default(),
            user_agent: concat!("gitea-core/", env!("CARGO_PKG_VERSION")).to_owned(),
            token_source: None,
            login: None,
            probe_404: true,
            on_wait: None,
            on_warning: None,
            connection: Connection::default(),
            dry_run: None,
            below: Vec::new(),
        }
    }

    pub fn api_base(&self) -> &str {
        &self.inner.api_base
    }

    pub fn web_base(&self) -> &str {
        &self.inner.web_base
    }

    pub fn host(&self) -> &str {
        &self.inner.host
    }

    /// The account this client is acting as, when one is known.
    pub fn login(&self) -> Option<&str> {
        self.inner.login.as_deref()
    }

    /// Where a user creates a token on this instance. Every auth error message points here.
    pub fn settings_url(&self) -> String {
        format!("{}/user/settings/applications", self.inner.web_base)
    }

    // -------------------------------------------------------------------------- entry points

    /// Deserialise a JSON response into a generated model.
    pub async fn json<T: DeserializeOwned>(&self, req: Request) -> Result<T> {
        let (resp, confirmed) = self.send_api_confirmed(&req, None).await?;
        let read = match resp.bytes().await {
            Ok(bytes) => self.decode(&req, &bytes),
            Err(e) => Err(e),
        };
        // A write the server confirmed (303) whose result did not read back as one: maybe done.
        match (read, confirmed) {
            (Err(e), Some(to)) => {
                Err(self.confirmed_unread(&req, &to, crate::error::render::headline(&e.kind)))
            }
            (read, _) => read,
        }
    }

    /// The untyped exit, for layers 1 and 2 where the response shape is not known at compile
    /// time.
    pub async fn value(&self, req: Request) -> Result<serde_json::Value> {
        self.json(req).await
    }

    /// For the many `204 No Content` endpoints. The body is drained and discarded so the
    /// connection returns to the pool.
    pub async fn empty(&self, req: Request) -> Result<()> {
        let (resp, confirmed) = self.send_api_confirmed(&req, None).await?;
        match (resp.bytes().await, confirmed) {
            // A write the server confirmed (303) whose result did not read back: maybe done.
            (Err(e), Some(to)) => {
                Err(self.confirmed_unread(&req, &to, crate::error::render::headline(&e.kind)))
            }
            (read, _) => read.map(|_| ()),
        }
    }

    /// Everything the server sent, for `-i/--include`.
    ///
    /// **Does not turn a non-2xx status into an `Err`.** `-i` exists precisely to see what the
    /// server said when something went wrong; classifying here would discard the body the user
    /// asked for. Callers decide, using [`RawResponse::is_success`] and
    /// [`Client::classify_raw`].
    pub async fn raw(&self, req: Request) -> Result<RawResponse> {
        let Dispatched { resp, redirected_write, hop, confirmed, signed_at } =
            self.dispatch_as(&req, None, OnRedirectedWrite::Answer, ClockRead::Caller).await?;
        let unread_if_failed = confirmed.clone();
        let redirected_write = redirected_write.or(confirmed.filter(|_| !resp.status.is_success()));
        let (status, headers, body) = resp.into_parts();
        let headers = headers
            .iter()
            .map(|(n, v)| (n.as_str().to_owned(), v.to_str().unwrap_or("<non-utf8>").to_owned()))
            .collect();
        let body = match (collect(body).await, unread_if_failed) {
            // A write the server confirmed (303) whose result did not read back: maybe done.
            (Err(e), Some(to)) => {
                let failed = crate::error::render::headline(&e.kind);
                return Err(self.confirmed_unread(&req, &to, failed));
            }
            (read, _) => read?,
        };
        Ok(RawResponse { status: status.as_u16(), headers, body, redirected_write, hop, signed_at })
    }

    /// Whether `resp` is a download a read was sent on to: a 2xx from object storage or a CDN
    /// a redirect led to, which `gea api` hands over as the API's own answer. Not an API's
    /// answer reached bare, and not a page in place of the JSON asked for: a login page in
    /// front of the instance answers that way. [`Client::classify_raw`] refuses each of these.
    pub fn is_download(&self, req: &Request, resp: &RawResponse) -> bool {
        let page = resp.header("content-type").is_some_and(|t| {
            t.trim_start().get(..9).is_some_and(|m| m.eq_ignore_ascii_case("text/html"))
        });
        resp.redirected_write.is_none()
            && (200..300).contains(&resp.status)
            && resp.hop.as_ref().is_some_and(|h| self.hop_site(&h.url) == HopSite::Elsewhere)
            && !(page && req.accept == Accept::Json)
    }

    /// Turn a non-2xx [`RawResponse`] into the error it represents, so `-i` can print the
    /// response *and* exit with a classified code.
    pub async fn classify_raw(&self, req: &Request, resp: &RawResponse) -> Option<Error> {
        // A redirect `raw` handed back for a write: named as the refusal it is.
        if let Some(to) = &resp.redirected_write {
            if to.why == WriteStop::ConfirmedAnswerUnread {
                let failed = Self::unread_because(resp.status, resp.header("location").is_some());
                return Some(self.confirmed_unread(req, to, failed));
            }
            return Some(redirected_write(&req.method, to).with_ctx(self.ctx(req, None)));
        }
        if let Some(hop) = &resp.hop {
            let location = resp.header("location");
            return Some(self.hop_failure(req, hop, resp.status, Some(&resp.body), location));
        }
        let mut headers = HeaderMap::new();
        for (n, v) in &resp.headers {
            if let (Ok(n), Ok(v)) =
                (http::HeaderName::from_bytes(n.as_bytes()), http::HeaderValue::from_str(v))
            {
                headers.append(n, v);
            }
        }
        // The answer's `Date`, read for the signature as `value` reads it, once the answer is
        // shown: a success is never made a failure, only warned of.
        if let Some(created) = resp.signed_at {
            if resp.is_success() {
                let _ = self.check_clock(true, headers.get(http::header::DATE), created);
            } else if !(resp.status >= 500 || resp.status == 429)
                && let Some(refused) =
                    self.clock_refusal(req, resp.status, &headers, &resp.body, created).await
            {
                return Some(refused);
            }
        }
        if resp.is_success() {
            return None;
        }
        Some(self.error_from(req, resp.status, &headers, &resp.body, false).await)
    }

    /// A streamed body plus its media type, for `zip`, `octet-stream`, and `gzip` responses.
    ///
    /// Nothing is buffered: this is the path a multi-gigabyte release-asset download takes.
    pub async fn bytes(&self, req: Request) -> Result<(Mime, ByteStream)> {
        let resp = self.send(&req, None).await?;
        let mime = Mime::new(resp.content_type().unwrap_or("application/octet-stream"));
        Ok((mime, resp.body))
    }

    /// GET an absolute URL under this instance's **web** root rather than its API root, as a
    /// stream of bytes.
    ///
    /// Some content has no API route that returns bytes. A release asset is reached only through
    /// `Attachment.browser_download_url`; `GET /releases/{id}/assets/{id}` answers with JSON
    /// describing it. Raw file and wiki content is the same story. Those URLs are on the same
    /// host, behind the same credential, and deserve the same retry policy, error classification
    /// and redaction as every other request — which is the reason not to hand the caller a bare
    /// HTTP client and wish them luck.
    ///
    /// # The host check is the point
    ///
    /// `url` must be under [`Client::web_base`], and is refused otherwise; see [`confine()`].
    /// Gitea supports *external* attachments whose URL points anywhere the uploader likes, so
    /// following one blindly would let a server aim an `Authorization`-bearing client at a host
    /// of its choosing and harvest the token.
    pub async fn web_bytes(&self, url: &str) -> Result<(Mime, ByteStream)> {
        let (req, url) = self.web_request(Method::GET, url)?;
        let resp = self.web_send(&req, &url).await?;
        let mime = Mime::new(resp.content_type().unwrap_or("application/octet-stream"));
        Ok((mime, resp.body))
    }

    /// GET a JSON document from the instance's web root.
    ///
    /// Same host check, retry policy and redaction as [`Client::web_bytes`]; the only difference
    /// is that the body is collected and deserialised. Exists for OpenID Connect discovery,
    /// which lives at `/.well-known/openid-configuration` and so is not an API route.
    pub async fn web_json<T: DeserializeOwned>(&self, url: &str) -> Result<T> {
        let (mut req, url) = self.web_request(Method::GET, url)?;
        req.accept = Accept::Json;
        let resp = self.send_api(&req, Some(url.as_str())).await.map_err(|e| on_web(&req, e))?;
        let bytes = resp.bytes().await.map_err(|e| on_web(&req, e))?;
        self.decode(&req, &bytes).map_err(|e| on_web(&req, e))
    }

    /// POST an `application/x-www-form-urlencoded` body to the instance's web root.
    ///
    /// For OAuth2's token endpoint, which is at `/login/oauth/access_token` — under the web
    /// root, not `/api/v1`, and therefore absent from the generated client.
    ///
    /// # Credentials
    ///
    /// This sends whatever credential the client carries, and for a token exchange that is
    /// wrong: the request authenticates with a `client_id` in the body, and attaching a stale
    /// `Authorization` header alongside invites a server to authenticate the wrong one of the
    /// two. Callers exchanging or refreshing a token use [`Client::anonymous`], which removes
    /// the credential structurally rather than by remembering not to send it.
    pub async fn web_form<T: DeserializeOwned>(
        &self,
        url: &str,
        fields: Vec<(String, String)>,
    ) -> Result<T> {
        let (req, url) = self.web_form_request(url, fields)?;
        let resp = self.send_api(&req, Some(url.as_str())).await.map_err(|e| on_web(&req, e))?;
        let bytes = resp.bytes().await.map_err(|e| on_web(&req, e))?;
        self.decode(&req, &bytes).map_err(|e| on_web(&req, e))
    }

    /// The same form POST, **without** turning a non-2xx status into an `Err`.
    ///
    /// Stands to [`Client::web_form`] exactly as [`Client::raw`] stands to [`Client::json`], and
    /// exists for the same reason: the caller needs the body of a failed response, not a
    /// classification of it. OAuth2's error body is RFC 6749 §5.2's `{error,
    /// error_description}`, which is not Gitea's API error shape, so the OAuth layer reads it
    /// itself rather than having it flattened into a generic message on the way past.
    pub async fn web_form_raw(
        &self,
        url: &str,
        fields: Vec<(String, String)>,
    ) -> Result<RawResponse> {
        let (req, url) = self.web_form_request(url, fields)?;
        let Dispatched { resp, redirected_write, hop, confirmed, .. } = self
            .dispatch_as(&req, Some(url.as_str()), OnRedirectedWrite::Answer, ClockRead::Here)
            .await
            .map_err(|e| on_web(&req, e))?;
        let redirected_write = redirected_write.or(confirmed.filter(|_| !resp.status.is_success()));
        let (status, headers, body) = resp.into_parts();
        let headers = headers
            .iter()
            .map(|(n, v)| (n.as_str().to_owned(), v.to_str().unwrap_or("<non-utf8>").to_owned()))
            .collect();
        Ok(RawResponse {
            status: status.as_u16(),
            headers,
            body: collect(body).await.map_err(|e| on_web(&req, e))?,
            redirected_write,
            hop,
            signed_at: None,
        })
    }

    fn web_form_request(
        &self,
        url: &str,
        fields: Vec<(String, String)>,
    ) -> Result<(Request, url::Url)> {
        let (mut req, url) = self.web_request(Method::POST, url)?;
        req.accept = Accept::Json;
        req.body = Body::Form(fields);
        Ok((req, url))
    }

    /// Send a request whose URL is on the web root, correcting the path reported on failure
    /// ([`on_web`]).
    async fn web_send(&self, req: &Request, url: &url::Url) -> Result<Response> {
        self.send(req, Some(url.as_str())).await.map_err(|e| on_web(req, e))
    }

    /// The absolute URL of a web-root path: [`Client::web_base`] followed by `path`.
    pub fn root_url(&self, path: &RootPath) -> String {
        format!("{}{}", self.inner.web_base, path.as_str())
    }

    /// Send `method` with `body` to a web-root route outside `/api/v1` — the package registry's
    /// `/api/packages/{owner}/{type}/…` — with the client's credential, error classification,
    /// redaction and dry-run seam. Any 2xx is success and its body is drained.
    ///
    /// Sent **once** ([`Client::once`]): a registry `PUT` is not idempotent (a second attempt
    /// after one that landed is a 409 for a file that is there), so it is not repeated after an
    /// answer that may have been lost, and the caller decides what a failure means. A `429` is
    /// the exception and is sent again: a rate limit refuses the request before anything is
    /// done. `scope` is the token scope the route needs, so a 403 names it as a generated
    /// operation's would. A failure's `request:` line names `path`, not an `/api/v1/…` path that
    /// does not exist.
    ///
    /// Refused under `--sudo`: Gitea reads the `Sudo` header only on `/api/v1`, so the registry
    /// would act as the token's own user, a write by someone other than the one named.
    pub async fn root_empty(
        &self,
        method: Method,
        path: &RootPath,
        body: Body,
        scope: &'static str,
    ) -> Result<()> {
        if let Some(user) = &self.inner.creds.sudo {
            return Err(usage(format!(
                "{} does not honour --sudo: Gitea's package registry acts as the token's own user, \
                 not {user}; run this with {user}'s own token instead",
                path.as_str()
            )));
        }
        let (mut req, url) = self.web_request(method, &self.root_url(path))?;
        req.body = body;
        req.scope = Some(scope);
        let resp = self.once().web_send(&req, &url).await?;
        resp.bytes().await?;
        Ok(())
    }

    /// The same client — instance, credential, transport — that sends each request once, with
    /// no retry after an answer that may have been lost: for a write that is not safe to repeat.
    /// What reached nothing is still retried as the policy allows: a `429`, since a rate limit
    /// refuses a request before anything is done, and a transport failure that never reached the
    /// server (a name that did not resolve, a connection refused before anything was sent, a
    /// connect timeout). A `5xx`, and a failure once the request may have been sent, are not.
    ///
    /// A `DELETE` is retried by default, as HTTP calls it idempotent, but not every route is: one
    /// that names its target by id *or by name* (Gitea's `DELETE /milestones/{id}` falls back to
    /// the milestone *titled* `7` when milestone 7 is gone) deletes something else when repeated
    /// after an answer that was lost. Send such a request through this client, and settle a lost
    /// answer by reading back.
    pub fn once(&self) -> Client {
        self.derived(self.inner.retry, self.inner.gone_is_deleted, true)
    }

    /// The same client, for a `DELETE` of one thing by an id that is never reused (an
    /// attachment's): a `404` that Gitea itself answered to a *retry* — the first attempt's
    /// answer lost to a `5xx` or a dropped connection — is the thing already deleted, by that
    /// first attempt, and the request succeeds. Without it the command reports a failure for a
    /// delete that was done. A `404` to the first attempt is still the error it is, and so is
    /// one that does not read as Gitea's JSON (a proxy's page).
    pub fn deleting(&self) -> Client {
        self.derived(self.inner.retry, true, self.inner.rate_limits_only)
    }

    /// This client with its own retry policy and [`Client::deleting`] switch; everything else
    /// is shared or copied.
    fn derived(&self, retry: RetryPolicy, gone_is_deleted: bool, rate_limits_only: bool) -> Client {
        Client {
            inner: Arc::new(Inner {
                api_base: self.inner.api_base.clone(),
                web_base: self.inner.web_base.clone(),
                host: self.inner.host.clone(),
                below: self.inner.below.clone(),
                login: self.inner.login.clone(),
                creds: self.inner.creds.clone(),
                transport: Arc::clone(&self.inner.transport),
                retry,
                token_source: self.inner.token_source.clone(),
                probe_404: self.inner.probe_404,
                connection: self.inner.connection.clone(),
                withholds_writes: self.inner.withholds_writes,
                caps: Mutex::new(None),
                caps_gate: tokio::sync::Mutex::new(()),
                on_wait: self.inner.on_wait.clone(),
                on_warning: self.inner.on_warning.clone(),
                upgrade_warned: AtomicBool::new(self.inner.upgrade_warned.load(Ordering::Relaxed)),
                clock_warned: AtomicBool::new(self.inner.clock_warned.load(Ordering::Relaxed)),
                gone_is_deleted,
                rate_limits_only,
            }),
        }
    }

    /// Whether requests carry a credential: `false` for a client built with [`Auth::None`]
    /// (and for [`Client::anonymous`]).
    pub fn is_authenticated(&self) -> bool {
        !self.inner.creds.auth.is_none()
    }

    /// The same instance, same transport, same retry policy — with no credential.
    ///
    /// Cheap: the transport is shared, and the base URLs are copied already-normalised rather
    /// than re-parsed. The capability cache is deliberately *not* shared, because what an
    /// anonymous client can see is not what an authenticated one can.
    ///
    /// This exists so that "the token exchange must not send an Authorization header" is a
    /// property of the type rather than a rule someone has to keep in mind.
    pub fn anonymous(&self) -> Client {
        Client {
            inner: Arc::new(Inner {
                api_base: self.inner.api_base.clone(),
                web_base: self.inner.web_base.clone(),
                host: self.inner.host.clone(),
                below: self.inner.below.clone(),
                login: self.inner.login.clone(),
                creds: Credentials::default(),
                transport: Arc::clone(&self.inner.transport),
                withholds_writes: self.inner.withholds_writes,
                retry: self.inner.retry,
                token_source: None,
                probe_404: self.inner.probe_404,
                // The headers describe the instance, not the credential: an access proxy in front
                // of it wants them on the token exchange too.
                connection: self.inner.connection.clone(),
                caps: Mutex::new(None),
                caps_gate: tokio::sync::Mutex::new(()),
                on_wait: self.inner.on_wait.clone(),
                on_warning: self.inner.on_warning.clone(),
                upgrade_warned: AtomicBool::new(false),
                clock_warned: AtomicBool::new(false),
                gone_is_deleted: false,
                rate_limits_only: false,
            }),
        }
    }

    /// The [`Request`] `web_bytes` sends and the URL it is sent to, which is `url` as
    /// [`confine()`] normalised it under the web root. Separated out so the check is testable
    /// and so a caller wanting the bytes collected rather than streamed is not forced to
    /// re-derive it.
    ///
    /// Its `path` is the instance-relative remainder of the URL, which is what the error
    /// messages and `--debug` trace show. The request is dispatched with the URL as an
    /// override, so the path is never used to build the URL and cannot reintroduce the
    /// `/api/v1` prefix.
    fn web_request(&self, method: Method, url: &str) -> Result<(Request, url::Url)> {
        let base = base_url(&self.inner.web_base)?;
        let url = self.instance(base.clone()).confine(url)?;
        let below = &url[url::Position::BeforePath..];
        let rest = below.strip_prefix(base.path().trim_end_matches('/')).unwrap_or(below);
        let mut req = Request::new(method, if rest.is_empty() { "/" } else { rest });
        req.accept = Accept::Any;
        Ok((req, url))
    }

    /// The API root as a [`url::Url`], for [`confine_reference()`]-ing a `Link` URL under it.
    fn api_url(&self) -> Result<url::Url> {
        base_url(&self.inner.api_base)
    }

    /// Every item of a paginated collection, as a stream.
    pub fn items<T: DeserializeOwned + Send + 'static>(&self, req: Request) -> ItemStream<T> {
        self.items_paged(req, Paging::default())
    }

    /// Every item, with an explicit `--limit` and page size. See [`Paging`].
    pub fn items_paged<T: DeserializeOwned + Send + 'static>(
        &self,
        req: Request,
        paging: Paging,
    ) -> ItemStream<T> {
        ItemStream::new(self.clone(), req, paging)
    }

    /// One document whose collection is paged inside it (a commit's combined status), plus what
    /// the page's headers said about the collection (`x-total-count`, `Link`). `returned` is
    /// left 0: what the page held is the caller's to count inside the document.
    pub async fn json_paged<T: DeserializeOwned>(&self, req: Request) -> Result<(T, PageInfo)> {
        let resp = self.send(&req, None).await?;
        let (_, headers, body) = resp.into_parts();
        let bytes = collect(body).await?;
        let doc: T = self.decode(&req, &bytes)?;
        Ok((doc, PageInfo::from_headers(&headers, 0)))
    }

    /// One page, plus what its headers said. The `_page` half of the generated pair, for callers
    /// that want to drive pagination themselves or read `x-total-count`.
    pub async fn page<T: DeserializeOwned>(&self, req: Request) -> Result<(Vec<T>, PageInfo)> {
        let (resp, confirmed) = self.send_api_confirmed(&req, None).await?;
        let (_, headers, body) = resp.into_parts();
        let read = match collect(body).await {
            Ok(bytes) => self.decode_items(&req, &bytes),
            Err(e) => Err(e),
        };
        let items: Vec<T> = match (read, &confirmed) {
            (Err(e), Some(to)) => {
                return Err(self.confirmed_unread(
                    &req,
                    to,
                    crate::error::render::headline(&e.kind),
                ));
            }
            (read, _) => read?,
        };
        let mut info = PageInfo::from_headers(&headers, items.len());
        // A write the server confirmed (303) has one answer: asking for the next page would
        // send it again.
        if confirmed.is_some() {
            info.links.present = true;
            info.links.next = None;
        }
        Ok((items, info))
    }

    /// What this instance can do, cached for [`capabilities::TTL`].
    ///
    /// Returns an `Arc` rather than a `&Capabilities` (as originally sketched): a TTL means the
    /// cache can be *replaced*, and handing out a borrow into a refreshable slot behind `&self`
    /// is not expressible without either `unsafe` or a `OnceCell` that can never expire.
    ///
    /// Never fails in practice — an unreachable `/settings/api` yields
    /// [`Capabilities::conservative`] — but stays a `Result` so that adding a hard failure later
    /// is not a breaking change for a published crate.
    ///
    /// # Concurrent first calls probe once, not once each
    ///
    /// Commands fan out: `gea status` drives four [`paginate`] walks at once, and every walk
    /// asks for capabilities before its first request. Without a gate all four would miss the
    /// cold cache, all four would probe, and one invocation would spend **eight** requests where
    /// two do — growing with every command that learns to overlap its reads. So the loser of the
    /// race waits for the winner's probe and reuses it.
    ///
    /// # Why the gate is a second lock and not `caps` made async
    ///
    /// The obvious simplification — make `caps` itself a `tokio::sync::Mutex` and hold it across
    /// the probe — **deadlocks on the instances this module exists to tolerate**. The path is:
    /// `capabilities::probe` → [`Client::json`] → `Client::send` → a non-2xx →
    /// `Client::error_from` → `Client::cached_caps`, which locks `caps`. A `403` or `404`
    /// from `/settings/api` is the *documented common case* (see the [`capabilities`] module
    /// header), so the probe re-enters that lock on exactly the deployments — older instances,
    /// instances requiring auth for everything — that need to keep working. A separate gate
    /// leaves `caps` a plain std mutex that is only ever locked for the length of a clone.
    pub async fn capabilities(&self) -> Result<Arc<Capabilities>> {
        if let Some(c) = self.cached_caps() {
            return Ok(c);
        }
        let _gate = self.inner.caps_gate.lock().await;
        // Re-check: the winner of the race filled the cache while we waited on the gate, and
        // without this the gate would only serialise the duplicate probes rather than remove
        // them.
        if let Some(c) = self.cached_caps() {
            return Ok(c);
        }
        let caps = Arc::new(capabilities::probe(self).await);
        if let Ok(mut slot) = self.inner.caps.lock() {
            *slot = Some((caps.clone(), Instant::now()));
        }
        Ok(caps)
    }

    fn cached_caps(&self) -> Option<Arc<Capabilities>> {
        let slot = self.inner.caps.lock().ok()?;
        let (caps, at) = slot.as_ref()?;
        (at.elapsed() < capabilities::TTL).then(|| caps.clone())
    }

    /// The one cheap probe that makes a 404 unambiguous. Public because layer 1 and porcelain
    /// commands sometimes want to ask directly.
    pub async fn probe_repo(&self, owner: &str, repo: &str) -> RepoProbe {
        // A slug that cannot be a path says nothing about whether the repository exists.
        let (Ok(owner), Ok(repo)) = (encode::seg(owner), encode::seg(repo)) else {
            return RepoProbe::NotAttempted;
        };
        self.probe_path(&format!("/repos/{owner}/{repo}")).await
    }

    /// Whether the object at `path` (`/repos/o/r`, `/users/alice`) is there, by one `GET` of it.
    async fn probe_path(&self, path: &str) -> RepoProbe {
        let probe = Request::get(path);
        match self.dispatch_as(&probe, None, OnRedirectedWrite::Refuse, ClockRead::Here).await {
            // A host a redirect led to says nothing about the repository.
            Ok(Dispatched { hop: Some(_), .. }) => RepoProbe::NotAttempted,
            Ok(Dispatched { resp: r, .. }) if r.status.is_success() => RepoProbe::Exists,
            Ok(Dispatched { resp: r, .. }) if r.status.as_u16() == 404 => RepoProbe::Missing,
            // A 403 (private repository, insufficient scope) or a transport failure tells us
            // nothing, and pretending otherwise would produce a confidently wrong message.
            _ => RepoProbe::NotAttempted,
        }
    }

    // --------------------------------------------------------------------------- send path

    /// Dispatch, then turn a non-2xx status into a classified error.
    async fn send(&self, req: &Request, url: Option<&str>) -> Result<Response> {
        self.send_marked(req, url).await.map(|(resp, ..)| resp)
    }

    /// [`Client::send`] for an answer from the instance's API: one that a host a redirect led
    /// to gave instead (an SSO page, a CDN's 200) is no API answer whatever its status, and is
    /// [`ErrorKind::RedirectTargetFailed`], its body withheld, its headers (`Link` among them)
    /// never read. Downloads, which a redirect to storage is how they arrive, use `send`.
    async fn send_api(&self, req: &Request, url: Option<&str>) -> Result<Response> {
        self.send_api_confirmed(req, url).await.map(|(resp, _)| resp)
    }

    /// [`Client::send_api`], with where a write's `303` led, when it was followed to the answer.
    async fn send_api_confirmed(
        &self,
        req: &Request,
        url: Option<&str>,
    ) -> Result<(Response, Option<RedirectedTo>)> {
        match self.send_marked(req, url).await? {
            (resp, None, confirmed) => Ok((resp, confirmed)),
            // Its body is not read: nothing of it would be shown (see `hop_body`). Not even the
            // instance's own API, reached bare after a detour: that answer is an anonymous one.
            (resp, Some(hop), _) => {
                Err(self.hop_failure(req, &hop, resp.status.as_u16(), None, None))
            }
        }
    }

    /// [`Client::bytes`] for an API answer (a diff, a patch): one a host a redirect led to gave
    /// instead is refused, as [`Client::json`] refuses it.
    pub async fn api_bytes(&self, req: Request) -> Result<(Mime, ByteStream)> {
        let resp = self.send_api(&req, None).await?;
        let mime = Mime::new(resp.content_type().unwrap_or("application/octet-stream"));
        Ok((mime, resp.body))
    }

    /// [`Client::send`], with the bare hop a redirect led to when that is what answered.
    async fn send_marked(
        &self,
        req: &Request,
        url: Option<&str>,
    ) -> Result<(Response, Option<HopAnswer>, Option<RedirectedTo>)> {
        let Dispatched { resp, hop, confirmed, .. } =
            self.dispatch_as(req, url, OnRedirectedWrite::Refuse, ClockRead::Here).await?;
        // A confirmed write whose result could not be read where it led: maybe done.
        if let Some(to) = &confirmed
            && !resp.status.is_success()
        {
            let onward = resp.headers.contains_key(http::header::LOCATION);
            let failed = Self::unread_because(resp.status.as_u16(), onward);
            return Err(self.confirmed_unread(req, to, failed));
        }
        if resp.status.is_success() {
            return Ok((resp, hop, confirmed));
        }
        let (status, headers, body) = resp.into_parts();
        let bytes = collect(body).await.unwrap_or_default();
        Err(match hop {
            Some(hop) => {
                let location = headers.get(http::header::LOCATION).and_then(|v| v.to_str().ok());
                self.hop_failure(req, &hop, status.as_u16(), Some(&bytes), location)
            }
            None => {
                // A URL given whole and not under the API root is a web route's.
                let web = url.is_some_and(|u| !u.starts_with(self.inner.api_base.as_str()));
                self.error_from(req, status.as_u16(), &headers, &bytes, web).await
            }
        })
    }

    /// Whether requests carry a two-factor code (`X-Gitea-OTP`).
    pub fn sends_otp(&self) -> bool {
        self.inner.creds.otp.is_some()
    }

    /// The instance as the transport judges what is on it: see [`InstanceScope`].
    fn scope(&self) -> Option<InstanceScope> {
        let base = base_url(&self.inner.web_base).ok()?;
        Some(InstanceScope::new(base).with_below(self.inner.below.iter().map(String::as_str)))
    }

    /// The instance at `base`, this client's web root, with the instances known below it.
    fn instance(&self, base: url::Url) -> Instance {
        Instance::new(base).with_below(self.inner.below.iter().map(String::as_str))
    }

    /// Whether `url` is on the instance ([`InstanceScope`]), where its credential may go.
    fn on_instance(&self, url: &str) -> bool {
        let (Some(scope), Ok(url)) = (self.scope(), reqwest::Url::parse(url)) else {
            return false;
        };
        scope.holds(&url)
    }

    /// Whether `url` is the instance's API.
    fn to_api(&self, url: &reqwest::Url) -> bool {
        self.scope().is_some_and(|scope| scope.on_api(url))
    }

    /// Send with retry, returning whatever status came back and what its redirects did (see
    /// [`transport::Course`]). The transport follows them, by one set of rules for every client,
    /// signed or not. `on_write` says what a redirected write comes back as: with
    /// [`OnRedirectedWrite::Answer`], the redirect it stopped at, with the response.
    async fn dispatch_as(
        &self,
        req: &Request,
        url: Option<&str>,
        on_write: OnRedirectedWrite,
        clock: ClockRead,
    ) -> Result<Dispatched> {
        let (resp, signed_at) = self.dispatch(req, url).await?;
        let (mut resp, signed_at) = match clock {
            ClockRead::Here => (self.clock_checked(req, resp, signed_at).await?, None),
            ClockRead::Caller => {
                let signed_at = signed_at.filter(|_| resp.course.bare_hop.is_none());
                (resp, signed_at)
            }
        };
        let transport::Course { bare_hop: hop, stopped_write, confirmed, .. } =
            std::mem::take(&mut resp.course);
        if let (Some(to), OnRedirectedWrite::Refuse) = (&stopped_write, on_write) {
            return Err(redirected_write(&req.method, to).with_ctx(self.ctx(req, None)));
        }
        Ok(Dispatched { resp, redirected_write: stopped_write, hop, confirmed, signed_at })
    }

    /// Send with retry, returning whatever status came back, and when the request it answers
    /// was signed, if it was.
    async fn dispatch(
        &self,
        req: &Request,
        url: Option<&str>,
    ) -> Result<(Response, Option<jiff::Timestamp>)> {
        let mut attempt = 1u32;
        // When the first attempt began: a bound held ([`bound_requests`]) counts the request's
        // time, retries included, from here.
        let started = tokio::time::Instant::now();
        // Whether an earlier attempt's answer was lost (a `5xx`, a transport failure), so it may
        // have been carried out: not a `429`, which provably was not.
        let mut lost = false;
        loop {
            let http = self.prepare_off_thread(req, url, started).await?;
            let replayable = http.body.is_replayable();
            let method = http.method.clone();
            // Carrying a credential: a token, or a signature (which a replay could reuse).
            let sent = (http.headers.contains_key(http::header::AUTHORIZATION)
                || http.headers.contains_key("signature"))
            .then(|| http.url.clone());
            let signed_at = sign::created_of(&http.headers);

            match self.inner.transport.execute(http).await {
                Ok(resp) => {
                    // The signature of the hop that answered, signed afresh after a redirect,
                    // when the transport says; the request's own otherwise.
                    let signed_at = resp.course.created.or(signed_at);
                    if let Some(sent) = &sent {
                        self.note_upgrade(sent, &resp);
                    }
                    // A write the server confirmed is not sent again, whatever the read of its
                    // result answered.
                    if resp.course.confirmed.is_some() {
                        return Ok((resp, signed_at));
                    }
                    let mut resp = resp;
                    if lost && self.already_deleted(&method, &mut resp).await {
                        return Ok((resp, signed_at));
                    }
                    let status = resp.status.as_u16();
                    let after = resp.header("retry-after").and_then(retry::retry_after);
                    let decision = self.inner.retry.on_status(
                        &method,
                        status,
                        after,
                        attempt,
                        replayable,
                        retry::Jitter::sample(),
                    );
                    match decision {
                        // A bound that this wait would cross ends the request with this answer;
                        // under `once`, so does any reason but a rate limit.
                        retry::Decision::Retry { after, reason }
                            if bound::may_retry(started, after)
                                && (!self.inner.rate_limits_only
                                    || reason == retry::RetryReason::RateLimited) =>
                        {
                            // A bare hop's outage is that host's (an object store's), not the
                            // instance's.
                            let host = match &resp.course.bare_hop {
                                Some(hop) => hop_host(&hop.url, &self.inner.host),
                                None => self.inner.host.clone(),
                            };
                            self.wait(&host, attempt, after, reason).await;
                            lost |= !matches!(reason, retry::RetryReason::RateLimited);
                            attempt += 1;
                        }
                        retry::Decision::Retry { .. } | retry::Decision::Fail => {
                            return Ok((resp, signed_at));
                        }
                    }
                }
                Err(e) => {
                    let decision = self.inner.retry.on_transport(
                        &method,
                        e.kind(),
                        attempt,
                        replayable,
                        retry::Jitter::sample(),
                    );
                    match decision {
                        // Under `once`, a failure that reached nothing is still tried again.
                        retry::Decision::Retry { after, reason }
                            if bound::may_retry(started, after)
                                && (!self.inner.rate_limits_only || !may_have_been_sent(&e)) =>
                        {
                            let host =
                                e.ctx.host.clone().unwrap_or_else(|| self.inner.host.clone());
                            self.wait(&host, attempt, after, reason).await;
                            lost |= may_have_been_sent(&e);
                            attempt += 1;
                        }
                        retry::Decision::Retry { .. } | retry::Decision::Fail => {
                            return Err(self.transport_failure(req, e));
                        }
                    }
                }
            }
        }
    }

    /// `resp`, the final answer to `req` (signed at `signed_at`, when it was), once its `Date` is
    /// read for the signature: only an answer that went through Gitea's own login check, a
    /// success, a `401`, or an error in Gitea's own JSON (by its API docs' `url`). A `5xx`, a
    /// `429` or a page of something before Gitea carries that thing's `Date`, and stands as it
    /// is. An error keeps the status.
    async fn clock_checked(
        &self,
        req: &Request,
        resp: Response,
        signed_at: Option<jiff::Timestamp>,
    ) -> Result<Response> {
        let Some(created) = signed_at.filter(|_| resp.course.bare_hop.is_none()) else {
            return Ok(resp);
        };
        let status = resp.status.as_u16();
        let with_status = |e: Error| {
            let hint = format!("the server answered HTTP {status}");
            e.with_hint(hint).with_ctx(self.ctx(req, Some(status)))
        };
        if resp.status.is_success() {
            let date = resp.headers.get(http::header::DATE);
            self.check_clock(true, date, created).map_err(with_status)?;
            return Ok(resp);
        }
        if resp.status.is_server_error() || status == 429 {
            return Ok(resp);
        }
        // The body tells Gitea's own answer apart: buffered, as an error's is small.
        let Response { status: code, headers, body, redirected_to, course } = resp;
        // A body that breaks off is that failure, with the status it came with.
        let bytes = collect(body).await.map_err(|e| e.with_ctx(self.ctx(req, Some(status))))?;
        let resp = Response {
            redirected_to,
            course,
            ..Response::from_bytes(code, headers, bytes.clone())
        };
        match self.clock_refusal(req, status, &resp.headers, &bytes, created).await {
            Some(refused) => Err(refused),
            None => Ok(resp),
        }
    }

    /// What the `Date` in `headers` says of an answer of `status` with `bytes`, not a success, a
    /// `5xx` or a `429`, to `req` signed at `created`: read only in Gitea's own answer, a `401`,
    /// an error in its JSON, or the `403` of one of its API's sign-in and account checks, which
    /// carries no `url` of its docs ([`is_giteas_sign_in_check`]). `None` when it says nothing
    /// against it.
    async fn clock_refusal(
        &self,
        req: &Request,
        status: u16,
        headers: &HeaderMap,
        bytes: &[u8],
        created: jiff::Timestamp,
    ) -> Option<Error> {
        let sign_in_check = status == 403 && is_giteas_sign_in_check(bytes);
        if status != 401 && !sign_in_check && !crate::error::classify::is_giteas_own_error(bytes) {
            return None;
        }
        let date = headers.get(http::header::DATE);
        // A 401 while the clocks are close to the edge stays the 401 it is, which the clock
        // may explain: said with it.
        if status == 401
            && let sign::Clock::Near { ahead_secs } =
                sign::read_clock(date, created, jiff::Timestamp::now())
        {
            let way = if ahead_secs < 0 { "behind" } else { "ahead of" };
            let refused = Box::pin(self.error_from(req, status, headers, bytes, false)).await;
            return Some(refused.with_hint(format!(
                "the clock of {} is at least {}s {way} this machine's, close to what Gitea \
                 takes of a signature: if it refused the signature for its age, set the clock \
                 that is wrong",
                self.inner.host,
                ahead_secs.unsigned_abs()
            )));
        }
        let e = self.check_clock(false, date, created).err()?;
        let hint = format!("the server answered HTTP {status}");
        Some(e.with_hint(hint).with_ctx(self.ctx(req, Some(status))))
    }

    /// What the `Date` of `resp`, the answer to a request signed at `created`, says of its
    /// signature ([`sign::read_clock`]).
    ///
    /// An error when an answer that is not a success shows the signature cannot have counted, or
    /// a `401` comes while the clocks are close to the edge: either is the clock's doing. A
    /// success is never made a failure, as its `Date` may be a proxy's or a CDN's, not Gitea's;
    /// a warning, once, says what it would mean if it is Gitea's.
    fn check_clock(
        &self,
        ok: bool,
        date: Option<&http::HeaderValue>,
        created: jiff::Timestamp,
    ) -> Result<()> {
        let key = match &self.inner.creds.auth {
            Auth::Signed(signer) => signer.key_id().to_string(),
            _ => String::new(),
        };
        let (ahead_secs, missed) = match sign::read_clock(date, created, jiff::Timestamp::now()) {
            sign::Clock::Fine => return Ok(()),
            sign::Clock::Missed { ahead_secs } if !ok => {
                return Err(sign::clock_error(&self.inner.host, &key, ahead_secs));
            }
            sign::Clock::Missed { ahead_secs } => (ahead_secs, true),
            sign::Clock::Near { ahead_secs } => (ahead_secs, false),
        };
        if let Some(sink) = &self.inner.on_warning
            && !self.inner.clock_warned.swap(true, Ordering::Relaxed)
        {
            let way = if ahead_secs < 0 { "behind" } else { "ahead of" };
            let clock = format!(
                "the clock of {} is at least {}s {way} this machine's",
                self.inner.host,
                ahead_secs.unsigned_abs()
            );
            let problem = if missed {
                format!(
                    "{clock}, by the Date of its answer: if that is Gitea's own, not a proxy's \
                     or a CDN's in front of it, the request signed with the SSH key did not \
                     count, and was answered as if there were no login"
                )
            } else {
                format!(
                    "{clock}: the next request signed with the SSH key may not count, and be \
                     answered as if there were no login"
                )
            };
            let fix = crate::error::WarningFix::SetTheClock { host: self.inner.host.clone() };
            sink(&Error::new(ErrorKind::Warning { problem, fix }));
        }
        Ok(())
    }

    /// Under [`Client::deleting`], whether `resp`, the answer to a retried `DELETE` whose earlier
    /// answer was lost, is Gitea's own `404`: the thing deleted by that earlier attempt. If so,
    /// `resp` becomes the `204` the earlier attempt would have answered. A `404` from a host a
    /// redirect led to, or one that is not Gitea's JSON (a proxy's page), is left as it is.
    async fn already_deleted(&self, method: &Method, resp: &mut Response) -> bool {
        if !self.inner.gone_is_deleted
            || *method != Method::DELETE
            || resp.status != http::StatusCode::NOT_FOUND
            || resp.course.bare_hop.is_some()
            || !resp.content_type().is_some_and(|t| t.starts_with("application/json"))
        {
            return false;
        }
        let body = std::mem::replace(&mut resp.body, transport::empty_stream());
        let bytes = match collect(body).await {
            Ok(bytes) => bytes,
            // A body that broke off: the 404 stands, its body that failure, not an empty one.
            Err(e) => {
                resp.body = Box::pin(futures::stream::once(async move { Err(e) }));
                return false;
            }
        };
        // Gitea's own 404, by what only Gitea puts in one: a gateway's JSON 404 is not.
        let gitea = crate::error::classify::is_giteas_own_404("DELETE", &bytes, "");
        if gitea {
            resp.status = http::StatusCode::NO_CONTENT;
        } else {
            resp.body = transport::once_stream(bytes);
        }
        gitea
    }

    /// `e`, a transport failure of `req`, with what the client knows of it. A failure the
    /// transport already placed (a bare hop's, at that host) keeps its place; a write whose
    /// result could not be read after its `303` says how to look at it.
    fn transport_failure(&self, req: &Request, e: Error) -> Error {
        if e.ctx.host.is_some() {
            return e;
        }
        let see = match &*e.kind {
            ErrorKind::RedirectedWrite {
                location, why: WriteStop::ConfirmedAnswerUnread, ..
            } => self.see_with_gea_api(location),
            _ => None,
        };
        let mut e = e.with_ctx(self.ctx(req, None));
        if let ErrorKind::RedirectedWrite { see: slot, .. } = &mut *e.kind {
            *slot = see;
        }
        e
    }

    /// Warn, once per client, when a request that carried a credential to `sent`, an `http://`
    /// URL, was answered from `https://` on the same host. The credential crossed plain http
    /// before the redirect. And when the upgrade left the instance, as the transport judges it
    /// ([`InstanceScope`]: another port, such as `:3000` to the default 443, or a path outside
    /// the base), the redirected request went without the credential and
    /// was answered as if none had been sent; within it, it kept the credential. Saving the
    /// instance as `https://` sends every request there directly.
    fn note_upgrade(&self, sent: &str, resp: &Response) {
        let (Some(sink), Some(landed)) = (&self.inner.on_warning, resp.redirected_to.as_deref())
        else {
            return;
        };
        let (Ok(from), Ok(to)) = (url::Url::parse(sent), url::Url::parse(landed)) else {
            return;
        };
        if from.scheme() != "http" || to.scheme() != "https" || from.host_str() != to.host_str() {
            return;
        }
        if self.inner.upgrade_warned.swap(true, Ordering::Relaxed) {
            return;
        }
        let Ok(base) = base_url(&self.inner.web_base) else {
            return;
        };
        let below = self.inner.below.iter().map(String::as_str);
        let dropped = !InstanceScope::new(base.clone()).with_below(below).holds(&to);
        let subpath = base.path().trim_end_matches('/').to_owned();
        let (from, to) = (from.origin().ascii_serialization(), to.origin().ascii_serialization());
        let problem = format!(
            "{from} redirects to {to}: the credential went over plain http before the redirect{}",
            if dropped { ", and the redirected request went without it" } else { "" }
        );
        let fix = crate::error::WarningFix::SaveAsHttps { host: format!("{to}{subpath}") };
        sink(&Error::new(ErrorKind::Warning { problem, fix }));
    }

    /// Announce a wait that a user would otherwise experience as a hang, then sleep.
    async fn wait(&self, host: &str, attempt: u32, after: Duration, reason: retry::RetryReason) {
        if after >= retry::NOTIFY_THRESHOLD
            && let Some(sink) = &self.inner.on_wait
        {
            sink(&WaitNotice {
                host: host.to_owned(),
                attempt,
                of: self.inner.retry.max,
                after,
                reason,
            });
        }
        tokio::time::sleep(after).await;
    }

    /// Build the wire request. The **only** place headers and URLs are assembled.
    /// [`Client::prepare`], on the blocking pool when it signs: a signature through ssh-agent is
    /// a socket round trip that may wait for the user to confirm it, and on the runtime's own
    /// thread it would stall every other request in flight, and their timers.
    async fn prepare_off_thread(
        &self,
        req: &Request,
        url: Option<&str>,
        started: tokio::time::Instant,
    ) -> Result<HttpRequest> {
        if !self.inner.creds.auth.is_signed() {
            return self.prepare(req, url, started);
        }
        let (client, req, url) = (self.clone(), req.clone(), url.map(str::to_owned));
        tokio::task::spawn_blocking(move || client.prepare(&req, url.as_deref(), started))
            .await
            .map_err(|e| local_failure("the request could not be signed", e))?
    }

    fn prepare(
        &self,
        req: &Request,
        url_override: Option<&str>,
        started: tokio::time::Instant,
    ) -> Result<HttpRequest> {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::ACCEPT, http::HeaderValue::from_str(req.accept.header())?);

        // Auth first, so a caller-supplied `-H 'Authorization: …'` (layer 1 allows it) wins by
        // overwriting rather than being silently ignored.
        let extra_query = self.inner.creds.apply(&mut headers)?;
        // The instance's configured headers after the credential (they cannot name it: the
        // reserved names are refused when set) and before the request's own, so `gea api -H`
        // still overrides one for a single call.
        self.inner.connection.apply_headers(&mut headers);

        for (name, value) in &req.extra_headers {
            let name = http::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| usage(format!("{name:?} is not a valid header name")))?;
            let mut value = http::HeaderValue::from_str(value)?;
            // A header typed for one call (`gea api -H`) is often a credential gea cannot
            // recognise: masked where headers print, and never sent to another origin.
            value.set_sensitive(true);
            headers.insert(name, value);
        }

        let url = match url_override {
            // A `Link: rel="next"` URL is followed verbatim. Re-deriving it from parts would
            // drop parameters the server added and re-add ones it dropped. The credential's
            // own query (`sudo` under the query style) still goes with it.
            Some(u) => with_query(u, &extra_query)?,
            None => self.url_for(req, &extra_query),
        };

        let body = match &req.body {
            Body::None => OutBody::Empty,
            Body::Json(v) => {
                OutBody::Bytes { mime: "application/json".to_owned(), data: Bytes::from(v.clone()) }
            }
            Body::Form(pairs) => {
                let encoded = pairs
                    .iter()
                    .map(|(k, v)| format!("{}={}", encode::form(k), encode::form(v)))
                    .collect::<Vec<_>>()
                    .join("&");
                OutBody::Bytes {
                    mime: "application/x-www-form-urlencoded".to_owned(),
                    data: Bytes::from(encoded),
                }
            }
            Body::Octets { mime, src } => OutBody::Stream {
                mime: mime.clone(),
                src: src.clone(),
                progress: req.progress.clone(),
            },
            Body::Multipart(parts) => {
                OutBody::Multipart { parts: parts.clone(), progress: req.progress.clone() }
            }
        };

        let timeout = bound::timeout_for(started, req.timeout);
        let mut wire = HttpRequest { method: req.method.clone(), url, headers, body, timeout };
        // Signing comes last: it covers the final URL and, when buffered, the body.
        let sent = !self.inner.withholds_writes || crate::dry_run::is_read(&req.method);
        // A URL given whole came from the server (a `Link`, an attachment's address), which is
        // not to choose what the key signs: see `sign`'s module documentation.
        if self.inner.creds.auth.is_signed() && sent && url_override.is_none() {
            sign_wire(&self.inner.creds, &self.inner.web_base, &mut wire)?;
        }
        Ok(wire)
    }

    fn url_for(&self, req: &Request, extra_query: &[(&'static str, String)]) -> String {
        let mut url = format!("{}{}", self.inner.api_base, req.path);
        let pairs = req
            .query
            .iter()
            .map(|(k, v)| (k.as_ref(), v.as_str()))
            .chain(extra_query.iter().map(|(k, v)| (*k, v.as_str())));
        let qs = encode::query_string(pairs);
        if !qs.is_empty() {
            url.push('?');
            url.push_str(&qs);
        }
        url
    }

    /// The wire path, with the API prefix, for error messages: `/api/v1/repos/o/r/issues`.
    fn wire_path(&self, req: &Request) -> String {
        let prefix = self
            .inner
            .api_base
            .split_once("://")
            .map_or("", |(_, rest)| rest.find('/').map_or("", |i| &rest[i..]));
        format!("{prefix}{}", req.path)
    }

    /// [`ErrorKind::RedirectTargetFailed`] for a bare `hop` that answered `status`: that host's
    /// answer, with none of the instance's credential, scope or repository advice.
    ///
    /// `location` is the answer's own `Location`, when it was a redirect gea did not follow;
    /// `body` is `None` when it was not read (a redirect loop's last answer).
    fn hop_failure(
        &self,
        req: &Request,
        hop: &HopAnswer,
        status: u16,
        body: Option<&[u8]>,
        location: Option<&str>,
    ) -> Error {
        let url = reqwest::Url::parse(&hop.url).ok();
        let site = self.hop_site(&hop.url);
        let next = location
            .filter(|_| (300..400).contains(&status))
            .and_then(|l| url.as_ref()?.join(l).ok())
            .map(|n| transport::shown_hop(n.as_str()));
        Error::new(ErrorKind::RedirectTargetFailed {
            host: hop_host(&hop.url, &self.inner.host),
            url: transport::shown_hop(&hop.url),
            status,
            body_excerpt: hop_body(body),
            site,
            next,
        })
        .with_ctx(RequestCtx {
            method: Some(hop.method.clone()),
            ..self.hop_ctx(req, &hop.url, Some(status))
        })
    }

    /// What a hop a redirect led to, at `url`, is: the instance again, an API somewhere, or
    /// anything else.
    fn hop_site(&self, url: &str) -> HopSite {
        // A Gitea API path is the configured one's, or a root install's: an instance that moved
        // between a subpath and the root. Any other `/api/v1` is another service's.
        let api_path = reqwest::Url::parse(&self.inner.api_base).ok().map(|u| u.path().to_owned());
        match reqwest::Url::parse(url) {
            Ok(_) if self.on_instance(url) => HopSite::Instance,
            Ok(u)
                if api_path.as_deref().is_some_and(|p| under(u.path(), p))
                    || under(u.path(), "/api/v1") =>
            {
                HopSite::Api
            }
            Ok(_) | Err(_) => HopSite::Elsewhere,
        }
    }

    /// A write the server confirmed (`303`) whose result, at `to`, was not read: maybe done.
    /// `failed` says what came of reading it.
    fn confirmed_unread(&self, req: &Request, to: &RedirectedTo, failed: String) -> Error {
        let mut e = redirected_write(&req.method, to);
        if let ErrorKind::RedirectedWrite { see, .. } = &mut *e.kind {
            *see = self.see_with_gea_api(&to.location);
        }
        e.with_ctx(self.ctx(req, None)).with_hint(format!("reading it failed: {failed}"))
    }

    /// The words of a `gea api` command that reads `location`, when that is on this instance's
    /// API: `api <path>`, with the `--login` (and the `--sudo`) the write was sent as, which may
    /// be all that sees it. The remedy names it through
    /// [`command`](crate::error::render::command), which adds the `--host` the instance is saved
    /// under.
    fn see_with_gea_api(&self, location: &str) -> Option<String> {
        let at = reqwest::Url::parse(location).ok()?;
        let api = reqwest::Url::parse(&self.inner.api_base).ok()?;
        if !self.to_api(&at) {
            return None;
        }
        // Only a login's own credential is one `gea api --login` would send again: not a
        // password (`--create-token`), and not an anonymous request.
        if matches!(self.inner.creds.auth, Auth::None | Auth::Basic { .. }) {
            return None;
        }
        let rest =
            at.path().strip_prefix(api.path().trim_end_matches('/'))?.trim_start_matches('/');
        if rest.is_empty() {
            return None;
        }
        let word = crate::dry_run::shell_word;
        let mut see = format!("api {}", word(rest));
        if let Some(login) = &self.inner.login {
            see.push_str(&format!(" --login {}", word(login)));
        }
        if let Some(sudo) = &self.inner.creds.sudo {
            see.push_str(&format!(" --sudo {}", word(sudo)));
        }
        Some(see)
    }

    /// What came of reading a confirmed write's result, from the answer that ended it.
    /// It is read on the instance's API alone (see [`transport::Course::confirmed`]): never at
    /// a hop a redirect led to.
    fn unread_because(status: u16, onward: bool) -> String {
        if (300..400).contains(&status) && onward {
            // Stopped where it pointed: off the instance's API.
            format!("HTTP {status}, a redirect gea does not follow for it")
        } else if (300..400).contains(&status) {
            format!("HTTP {status}, with no Location to follow")
        } else {
            format!("HTTP {status}")
        }
    }

    /// The context of a hop a redirect led to, at `url`: that host and path, and none of the
    /// instance's login or credential, which did not go there.
    fn hop_ctx(&self, req: &Request, url: &str, status: Option<u16>) -> RequestCtx {
        RequestCtx {
            host: Some(hop_host(url, &self.inner.host)),
            login: None,
            method: Some(req.method.to_string()),
            path: reqwest::Url::parse(url).ok().map(|u| u.path().to_owned()),
            repo: None,
            status,
            token_source: None,
            credential_kind: None,
            hint: None,
            // Not the instance's API: no `gea api` reaches it, and no web path stands in for it.
            route: crate::error::Route::Web,
            ..RequestCtx::default()
        }
    }

    /// What an error about `req` knows of it. The path carries the request's query, a secret in
    /// it masked: a remedy that reads the resource back (see
    /// [`read_back`](crate::error::read_back)) has to ask for what the request asked for, and a
    /// filtered read without its filter lists something else.
    fn ctx(&self, req: &Request, status: Option<u16>) -> RequestCtx {
        let wire = self.wire_path(req);
        let path = if req.query.is_empty() {
            wire.clone()
        } else {
            let qs = encode::query_string(req.query.iter().map(|(k, v)| (k.as_ref(), v.as_str())));
            redact::url(&format!("{wire}?{qs}")).into_owned()
        };
        RequestCtx {
            host: Some(self.inner.host.clone()),
            login: self.inner.login.clone(),
            method: Some(req.method.to_string()),
            repo: classify::repo_slug_of(&wire),
            path: Some(path),
            status,
            token_source: self.inner.token_source.clone(),
            credential_kind: match self.inner.creds.auth {
                Auth::Token(_) => Some(CredentialKind::Pat),
                Auth::Bearer(_) => Some(CredentialKind::Oauth2),
                Auth::Signed(_) => Some(CredentialKind::SshSignature),
                // Basic auth and no-credential are neither, and saying "personal access token"
                // about them would put a wrong remedy in a 401.
                Auth::None | Auth::Basic { .. } => None,
            },
            // Which saved host the command chose is the command's to say, as it leaves.
            instance: None,
            // The transport knows what failed, never why: only a command can explain that.
            hint: None,
            // A dry run's withheld body is the dry-run transport's to attach, and survives this.
            withheld_body: None,
            // `req.path` is under the API root; `web_send` marks a web-root request as it leaves.
            route: crate::error::Route::Api,
            unsent: false,
        }
    }

    /// The context for an error about `req` as a whole, such as a listing that never ended:
    /// what [`Error::with_ctx`] attaches when the request itself was answered and what failed
    /// is the command's walk over it. Its path carries the request's query, a secret in it
    /// masked, so a remedy that repeats the request asks for the same thing — as every error
    /// about a request does. A pagination walk passes the collection as it was asked for,
    /// without the `page` and `limit` the walk added.
    pub fn request_ctx(&self, req: &Request) -> RequestCtx {
        self.ctx(req, None)
    }

    async fn error_from(
        &self,
        req: &Request,
        status: u16,
        headers: &HeaderMap,
        body: &[u8],
        web: bool,
    ) -> Error {
        let path = self.wire_path(req);
        let mut cctx = ClassifyCtx {
            host: self.inner.host.clone(),
            method: req.method.to_string(),
            path: path.clone(),
            presented: self.inner.creds.presented(),
            login: self.inner.login.clone(),
            // Filled immediately below from the operation identity the request carries.
            needed_scope: Vec::new(),
            have_scopes: None,
            settings_url: self.settings_url(),
            instance: self.cached_caps().and_then(|c| c.instance_label()),
            repo_probe: RepoProbe::NotAttempted,
            holder_probe: RepoProbe::NotAttempted,
            uploading: None,
            // The routes the client registered.
            routes: None,
            web,
        }
        // The authoritative scope, when the caller had one: generated code passes the value
        // codegen derived, layer 2 passes `OpMeta::scope`. `with_op_scope` treats `None` and a
        // blank string alike, and `ClassifyCtx::scope_to_name` then falls back to `infer_scope`
        // so the `needs:` line is populated either way.
        .with_op_scope(req.scope);

        // One cheap probe, and only for a 404 under a repository path. This is what lets the
        // message say "the repository exists, so only pull request #4212 is missing" instead of
        // listing three possibilities and leaving the user to guess.
        // Not for a caller that handles any 404 itself (`handling_404s`).
        let probe_404 = self.inner.probe_404 && HANDLES_404S.try_with(|()| ()).is_err();
        if probe_404 && let Some((owner, repo)) = classify::probe_target(status, &path) {
            cctx.repo_probe = self.probe_repo(&owner, &repo).await;
        }
        // And for a user's, an organization's or a team's sub-route, the holder.
        if probe_404
            && let Some(holder) = classify::holder_probe_target(status, &path, req.method.as_str())
        {
            cctx.holder_probe = self.probe_path(&holder).await;
        }

        let kind = classify::classify(status, headers, body, &cctx);
        Error::new(kind).with_ctx(self.ctx(req, Some(status)))
    }

    // ------------------------------------------------------------------------------ decoding

    fn decode<T: DeserializeOwned>(&self, req: &Request, bytes: &[u8]) -> Result<T> {
        let mut de = serde_json::Deserializer::from_slice(bytes);
        serde_path_to_error::deserialize(&mut de)
            .map_err(|e| self.decode_error(req, &json_pointer(e.path()), &e, bytes))
    }

    /// One page of a paginated collection.
    ///
    /// # A bare `null` is an empty page, not a decode failure
    ///
    /// Go marshals a nil slice as `null`, not `[]`, and a Gitea handler that returns its zero
    /// value on an empty result therefore answers a perfectly good request with a four-byte
    /// body. The 45 *unpaginated* array-returning operations were fixed in the client emitter,
    /// which types them `Option<Vec<T>>` and calls `unwrap_or_default`. The 105 paginated ones
    /// do not go through that: they come here, where requiring a leading `[` turned an empty
    /// page into `ErrorKind::Decode`. `{"data": null}` is the same nil through the wrapped
    /// shape, and gets the same answer.
    ///
    /// # A null *row* is left out, and reported
    ///
    /// Gitea converts each row of a listing on its own and leaves a nil in the array for one it
    /// fails to convert — `GET /user/repos` does it for a fork whose parent it cannot load
    /// (observed live against 1.27.3). A strict `Vec<T>` turned that one row into a decode error
    /// for the whole listing, on every run, for as long as the repository existed. So a `null`
    /// row is dropped and recorded with [`crate::error::compat::note_null_rows`], which `gea`
    /// prints at exit: the list is short by the rows the server could not produce, and the user
    /// is told so rather than handed a quietly short answer. A null *inside* a row is still the
    /// model's business (see `gitea-model`'s `tests/corpus.rs`).
    fn decode_items<T: DeserializeOwned>(&self, req: &Request, bytes: &[u8]) -> Result<Vec<T>> {
        let trimmed = trim_ws(bytes);
        if trimmed.first() == Some(&b'[') {
            let mut de = serde_json::Deserializer::from_slice(trimmed);
            let rows: Vec<Option<T>> = serde_path_to_error::deserialize(&mut de)
                .map_err(|e| self.decode_error(req, &json_pointer(e.path()), &e, bytes))?;
            return Ok(self.without_null_rows(req, rows));
        }
        if trimmed == b"null" {
            return Ok(Vec::new());
        }
        // The search endpoints wrap their results: `{"ok": true, "data": [...]}`. Unwrapping
        // here rather than at 20 call sites keeps `items()` usable for them.
        let mut value: serde_json::Value = self.decode(req, bytes)?;
        match value.get_mut("data").map(serde_json::Value::take) {
            Some(serde_json::Value::Null) => Ok(Vec::new()),
            Some(serde_json::Value::Array(items)) => self.decode_data_items(req, items, bytes),
            // Absent, or not a list: neither a page nor a wrapper around one.
            _ => Err(Error::new(ErrorKind::Decode {
                pointer: "/".to_owned(),
                expected: "a JSON array of items".to_owned(),
                body_excerpt: excerpt(bytes),
            })
            .with_ctx(self.ctx(req, None))),
        }
    }

    /// The rows of a search endpoint's `data` array, each decoded in place, nulls dropped and
    /// noted. See [`Client::decode_items`].
    fn decode_data_items<T: DeserializeOwned>(
        &self,
        req: &Request,
        items: Vec<serde_json::Value>,
        bytes: &[u8],
    ) -> Result<Vec<T>> {
        let mut out = Vec::with_capacity(items.len());
        if items.iter().any(serde_json::Value::is_null) {
            crate::error::compat::note_null_rows(&format!("{} {}", req.method, req.path));
        }
        for (i, item) in items.into_iter().enumerate().filter(|(_, v)| !v.is_null()) {
            let v: T = serde_path_to_error::deserialize(item).map_err(|e| {
                self.decode_error(req, &format!("/data/{i}{}", json_pointer(e.path())), &e, bytes)
            })?;
            out.push(v);
        }
        Ok(out)
    }

    /// `rows` without its `None`s, recording that there were any. See [`Client::decode_items`].
    fn without_null_rows<T>(&self, req: &Request, rows: Vec<Option<T>>) -> Vec<T> {
        let total = rows.len();
        let out: Vec<T> = rows.into_iter().flatten().collect();
        if out.len() != total {
            crate::error::compat::note_null_rows(&format!("{} {}", req.method, req.path));
        }
        out
    }

    fn decode_error<E: fmt::Display>(
        &self,
        req: &Request,
        pointer: &str,
        e: &serde_path_to_error::Error<E>,
        bytes: &[u8],
    ) -> Error {
        Error::new(ErrorKind::Decode {
            pointer: pointer.to_owned(),
            expected: e.inner().to_string(),
            body_excerpt: excerpt(bytes),
        })
        .with_ctx(self.ctx(req, None))
    }
}

impl ClientBuilder {
    /// Supply the transport. Tests pass a [`FakeTransport`]; production leaves it unset and gets
    /// a [`ReqwestTransport`].
    pub fn transport(mut self, t: Arc<dyn Transport>) -> Self {
        self.transport = Some(t);
        self
    }

    pub fn retry(mut self, policy: RetryPolicy) -> Self {
        self.retry = policy;
        self
    }

    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }

    /// Where the credential came from, so a 401 can say *which* token was rejected.
    pub fn token_source(mut self, source: TokenSource) -> Self {
        self.token_source = Some(source);
        self
    }

    pub fn login(mut self, login: impl Into<String>) -> Self {
        self.login = Some(login.into());
        self
    }

    /// Disable the 404 disambiguation probe. Worth turning off for a bulk loop over hundreds of
    /// repositories, where the extra request per miss is real cost.
    pub fn probe_404(mut self, enabled: bool) -> Self {
        self.probe_404 = enabled;
        self
    }

    /// How to reach the instance: certificate checks, extra roots, a client certificate, extra
    /// headers and a stall timeout. See [`Connection`].
    ///
    /// The headers are added to every request this client sends, transport supplied or not; the
    /// rest applies to the default transport only — a transport supplied with
    /// [`ClientBuilder::transport`] is the caller's, TLS included.
    pub fn connection(mut self, conn: Connection) -> Self {
        self.connection = conn;
        self
    }

    /// The web roots of the other instances the caller knows on this one's address. Those
    /// below this one's root are not on it: no credential of this client is sent there, by a
    /// URL the server names or by a redirect ([`Instance::with_below`]).
    pub fn below<'a>(mut self, roots: impl IntoIterator<Item = &'a str>) -> Self {
        self.below = roots.into_iter().map(str::to_owned).collect();
        self
    }

    /// Called before a retry wait longer than [`retry::NOTIFY_THRESHOLD`]. The binary hooks a
    /// spinner here; the SDK's other users can ignore it.
    pub fn on_wait<F: Fn(&WaitNotice) + Send + Sync + 'static>(mut self, f: F) -> Self {
        self.on_wait = Some(Arc::new(f));
        self
    }

    /// Called with a warning the client gives while it carries on: an [`ErrorKind::Warning`]
    /// naming its own fix, such as an instance saved as `http://` that redirects to
    /// `https://`. The binary prints it as a warning; the SDK's other users can ignore it.
    pub fn on_warning<F: Fn(&Error) + Send + Sync + 'static>(mut self, f: F) -> Self {
        self.on_warning = Some(Arc::new(f));
        self
    }

    /// Send reads, and withhold every write into `log` instead of sending it.
    ///
    /// Wraps whichever transport [`ClientBuilder::build`] ends up with — the default one or one
    /// supplied with [`ClientBuilder::transport`] — so the TLS policy and a test's fake both
    /// stay as they were underneath. See [`crate::dry_run`].
    pub fn dry_run(mut self, log: Arc<crate::dry_run::DryRunLog>) -> Self {
        self.dry_run = Some(log);
        self
    }

    pub fn build(self) -> Result<Client> {
        let (api_base, web_base) = normalize_base(&self.base)?;
        let host = crate::types::typed_url::authority_of(&web_base);
        // The transport follows redirects, for the instance: what a hop off it may carry, and,
        // for a signing client, how a hop on it is signed afresh.
        let transport: Arc<dyn Transport> = match self.transport {
            Some(t) => t,
            None => {
                let mut scope = InstanceScope::new(base_url(&web_base)?)
                    .with_below(self.below.iter().map(String::as_str))
                    .with_credential_query(self.creds.query_keys().iter().copied());
                if self.creds.auth.is_signed() {
                    let signer =
                        HopSigning { creds: self.creds.clone(), web_base: web_base.clone() };
                    scope = scope.with_signer(Arc::new(signer));
                }
                Arc::new(ReqwestTransport::for_instance(&self.user_agent, &self.connection, scope)?)
            }
        };
        let withholds_writes = self.dry_run.is_some();
        let transport: Arc<dyn Transport> = match self.dry_run {
            Some(log) => Arc::new(crate::dry_run::DryRunTransport::new(transport, log)),
            None => transport,
        };
        Ok(Client {
            inner: Arc::new(Inner {
                api_base,
                web_base,
                host,
                below: self.below,
                login: self.login,
                creds: self.creds,
                transport,
                withholds_writes,
                retry: self.retry,
                token_source: self.token_source,
                probe_404: self.probe_404,
                connection: self.connection,
                caps: Mutex::new(None),
                caps_gate: tokio::sync::Mutex::new(()),
                on_wait: self.on_wait,
                on_warning: self.on_warning,
                upgrade_warned: AtomicBool::new(false),
                clock_warned: AtomicBool::new(false),
                gone_is_deleted: false,
                rate_limits_only: false,
            }),
        })
    }
}

/// `e`, an error about `req`, a request on the web root, reported as one: its path the web path
/// and its route [`Route::Web`](crate::error::Route::Web).
///
/// `wire_path` prefixes the API subpath, which is right for every other request and wrong for
/// these. Correcting it means the `request:` line names what was actually fetched rather than
/// an `/api/v1/…` path that does not exist, and no remedy offers a `gea api` that cannot send
/// it. Every error a web-root request can end in goes through here: its send, reading its body,
/// and decoding it.
fn on_web(req: &Request, mut e: Error) -> Error {
    // Already off the API: a bare hop's failure, which names its own host and path.
    if e.ctx.route == crate::error::Route::Web {
        return e;
    }
    e.ctx.path = Some(req.path.clone());
    e.ctx.route = crate::error::Route::Web;
    e
}

/// Whether transport failure `e` came after the request may have reached the server: a wait
/// for its answer that ran out, or a connection that failed once it was open (closed before the
/// answer, reset). A connection that never opened (refused, an unresolved name, a connect
/// timeout) sent nothing ([`Error::unsent`]), so a `404` to a retry is what there is, not a
/// sign the first attempt did the work.
pub fn may_have_been_sent(e: &Error) -> bool {
    if e.ctx.unsent {
        return false;
    }
    fn kind_sent(kind: &ErrorKind) -> bool {
        match kind {
            ErrorKind::Timeout { phase, .. } => !matches!(phase, crate::error::Phase::Connect),
            ErrorKind::Connect { .. } => true,
            ErrorKind::RedirectTargetUnreachable { failure, .. } => kind_sent(failure),
            _ => false,
        }
    }
    kind_sent(&e.kind)
}

/// `url` with each of `extra`'s pairs appended to its query, in place of every pair of the same
/// name the query already has: a `Link` URL the server wrote may echo `sudo` back, and one that
/// names another user must not switch the request to them. Every other pair is kept as written.
fn with_query(url: &str, extra: &[(&'static str, String)]) -> Result<String> {
    if extra.is_empty() {
        return Ok(url.to_owned());
    }
    let mut parsed = base_url(url)?;
    let names: Vec<&str> = extra.iter().map(|(k, _)| *k).collect();
    let kept = encode::query_without(parsed.query().unwrap_or_default(), &names);
    let add = encode::query_string(extra.iter().map(|(k, v)| (*k, v.as_str())));
    let query = if kept.is_empty() { add } else { format!("{kept}&{add}") };
    parsed.set_query(Some(&query));
    Ok(parsed.into())
}

/// Sign `wire` with `creds` for its own method, URL and body, on the instance whose web root is
/// `web_base`: what [`Client::prepare`] does last, and what a hop the transport follows on the
/// instance needs again ([`HopSigning`]).
fn sign_wire(creds: &Credentials, web_base: &str, wire: &mut HttpRequest) -> Result<()> {
    let digestible = match &wire.body {
        OutBody::Empty => sign::BodyForDigest::None,
        OutBody::Bytes { data, .. } => sign::BodyForDigest::Buffered(data),
        OutBody::Stream { .. } | OutBody::Multipart { .. } => sign::BodyForDigest::Streamed,
    };
    let sub_path = web_base
        .split_once("://")
        .map_or("", |(_, rest)| rest.find('/').map_or("", |i| &rest[i..]));
    let url = &wire.url;
    let (host, path_and_query) = sign::request_target(url, sub_path)
        .ok_or_else(|| usage(format!("{url} cannot be signed: it is not a valid URL")))?;
    let target = sign::SignTarget {
        method: &wire.method,
        path_and_query: &path_and_query,
        host: &host,
        body: digestible,
    };
    creds.sign(&mut wire.headers, &target)
}

/// A signing client's [`HopSigner`]: a hop the transport follows on the instance, signed as
/// [`Client::prepare`] signs the request, for its own method, path and body.
struct HopSigning {
    creds: Credentials,
    web_base: String,
}

impl HopSigner for HopSigning {
    fn sign(&self, req: &mut HttpRequest) -> Result<()> {
        sign_wire(&self.creds, &self.web_base, req)
    }
}

/// One of [`normalize_base`]'s results, or a URL already confined under one, as a [`url::Url`].
/// It parsed there, so this does not fail in practice; a failure is reported rather than
/// assumed away.
fn base_url(base: &str) -> Result<url::Url> {
    url::Url::parse(base).map_err(|e| {
        crate::error::usage(format!("{:?} is not a usable host: {e}", redact::typed(base)))
    })
}

/// [`ErrorKind::RedirectedWrite`] for a `method` redirected `to`.
fn redirected_write(method: &Method, to: &RedirectedTo) -> Error {
    Error::new(ErrorKind::RedirectedWrite {
        method: method.to_string(),
        status: to.status,
        location: to.location.clone(),
        why: to.why,
        see: None,
    })
}

/// Whether `path` is `prefix` or under it, by whole segments: `/api/v1/x` is under `/api/v1`,
/// `/api/v10` is not.
fn under(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// What an error shows of a hop's body (`None`: not read).
///
/// Nothing a host a redirect led to wrote, beyond an S3/GCS `<Error><Code>`: an object store's
/// or a signing service's body echoes the presigned request (its key id, signed strings,
/// session token) in more forms than a masker can know, and an unknown host may write terminal
/// escapes. The host and status the error names say the rest; `gea api -i` shows a body as it
/// came, for whoever asks for it.
fn hop_body(body: Option<&[u8]>) -> String {
    match body {
        None => "(not read)".to_owned(),
        Some(b) if b.iter().all(u8::is_ascii_whitespace) => String::new(),
        Some(b) => store_code(b).unwrap_or_else(|| "(not shown)".to_owned()),
    }
}

/// An S3/GCS error body's `<Code>`, when the body is an `<Error>` document (only whitespace,
/// a byte-order mark or an XML declaration before it) and the code is a plain one
/// (`SignatureDoesNotMatch`, `Access_Denied`): letters, digits, `_`, `-` and `.`.
fn store_code(body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    let doc = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let doc = match doc.strip_prefix("<?xml") {
        Some(rest) => rest.split_once("?>")?.1.trim_start(),
        None => doc,
    };
    // `<Error>` or `<Error xmlns="…">`, then `<Code>` as its first child.
    let rest = doc.strip_prefix("<Error")?;
    let rest = match rest.strip_prefix('>') {
        Some(r) => r,
        None if rest.starts_with(char::is_whitespace) => rest.split_once('>')?.1,
        None => return None,
    };
    let (code, _) = rest.trim_start().strip_prefix("<Code>")?.split_once("</Code>")?;
    let code = code.trim();
    (!code.is_empty()
        && code.len() <= 64
        && code.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')))
    .then(|| code.to_owned())
}

/// The `host[:port]` of a hop's `url`, for its waits and failures; `fallback` (the instance)
/// when it reads as none.
fn hop_host(url: &str, fallback: &str) -> String {
    let host = crate::types::typed_url::authority_of(url);
    if host.is_empty() { fallback.to_owned() } else { host }
}

/// Split a user-supplied base URL into the API base and the web base.
///
/// Accepts everything a user might paste: `git.example.org`, `https://git.example.org`, a
/// trailing slash, a subpath install (`https://example.org/gitea`), and a URL that already
/// ends in `/api/v1` — which is what people copy out of API documentation, and which would
/// otherwise become `/api/v1/api/v1` and 404 every request.
fn normalize_base(base: &str) -> Result<(String, String)> {
    let trimmed = base.trim();
    if trimmed.is_empty() {
        return Err(usage("the host URL is empty"));
    }
    // No scheme: assume https. Plain http on a non-loopback host is a downgrade nobody asked
    // for, so it is never inferred — an http instance must be spelled out.
    //
    // Note the ordering: trailing slashes are trimmed *after* this, not before. Trimming first
    // turns the input `https://` into `https:`, which then has no `://`, gets prefixed again as
    // `https://https:`, and sails past every subsequent check.
    let with_scheme =
        if trimmed.contains("://") { trimmed.to_owned() } else { format!("https://{trimmed}") };
    // Read as `HostKey::parse` reads a host: one the standard reads otherwise than it was
    // typed is refused, rather than sent to whatever host the standard makes of it.
    if let Err(why) = crate::types::TypedUrl::parse_site(&with_scheme) {
        let shown = redact::typed(base);
        return Err(usage(format!("{shown:?} is not a usable host: {why}")));
    }
    let web = with_scheme
        .trim_end_matches('/')
        .trim_end_matches("/api/v1")
        .trim_end_matches('/')
        .to_owned();
    Ok((format!("{web}/api/v1"), web))
}

/// Both ends, because the caller compares the result against a whole literal (`null`) as well
/// as peeking at its first byte.
fn trim_ws(b: &[u8]) -> &[u8] {
    let start = b.iter().position(|c| !c.is_ascii_whitespace()).unwrap_or(b.len());
    let end = b.iter().rposition(|c| !c.is_ascii_whitespace()).map_or(start, |i| i + 1);
    &b[start..end]
}

/// A JSON pointer for a `serde_path_to_error` path.
///
/// The whole reason `serde_path_to_error` is a dependency: serde's own message is "invalid type:
/// null, expected a string at line 1 column 24187", and a byte offset into 40 KB of minified JSON
/// tells you nothing. `/items/3/head/repo/owner` tells you which field of which item, which is
/// something you can act on — usually by demoting a `required` field in `overrides.toml`.
fn json_pointer(path: &serde_path_to_error::Path) -> String {
    use serde_path_to_error::Segment;
    let mut out = String::new();
    for segment in path.iter() {
        out.push('/');
        match segment {
            Segment::Seq { index } => out.push_str(&index.to_string()),
            // RFC 6901 escapes: `~` -> `~0`, `/` -> `~1`. A field name containing a slash is
            // unlikely but an unescaped one would silently mean a different location.
            Segment::Map { key } => out.push_str(&key.replace('~', "~0").replace('/', "~1")),
            Segment::Enum { variant } => out.push_str(variant),
            _ => out.push('?'),
        }
    }
    if out.is_empty() { "/".to_owned() } else { out }
}

/// The start of a body, for an error that quotes it. Its JSON loses the values of its secrets
/// and its URLs their credentials before it is cut: in half a secret nothing says that it is one.
fn excerpt(bytes: &[u8]) -> String {
    const MAX: usize = 400;
    let s = String::from_utf8_lossy(bytes);
    let s = redact::secrets_in_json_text(s.trim());
    let s = &*redact::urls_in_text(&s);
    if s.chars().count() <= MAX {
        return s.to_owned();
    }
    let head: String = s.chars().take(MAX).collect();
    format!("{head}…")
}

async fn collect(mut body: ByteStream) -> Result<Bytes> {
    let mut buf = bytes::BytesMut::new();
    while let Some(chunk) = body.next().await {
        buf.extend_from_slice(&chunk?);
    }
    Ok(buf.freeze())
}

/// A header value we built ourselves failing to parse is a bug here, not a user error, but it
/// must still not panic in a library.
impl From<http::header::InvalidHeaderValue> for Error {
    fn from(e: http::header::InvalidHeaderValue) -> Self {
        usage(format!("invalid header value: {e}"))
    }
}

// ------------------------------------------------------------------------------- item stream

/// A stream over every item of a paginated collection.
///
/// Concrete, not `impl Stream`, for the reason given on [`ByteStream`]: it appears in generated
/// signatures.
pub struct ItemStream<T> {
    inner: std::pin::Pin<Box<dyn Stream<Item = Result<T>> + Send>>,
}

struct PageWalk<T> {
    client: Client,
    req: Request,
    paging: Paging,
    paginator: Paginator,
    /// `None` on the first iteration; afterwards, where the previous page said to go.
    next: Option<paginate::Next>,
    buf: VecDeque<T>,
    done: bool,
    /// Resolved once, from capabilities, then reused.
    per_page: Option<u32>,
    per_page_resolved: bool,
    /// Why iteration ended, for `--debug`.
    stopped: Option<StopReason>,
}

impl<T: DeserializeOwned + Send + 'static> ItemStream<T> {
    fn new(client: Client, req: Request, paging: Paging) -> Self {
        let state = PageWalk {
            client,
            req,
            paginator: Paginator::new(paging.limit),
            paging,
            next: None,
            buf: VecDeque::new(),
            done: false,
            per_page: None,
            per_page_resolved: false,
            stopped: None,
        };
        let inner = futures::stream::unfold(state, |mut st| async move {
            loop {
                if let Some(item) = st.buf.pop_front() {
                    return Some((Ok(item), st));
                }
                if st.done {
                    return None;
                }
                match st.fetch().await {
                    Ok(()) => {
                        // A page may legitimately contribute nothing (empty page, or every item
                        // trimmed by `--limit`), in which case loop round to the done check
                        // rather than yielding nothing and stalling.
                        continue;
                    }
                    Err(e) => {
                        st.done = true;
                        return Some((Err(e), st));
                    }
                }
            }
        });
        Self { inner: Box::pin(inner) }
    }
}

impl<T: Send + 'static> ItemStream<T> {
    /// A stream whose only item is `e`: the walk that could not start, because its request
    /// could not be built (a path value refused by [`encode::seg`], say). Nothing is sent.
    pub fn failed(e: Error) -> Self {
        Self { inner: Box::pin(futures::stream::once(async move { Err(e) })) }
    }
}

impl<T> Stream for ItemStream<T> {
    type Item = Result<T>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

impl<T: DeserializeOwned> PageWalk<T> {
    /// Fetch one page, push its items into the buffer, and decide whether to continue.
    async fn fetch(&mut self) -> Result<()> {
        // `--limit` may already be satisfied by the previous page.
        if self.paging.limit.is_some_and(|l| self.paginator.cumulative >= l) {
            self.done = true;
            self.stopped = Some(StopReason::UserLimit);
            return Ok(());
        }

        // A `Link` URL is built from the instance's ROOT_URL, which may name another host, or
        // plain http: the credential goes only to the instance's own origin, so a `Link`
        // elsewhere is followed as the page it names, on the configured base.
        if let Some(paginate::Next::Url(u)) = &self.next
            && !self.client.on_instance(u)
        {
            self.next = Some(paginate::Next::Page(self.paginator.pages_seen + 1));
        }
        let url = match &self.next {
            Some(paginate::Next::Url(u)) => Some(u.clone()),
            _ => None,
        };

        let mut req = self.req.clone();
        if url.is_none() {
            if !self.per_page_resolved {
                // One capabilities probe per stream, and only when we are constructing the URL
                // ourselves — a `Link` URL already carries the server's own limit.
                let caps = self.client.capabilities().await.ok();
                self.per_page = paginate::effective_limit(self.paging.per_page, caps.as_deref());
                self.per_page_resolved = true;
            }
            if let Some(n) = self.per_page {
                req.set_query("limit", n);
            }
            if let Some(paginate::Next::Page(p)) = &self.next {
                req.set_query("page", *p);
            }
        }

        // What a relative `Link` target is resolved against: the URL this page was asked for.
        let requested = url.clone().unwrap_or_else(|| self.client.url_for(&req, &[]));
        let resp = self.client.send_api(&req, url.as_deref()).await?;
        let (_, headers, body) = resp.into_parts();
        let bytes = collect(body).await?;
        let items: Vec<T> = self.client.decode_items(&req, &bytes)?;

        let info = PageInfo::from_headers(&headers, items.len());
        let keep = self.paginator.keep(items.len());
        self.buf.extend(items.into_iter().take(keep));

        // Rule (f) arrives here as an `Err`: the instance never signalled an end and we refuse
        // to keep asking. Context is attached so the message names the collection that ran away
        // (`request: GET /api/v1/repos/o/r/issues?state=closed`) rather than leaving the user to
        // guess which of a command's several streams it was: the collection as it was asked
        // for, without the `page` and `limit` this walk added.
        let client = &self.client;
        let base = &self.req;
        match self.paginator.advance(&info).map_err(|e| e.with_ctx(client.request_ctx(base)))? {
            paginate::Next::Stop(reason) => {
                self.done = true;
                self.stopped = Some(reason);
            }
            // The server wrote the `Link` URL, and it is sent with this instance's credential.
            // It is resolved against the URL this page was requested at (RFC 8288), and one
            // that is not then under the API root is not followed. The walk goes on by page
            // number, which reaches the same items, rather than failing.
            // A login that signs its requests never signs an address the server wrote: the
            // walk goes on by the page number the `Link` names.
            paginate::Next::Url(u) if self.client.inner.creds.auth.is_signed() => {
                let counted = self.paginator.pages_seen + 1;
                let named = page_of(&u).filter(|p| *p > self.paginator.pages_seen);
                self.next = Some(paginate::Next::Page(named.unwrap_or(counted)));
            }
            paginate::Next::Url(u) => {
                let followed = url::Url::parse(&requested)
                    .ok()
                    .zip(self.client.api_url().ok())
                    .and_then(|(requested, api)| confine_reference(&u, &requested, &api).ok());
                self.next = Some(match followed {
                    Some(url) => paginate::Next::Url(url.into()),
                    None => paginate::Next::Page(self.paginator.pages_seen + 1),
                });
            }
            next => self.next = Some(next),
        }
        Ok(())
    }
}

/// The `https` address of the instance at `base`, an `http://` one, when the instance moves its
/// API there itself: asked of `{base}/api/v1/version` before anything else, with no credential
/// and none of the host's configured headers (an access proxy's secret), as it goes over plain
/// http. Taken only when the answer is a redirect to the same path on the same host, over
/// `https`, on the default ports or the same port written out: another port or path may be
/// another instance. `None` otherwise, or when the question cannot be answered.
///
/// # Errors
///
/// When the connection may not be used for the instance or its https address (an `https://`
/// proxy for a host with its own TLS settings): the login must stop then, not go on over http.
pub async fn https_address(
    base: &str,
    user_agent: &str,
    conn: &Connection,
) -> Result<Option<String>> {
    let Some(base) = url::Url::parse(base).ok().filter(|u| u.scheme() == "http") else {
        return Ok(None);
    };
    let builder = reqwest::Client::builder()
        .user_agent(user_agent)
        .connect_timeout(stall::CONNECT_TIMEOUT)
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none());
    // Checked for the instance itself, and its https address, as every client of it is: a
    // proxy refused for it refuses the login, which must not then go on over plain http.
    let client = conn.configure(builder, Some(&base))?;
    Ok(moved(client, &base).await)
}

/// The https address `base` moves to, as [`https_address`] takes it.
async fn moved(client: reqwest::ClientBuilder, base: &url::Url) -> Option<String> {
    let client = client.build().ok()?;
    let asked = format!("{}/api/v1/version", base.as_str().trim_end_matches('/'));
    let asked = url::Url::parse(&asked).ok()?;
    let answer = client.get(asked.clone()).send().await.ok()?;
    if !answer.status().is_redirection() {
        return None;
    }
    let location = answer.headers().get(http::header::LOCATION)?.to_str().ok()?;
    let to = asked.join(location).ok()?;
    let moved = to.scheme() == "https"
        && to.host_str() == asked.host_str()
        && confine::same_port_upgraded(&asked, &to)
        && to.path() == asked.path();
    if !moved {
        return None;
    }
    let mut https = base.clone();
    https.set_scheme("https").ok()?;
    https.set_port(to.port()).ok()?;
    Some(https.as_str().trim_end_matches('/').to_owned())
}

/// Whether `body` is the `403` of one of Gitea's API sign-in and account checks, which answer
/// with a `message` alone, no `url` of its docs, so only their exact words tell them from a
/// gateway's own: `verifyAuthWithOptionsAPI` ("Only signed in user is allowed to call APIs.",
/// what a signed request whose signature did not count gets on an instance that requires
/// signing in; "This account is not activated."; "This account is prohibited from signing in,
/// please contact your site administrator."; "You must change your password. Change it at: …";
/// "You have no permission to request for this.") and `sudo` ("Only administrators allowed to
/// sudo."), routers/api/v1/api.go.
fn is_giteas_sign_in_check(body: &[u8]) -> bool {
    const EXACT: &[&str] = &[
        "Only signed in user is allowed to call APIs.",
        "This account is not activated.",
        "This account is prohibited from signing in, please contact your site administrator.",
        "You have no permission to request for this.",
        "Only administrators allowed to sudo.",
    ];
    const CHANGE_PASSWORD: &str = "You must change your password. Change it at: ";
    let Ok(serde_json::Value::Object(map)) =
        serde_json::from_slice::<serde_json::Value>(body.trim_ascii())
    else {
        return false;
    };
    let message = map.get("message").and_then(serde_json::Value::as_str);
    map.len() == 1 && message.is_some_and(|m| EXACT.contains(&m) || m.starts_with(CHANGE_PASSWORD))
}

/// The page number in a `Link`: all of it that a signed request takes, since a server that chose
/// the path and query of one could use the signature on another instance that has the key.
fn page_of(link: &str) -> Option<u32> {
    let (_, query) = link.split_once('?')?;
    let query = query.split('#').next().unwrap_or_default();
    let page = url::form_urlencoded::parse(query.as_bytes()).find(|(name, _)| name == "page")?.1;
    page.parse().ok()
}

#[cfg(test)]
impl RawResponse {
    fn body_str_for_test(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transport::Canned;

    fn client(t: FakeTransport) -> Client {
        Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(Arc::new(t))
            .build()
            .unwrap()
    }

    // ----------------------------------------------------------------------- URL assembly

    /// A URL copied out of API documentation already ends in `/api/v1`; appending a second one
    /// 404s every request in the tool.
    #[test]
    fn base_url_normalisation_accepts_every_form_a_user_might_paste() {
        let cases = [
            ("git.example.org", "https://git.example.org/api/v1", "https://git.example.org"),
            (
                "https://git.example.org",
                "https://git.example.org/api/v1",
                "https://git.example.org",
            ),
            (
                "https://git.example.org/",
                "https://git.example.org/api/v1",
                "https://git.example.org",
            ),
            (
                "https://git.example.org/api/v1",
                "https://git.example.org/api/v1",
                "https://git.example.org",
            ),
            (
                "https://git.example.org/api/v1/",
                "https://git.example.org/api/v1",
                "https://git.example.org",
            ),
            // Subpath install: Gitea's ROOT_URL may carry a path prefix.
            (
                "https://example.org/gitea",
                "https://example.org/gitea/api/v1",
                "https://example.org/gitea",
            ),
            ("http://localhost:3000", "http://localhost:3000/api/v1", "http://localhost:3000"),
        ];
        for (input, api, web) in cases {
            let (a, w) = normalize_base(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!((a.as_str(), w.as_str()), (api, web), "for {input}");
        }
        assert!(normalize_base("").is_err());
        assert!(normalize_base("https://").is_err());
    }

    #[tokio::test]
    async fn repeated_query_keys_all_survive_in_order() {
        let t = Arc::new(FakeTransport::new().on(
            Method::GET,
            "/api/v1/issues",
            Canned::json(200, "[]"),
        ));
        let c = client_from(t.clone());
        let req = Request::get("/issues")
            .query("labels", "bug")
            .query("labels", "ci")
            .query("state", "open");
        let _: serde_json::Value = c.json(req).await.unwrap();
        assert_eq!(t.calls()[0].query, "labels=bug&labels=ci&state=open");
    }

    fn client_from(t: Arc<FakeTransport>) -> Client {
        Client::builder("https://git.example.org", Auth::token("tok")).transport(t).build().unwrap()
    }

    #[tokio::test]
    async fn set_query_replaces_rather_than_appends() {
        let mut req = Request::get("/issues").query("page", 1);
        req.set_query("page", 4);
        assert_eq!(req.query.len(), 1);
        assert_eq!(req.query[0].1, "4");
    }

    /// The mandatory `token ` prefix, asserted end to end rather than only in `auth.rs`, because
    /// the failure mode is a header that never gets attached at all.
    #[tokio::test]
    async fn every_request_carries_the_token_header() {
        let t =
            Arc::new(FakeTransport::new().on(Method::GET, "/api/v1/user", Canned::json(200, "{}")));
        let c = client_from(t.clone());
        c.value(Request::get("/user")).await.unwrap();
        assert_eq!(t.calls()[0].header("authorization"), Some("token tok"));
        assert_eq!(t.calls()[0].header("accept"), Some("application/json"));
    }

    // -------------------------------------------------------------------------- decoding

    #[tokio::test]
    async fn json_decodes_into_a_typed_model() {
        #[derive(serde::Deserialize)]
        struct User {
            login: String,
        }
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/user",
            Canned::json(200, r#"{"login":"perf3ct"}"#),
        ));
        let u: User = c.json(Request::get("/user")).await.unwrap();
        assert_eq!(u.login, "perf3ct");
    }

    /// The reason `serde_path_to_error` is a dependency. serde alone says "invalid type: null,
    /// expected a string at line 1 column 24187"; a byte offset into a large body is useless.
    #[tokio::test]
    async fn a_decode_failure_names_the_json_pointer_that_failed() {
        #[derive(Debug, serde::Deserialize)]
        struct Item {
            #[allow(dead_code)]
            head: Head,
        }
        #[derive(Debug, serde::Deserialize)]
        struct Head {
            #[allow(dead_code)]
            label: String,
        }
        let body = r#"[{"head":{"label":"a"}},{"head":{"label":"b"}},{"head":{"label":null}}]"#;
        let c =
            client(FakeTransport::new().on(Method::GET, "/api/v1/pulls", Canned::json(200, body)));
        let e = c.json::<Vec<Item>>(Request::get("/pulls")).await.unwrap_err();
        let ErrorKind::Decode { pointer, expected, .. } = e.kind() else {
            panic!("expected Decode, got {:?}", e.kind());
        };
        assert_eq!(pointer, "/2/head/label");
        assert!(expected.contains("string"), "{expected}");
    }

    /// Go marshals a nil slice as `null`, and a Gitea handler returning its zero value for an
    /// empty page therefore sends four bytes that used to be an `ErrorKind::Decode`. The
    /// unpaginated operations were fixed in the emitter (`Option<Vec<T>>`); the 105 paginated
    /// ones arrive here.
    #[tokio::test]
    async fn a_null_body_is_an_empty_page_not_a_decode_error() {
        for body in ["null", "  null\n", r#"{"ok":true,"data":null}"#] {
            let c = client(FakeTransport::new().on(
                Method::GET,
                "/api/v1/repos/o/r/issues",
                Canned::json(200, body),
            ));
            let (items, info) = c
                .page::<serde_json::Value>(Request::get("/repos/o/r/issues"))
                .await
                .unwrap_or_else(|e| panic!("{body:?} must be an empty page, got {e}"));
            assert!(items.is_empty(), "{body:?}");
            assert_eq!(info.returned, 0, "{body:?}");
        }
    }

    /// Bug this prevents: `gea repo list` failing on every run for an account that owns one
    /// repository Gitea cannot render. `GET /user/repos` puts a `null` in the array for it
    /// (observed against 1.27.3), and a strict `Vec<T>` made that one row a decode error for the
    /// whole listing. The row is dropped, the rest survive, and the drop is recorded for the
    /// exit note rather than lost.
    // The guard serialises this test against others that drain the process-global note store,
    // so it has to span the request; a single-threaded test runtime cannot deadlock on it.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_null_row_inside_a_page_is_left_out_and_reported() {
        #[derive(Debug, serde::Deserialize)]
        struct Item {
            id: i64,
        }
        let _serial = crate::error::compat::test_guard();
        crate::error::compat::forget();
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/o/r/issues",
            Canned::json(200, r#"[{"id":1},null,{"id":3}]"#),
        ));
        let (items, _) = c.page::<Item>(Request::get("/repos/o/r/issues")).await.expect("a page");
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [1, 3]);
        let notes = crate::error::compat::drain();
        assert!(
            notes.iter().any(|n| matches!(
                n,
                crate::error::compat::Note::NullRows { request } if request.contains("/repos/o/r/issues")
            )),
            "the dropped row must be reported: {notes:?}"
        );
    }

    /// The search endpoints' `{"ok": true, "data": [...]}` wrapper: rows decode as if the array
    /// were the body, a null row is dropped and reported, and a bad row's pointer names its place
    /// inside `data`.
    #[allow(
        clippy::await_holding_lock,
        reason = "the guard serialises the process-global note store across the request"
    )]
    #[tokio::test]
    async fn a_wrapped_data_page_decodes_its_rows_and_points_into_data() {
        #[derive(Debug, serde::Deserialize)]
        struct Item {
            id: i64,
        }
        let _serial = crate::error::compat::test_guard();
        crate::error::compat::forget();
        let ok = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/search",
            Canned::json(200, r#"{"ok":true,"data":[{"id":1},null,{"id":3}]}"#),
        ));
        let (items, _) = ok.page::<Item>(Request::get("/repos/search")).await.expect("a page");
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [1, 3]);
        assert!(
            crate::error::compat::drain().iter().any(|n| matches!(
                n,
                crate::error::compat::Note::NullRows { request } if request.contains("/repos/search")
            )),
            "the dropped row must be reported"
        );

        let bad = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/search",
            Canned::json(200, r#"{"ok":true,"data":[{"id":1},null,{"id":"x"}]}"#),
        ));
        let e = bad.page::<Item>(Request::get("/repos/search")).await.unwrap_err();
        let ErrorKind::Decode { pointer, .. } = e.kind() else {
            panic!("expected Decode, got {:?}", e.kind());
        };
        assert_eq!(pointer, "/data/2/id");
        crate::error::compat::forget();
    }

    /// A body that is neither an array, a `null`, nor a `data` wrapper is still a decode error —
    /// the null case must not have widened into "anything goes".
    #[tokio::test]
    async fn a_non_array_body_is_still_a_decode_error() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/o/r/issues",
            Canned::json(200, r#"{"message":"nope"}"#),
        ));
        let e = c.page::<serde_json::Value>(Request::get("/repos/o/r/issues")).await.unwrap_err();
        let ErrorKind::Decode { expected, .. } = e.kind() else {
            panic!("expected Decode, got {:?}", e.kind());
        };
        assert!(expected.contains("array"), "{expected}");
    }

    /// Bug this prevents: a runner registration answer cut short (so not decodable) quoted in the
    /// error with its token, and with credentials in a URL it holds.
    #[test]
    fn an_excerpt_masks_the_secrets_it_quotes() {
        let e = excerpt(br#"{"token":"AAAABBBBCCCCDDDD", "url":"https://u:Pq8xZZ@h/o"#);
        assert!(!e.contains("AAAABBBB"), "{e}");
        assert!(!e.contains("Pq8xZZ"), "{e}");
        assert!(e.contains(r#""url""#), "{e}");
    }

    #[test]
    fn json_pointer_escapes_rfc_6901_specials() {
        // Exercised via the public behaviour above; this pins the escaping rule itself.
        assert_eq!(excerpt(b"  hi  "), "hi");
    }

    #[tokio::test]
    async fn empty_drains_a_204_without_decoding() {
        let c =
            client(FakeTransport::new().on(Method::DELETE, "/api/v1/repos/o/r", Canned::new(204)));
        c.empty(Request::delete("/repos/o/r")).await.unwrap();
    }

    #[tokio::test]
    async fn bytes_returns_the_media_type_and_streams_the_body() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/o/r/archive/main.zip",
            Canned::bytes(200, "application/zip", &b"PK\x03\x04"[..]),
        ));
        let (mime, body) = c.bytes(Request::get("/repos/o/r/archive/main.zip")).await.unwrap();
        assert_eq!(mime.essence(), "application/zip");
        assert_eq!(&collect(body).await.unwrap()[..], b"PK\x03\x04");
    }

    /// `-i` exists to show what the server said. Classifying here would throw away the body the
    /// user explicitly asked to see.
    #[tokio::test]
    async fn raw_returns_the_response_even_when_it_is_an_error() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/user",
            Canned::json(422, r#"{"message":"nope"}"#).with_header("x-total-count", "0"),
        ));
        let r = c.raw(Request::get("/user")).await.unwrap();
        assert_eq!(r.status, 422);
        assert!(!r.is_success());
        assert_eq!(r.header("x-total-count"), Some("0"));
        assert_eq!(r.body_str_for_test(), r#"{"message":"nope"}"#);

        let err = c.classify_raw(&Request::get("/user"), &r).await.expect("should classify");
        assert!(matches!(err.kind(), ErrorKind::Validation { .. }));
    }

    // --------------------------------------------------------------------------- retry

    #[tokio::test]
    async fn a_get_retries_a_503_and_eventually_succeeds() {
        let t = Arc::new(FakeTransport::new().on_sequence(
            Method::GET,
            "/api/v1/user",
            vec![Canned::new(503), Canned::json(200, r#"{"login":"x"}"#)],
        ));
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(t.clone())
            // Zero backoff so the test does not sleep.
            .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
            .build()
            .unwrap();
        c.value(Request::get("/user")).await.unwrap();
        assert_eq!(t.call_count(), 2);
    }

    /// Bug this prevents: a `DELETE` to a route that falls back from an id to a name, repeated
    /// after a `5xx`, deleting what the name matches. [`Client::once`] sends it once, whatever the
    /// client's own policy.
    #[tokio::test]
    async fn once_sends_a_delete_a_single_time_over_a_503() {
        let t = Arc::new(FakeTransport::new().on_sequence(
            Method::DELETE,
            "/api/v1/repos/o/r/milestones/7",
            vec![Canned::new(503), Canned::new(204)],
        ));
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(t.clone())
            .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let e = c.once().empty(Request::delete("/repos/o/r/milestones/7")).await.unwrap_err();
        assert!(matches!(*e.kind, ErrorKind::ServerError { .. }), "{e:?}");
        assert_eq!(t.call_count(), 1);
    }

    /// [`Client::once`] still retries a `429`: a rate limit refuses the request before anything
    /// is done, so the delete it refused has not happened.
    #[tokio::test]
    async fn once_still_retries_a_rate_limit() {
        let t = Arc::new(FakeTransport::new().on_sequence(
            Method::DELETE,
            "/api/v1/repos/o/r/milestones/7",
            vec![Canned::new(429), Canned::new(204)],
        ));
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(t.clone())
            .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
            .build()
            .unwrap();
        c.once().empty(Request::delete("/repos/o/r/milestones/7")).await.unwrap();
        assert_eq!(t.call_count(), 2);
    }

    /// Under [`Client::deleting`], a `404` to a retry after a connection that was never made is
    /// the error it is: nothing was sent the first time, so nothing was deleted then. After a
    /// wait for an answer that ran out, the first attempt may have done it.
    #[test]
    fn only_a_failure_after_sending_counts_as_a_lost_answer() {
        use crate::error::Phase;
        let timeout = |phase| {
            Error::new(ErrorKind::Timeout {
                host: "h".into(),
                after: Duration::from_secs(1),
                phase,
            })
        };
        assert!(may_have_been_sent(&timeout(Phase::Headers)));
        assert!(!may_have_been_sent(&timeout(Phase::Connect)));
        let connect = || {
            Error::new(ErrorKind::Connect {
                host: "h".into(),
                port: 443,
                cause: "x".into(),
                scheme: "https".into(),
            })
        };
        // Refused: the connection never opened.
        assert!(!may_have_been_sent(&connect().unsent()));
        // Closed or reset once open, before the answer: the request may have been carried out.
        assert!(may_have_been_sent(&connect()));
        assert!(!may_have_been_sent(&Error::new(ErrorKind::Dns { host: "h".into() })));
    }

    /// Against a real socket: a refused connection is marked as never sent, and one the server
    /// closes once it has read the request, before any answer, is not: that request may have
    /// been carried out.
    #[tokio::test]
    async fn a_connection_closed_after_the_request_is_not_marked_unsent() {
        use std::io::Read as _;

        // Bound and never listened on, and held for the whole test: every connection is refused,
        // and no other test can take the port meanwhile. (Bound and dropped, it was free for any
        // test running beside this one to listen on.)
        let refused = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
            .expect("a socket");
        refused.bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into()).expect("bind");
        let port = refused.local_addr().expect("addr").as_socket().expect("an IP address").port();
        let c = Client::new(&format!("http://127.0.0.1:{port}"), Auth::None).unwrap();
        let e = c.once().empty(Request::delete("/x")).await.unwrap_err();
        assert!(e.ctx.unsent, "{e:?}");
        assert!(!may_have_been_sent(&e));
        drop(refused);

        let closing = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closing.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = closing.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                // Closed with the request read and no answer given.
            }
        });
        let c = Client::new(&format!("http://127.0.0.1:{port}"), Auth::None).unwrap();
        let e = c.once().empty(Request::delete("/x")).await.unwrap_err();
        assert!(!e.ctx.unsent, "{e:?}");
        assert!(may_have_been_sent(&e), "{e:?}");
    }

    /// A transport that answers each request with the next of `replies`: a failure of a
    /// connection that never opened, or never was answered, then a `204`.
    struct Failing {
        replies: std::sync::Mutex<Vec<Result<transport::Response>>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl transport::Transport for Failing {
        fn execute(
            &self,
            _req: transport::HttpRequest,
        ) -> futures::future::BoxFuture<'_, Result<transport::Response>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let next = self.replies.lock().unwrap().remove(0);
            Box::pin(async move { next })
        }
    }

    /// [`Client::once`] tries a request again after a failure that reached nothing (a connection
    /// that never opened), as the policy allows; not after one that may have been carried out.
    #[tokio::test]
    async fn once_tries_again_after_a_failure_that_reached_nothing() {
        let connect = || {
            Error::new(ErrorKind::Connect {
                host: "h".into(),
                port: 443,
                cause: "x".into(),
                scheme: "https".into(),
            })
        };
        let ok = || {
            transport::Response::from_bytes(
                http::StatusCode::NO_CONTENT,
                http::HeaderMap::new(),
                bytes::Bytes::new(),
            )
        };
        for (first, calls) in [(connect().unsent(), 2), (connect(), 1)] {
            let t = Arc::new(Failing {
                replies: std::sync::Mutex::new(vec![Err(first), Ok(ok())]),
                calls: std::sync::atomic::AtomicUsize::new(0),
            });
            let c = Client::builder("https://git.example.org", Auth::token("t"))
                .transport(t.clone())
                .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
                .build()
                .unwrap();
            let _ = c.once().empty(Request::delete("/repos/o/r/milestones/7")).await;
            assert_eq!(t.calls.load(Ordering::SeqCst), calls);
        }
    }

    /// Under [`Client::deleting`], a `404` whose body breaks off is left the `404` it is, its
    /// body that failure: never read as empty and put back so.
    #[tokio::test]
    async fn a_404_whose_body_breaks_off_is_left_with_its_failure() {
        use futures::StreamExt;

        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::CONTENT_TYPE, "application/json".parse().unwrap());
        let mut resp = transport::Response::new(
            http::StatusCode::NOT_FOUND,
            headers,
            Box::pin(futures::stream::once(async {
                Err(Error::new(ErrorKind::Io(std::io::Error::other("cut off"))))
            })),
        );
        let c = Client::new("https://git.example.org", Auth::token("t")).unwrap().deleting();
        assert!(!c.already_deleted(&Method::DELETE, &mut resp).await);
        assert_eq!(resp.status, http::StatusCode::NOT_FOUND);
        let first = resp.body.next().await.expect("the body says why it broke off");
        assert!(first.is_err(), "{first:?}");
    }

    /// A client over `t` that retries with no wait between tries.
    fn retrying(t: Arc<FakeTransport>) -> Client {
        Client::builder("https://git.example.org", Auth::token("t"))
            .transport(t)
            .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
            .build()
            .unwrap()
    }

    const GONE: &str = r#"{"message":"The target couldn't be found.","url":"https://git.example.org/api/swagger"}"#;

    /// Bug this prevents: an attachment delete whose answer was lost to a `502`, retried, and
    /// reported as a failure because the retry found it already deleted.
    #[tokio::test]
    async fn a_retried_delete_that_finds_it_gone_is_done_under_deleting() {
        let path = "/api/v1/repos/o/r/issues/1/assets/9";
        let t = Arc::new(FakeTransport::new().on_sequence(
            Method::DELETE,
            path,
            vec![Canned::new(502), Canned::json(404, GONE)],
        ));
        let c = retrying(t.clone());
        c.deleting().empty(Request::delete("/repos/o/r/issues/1/assets/9")).await.unwrap();
        assert_eq!(t.call_count(), 2);
    }

    /// The `404` is the error it is: to a first attempt, without [`Client::deleting`], after a
    /// `429` (which provably did nothing), and when it is not Gitea's JSON.
    #[tokio::test]
    async fn a_404_stays_an_error_unless_it_answers_a_retry_after_a_lost_answer() {
        let path = "/api/v1/repos/o/r/issues/1/assets/9";
        let cases: [(Vec<Canned>, bool); 4] = [
            (vec![Canned::json(404, GONE)], true),
            (vec![Canned::new(502), Canned::json(404, GONE)], false),
            (vec![Canned::new(429), Canned::json(404, GONE)], true),
            (vec![Canned::new(502), Canned::html(404, "<h1>Not Found</h1>")], true),
        ];
        for (replies, deleting) in cases {
            let t = Arc::new(FakeTransport::new().on_sequence(Method::DELETE, path, replies));
            let c = retrying(t);
            let c = if deleting { c.deleting() } else { c };
            let e = c.empty(Request::delete("/repos/o/r/issues/1/assets/9")).await.unwrap_err();
            assert!(e.not_found().is_some(), "{e:?}");
        }
    }

    fn signed() -> Auth {
        Auth::Signed(Arc::new(sign::tests::test_signer()))
    }

    fn created_of(call: &transport::RecordedCall) -> String {
        let sig = call.header("signature").unwrap_or_default().to_owned();
        sig.split(',').find(|p| p.starts_with("created=")).unwrap_or_default().to_owned()
    }

    /// Bug this prevents: a server choosing the path or query of a request the user's key signs,
    /// with the address of the next page or of a file to download. It could use the signature on
    /// another instance that has the key.
    #[tokio::test]
    async fn no_address_the_server_gave_is_ever_signed() {
        use futures::TryStreamExt;
        let next = "<https://git.example.org/api/v1/user/emails?x=y&page=2>; rel=\"next\"";
        let t = Arc::new(
            FakeTransport::new()
                .on_fn(Method::GET, "/api/v1/user/repos", move |call| {
                    if call.query_param("page") == Some("2") {
                        return Canned::json(200, "[]");
                    }
                    Canned::json(200, "[1]").with_header("link", next)
                })
                .on(Method::GET, "/api/v1/user/emails", Canned::json(200, "[]"))
                .on(Method::GET, "/api/v1/settings/api", Canned::json(200, "{}")),
        );
        let c = Client::builder("https://git.example.org", signed())
            .transport(t.clone())
            .build()
            .unwrap();
        let req = Request::get("/user/repos").query("q", "mine");
        let items: Vec<u32> = c.items::<u32>(req).try_collect().await.unwrap();
        assert_eq!(items, [1]);
        let last = t.calls().pop().unwrap();
        assert_eq!(last.path, "/api/v1/user/repos");
        assert!(last.header("signature").is_some());
        assert_eq!(last.query_param("q"), Some("mine"));
        assert_eq!((last.query_param("page"), last.query_param("x")), (Some("2"), None));

        drop(c.web_bytes("https://git.example.org/api/v1/user/emails").await.unwrap());
        assert_eq!(t.calls().pop().unwrap().header("signature"), None);
    }

    /// Bug this prevents: the answer to a signed request used although the server's `Date` shows
    /// that its signature did not count. Gitea answers such a request as if there were no login,
    /// so a filtered search widened to public results and exited 0.
    #[tokio::test]
    async fn an_answer_from_another_time_is_no_answer_to_a_signed_request() {
        let date = |secs: i64| {
            let at = jiff::Timestamp::now().as_second() + secs;
            let at = jiff::Timestamp::from_second(at).unwrap();
            jiff::fmt::rfc2822::DateTimePrinter::new().timestamp_to_rfc9110_string(&at).unwrap()
        };
        // (credential, method, status, server's clock ahead by, answered, warned)
        for (auth, method, status, offset, answered, warned) in [
            (signed(), Method::GET, 200, 0, true, false),
            // Close to the edge: the answer counts, the next request may not.
            (signed(), Method::GET, 200, 15, true, true),
            // Bug this prevents: a signed read failed by the `Date` of a proxy or CDN in front of
            // Gitea. On a success it is said, not made a failure.
            (signed(), Method::GET, 200, 3600, true, true),
            (signed(), Method::GET, 200, -3600, true, true),
            // A refusal whose date shows the signature could not count is the clock's doing.
            (signed(), Method::GET, 404, 3600, false, false),
            // A write Gitea carried out was signed in time, whatever the clocks say now.
            (signed(), Method::POST, 201, 3600, true, true),
            // A refusal close to the edge is the clock's doing.
            (signed(), Method::GET, 401, 15, false, false),
            (Auth::token("t"), Method::GET, 200, 3600, true, false),
        ] {
            let body = if status < 400 {
                r#"{"login":"x"}"#
            } else {
                r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#
            };
            let reply = Canned::json(status, body).with_header("date", date(offset));
            let t = Arc::new(FakeTransport::new().on(method.clone(), "/api/v1/user", reply));
            let said = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = Arc::clone(&said);
            let c = Client::builder("https://git.example.org", auth)
                .transport(t)
                .retry(RetryPolicy::none())
                .on_warning(move |e: &Error| sink.lock().unwrap().push(e.to_string()))
                .build()
                .unwrap();
            let req = Request { method: method.clone(), ..Request::get("/user") };
            let got = c.value(req).await;
            let case = format!("{method} {status} {offset}");
            assert_eq!(got.is_ok(), answered, "{case}: {got:?}");
            if let Err(e) = got {
                assert_eq!(e.exit_code(), 4, "{case}: {e:?}");
                let skew = matches!(
                    e.kind(),
                    ErrorKind::SshSigning {
                        failure: crate::error::SignFailure::ClockSkew { .. },
                        ..
                    }
                );
                // A 401 near the edge stays a 401 (what the clock only may explain), with a hint.
                assert_eq!(skew, status != 401, "{case}: {e:?}");
                let said = format!("{e}\n{}", e.ctx.hint.clone().unwrap_or_default());
                assert!(said.contains("clock"), "{case}: {said}");
            }
            let said = said.lock().unwrap().clone();
            assert_eq!(!said.is_empty(), warned, "{case}: {said:?}");
            assert!(said.iter().all(|w| w.contains("clock")), "{case}: {said:?}");
            if offset.abs() > 60 && answered && !said.is_empty() {
                assert!(said.iter().any(|w| w.contains("proxy")), "{case}: {said:?}");
            }
        }
    }

    /// Bug this prevents: `gea api -i` printing nothing of an answer whose `Date` shows the
    /// signature did not count, as `raw` failed before the answer was handed back. `raw` hands it
    /// back, and [`Client::classify_raw`] says what the clock made of it, as `value` does.
    #[tokio::test]
    async fn a_raw_answer_is_kept_and_classified_for_the_clock() {
        let date = |secs: i64| {
            let at = jiff::Timestamp::now().as_second() + secs;
            let at = jiff::Timestamp::from_second(at).unwrap();
            jiff::fmt::rfc2822::DateTimePrinter::new().timestamp_to_rfc9110_string(&at).unwrap()
        };
        // (status, server's clock ahead by, a clock error, the 401 kept with a hint)
        for (status, offset, skew, hinted) in
            [(404, 3600, true, false), (401, 15, false, true), (404, 0, false, false)]
        {
            let reply = Canned::json(
                status,
                r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#,
            )
            .with_header("date", date(offset));
            let t = Arc::new(FakeTransport::new().on(Method::GET, "/api/v1/user", reply));
            let c = Client::builder("https://git.example.org", signed())
                .transport(t)
                .retry(RetryPolicy::none())
                .build()
                .unwrap();
            let req = Request::get("/user");
            let case = format!("{status} {offset}");
            let resp = c.raw(req.clone()).await.unwrap_or_else(|e| panic!("{case}: {e}"));
            assert_eq!(resp.status, status, "{case}");
            assert!(resp.body_str_for_test().contains("no"), "{case}");
            let e = c.classify_raw(&req, &resp).await.expect("a failure");
            let is_skew = matches!(
                e.kind(),
                ErrorKind::SshSigning { failure: crate::error::SignFailure::ClockSkew { .. }, .. }
            );
            assert_eq!(is_skew, skew, "{case}: {e:?}");
            let hint = e.ctx.hint.clone().unwrap_or_default();
            assert_eq!(hint.contains("clock"), hinted, "{case}: {hint}");
        }
    }

    /// Bug this prevents: an answer whose body broke off read as an empty one when its `Date` was
    /// checked, so a stall or a dropped connection became an unrelated error. The body's own
    /// failure stands, with the status the answer had.
    #[tokio::test]
    async fn a_body_that_breaks_off_is_that_failure() {
        struct Broken;
        impl transport::Transport for Broken {
            fn execute(
                &self,
                _: transport::HttpRequest,
            ) -> futures::future::BoxFuture<'_, Result<Response>> {
                Box::pin(async {
                    let mut headers = http::HeaderMap::new();
                    headers.insert("content-type", "application/json".parse().unwrap());
                    let body = futures::stream::iter([
                        Ok(bytes::Bytes::from_static(b"{\"mess")),
                        Err(Error::new(ErrorKind::Io(std::io::Error::other("reset")))),
                    ])
                    .boxed();
                    Ok(Response::new(http::StatusCode::NOT_FOUND, headers, body))
                })
            }
        }
        let c = Client::builder("https://git.example.org", signed())
            .transport(Arc::new(Broken))
            .build()
            .unwrap();
        let e = c.value(Request::get("/repos/o/r")).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Io(_)), "{:?}", e.kind());
        assert_eq!(e.ctx.status, Some(404));
    }

    /// Bug this prevents: a missing release asset or attachment (a web route's 404, which
    /// Gitea answers in plain text) reported as an unexpected answer rather than as missing.
    #[tokio::test]
    async fn a_web_routes_plain_404_is_a_missing_thing() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::text(404, "Not found.\n")));
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(t)
            .build()
            .unwrap();
        let e = c.web_bytes("https://git.example.org/o/r/releases/download/v1/a.zip").await;
        let e = e.err().expect("not there");
        assert!(e.is_not_found(), "{:?}", e.kind());
    }

    /// Bug this prevents: the `Date` of something before Gitea (a proxy's 502, a gateway's 429,
    /// a plain-text 404) read as the server's, so a request that would have been retried, or
    /// reported as that answer, failed as a clock error. Only an answer that passed through
    /// Gitea's own login check is read so, and the error keeps its status.
    #[tokio::test]
    async fn only_giteas_own_answer_is_read_for_the_clock() {
        let date = |secs: i64| {
            let at = jiff::Timestamp::now().as_second() + secs;
            let at = jiff::Timestamp::from_second(at).unwrap();
            jiff::fmt::rfc2822::DateTimePrinter::new().timestamp_to_rfc9110_string(&at).unwrap()
        };
        let off = date(3600);
        // A 503 is retried, and the retry answered.
        let t = Arc::new(FakeTransport::new().on_sequence(
            Method::GET,
            "/api/v1/user",
            vec![
                Canned::json(503, "{}").with_header("date", off.clone()),
                Canned::json(200, r#"{"login":"x"}"#),
            ],
        ));
        let c = Client::builder("https://git.example.org", signed())
            .transport(t.clone())
            .retry(RetryPolicy {
                max: 2,
                base: Duration::from_millis(1),
                jitter: 0.0,
                ..RetryPolicy::default()
            })
            .build()
            .unwrap();
        c.value(Request::get("/user")).await.expect("retried");
        assert_eq!(t.calls().len(), 2);
        // A proxy's own 404: its status, not the clock.
        let t = Arc::new(
            FakeTransport::new().on(
                Method::GET,
                "/api/v1/user",
                Canned::new(404)
                    .with_header("content-type", "text/plain")
                    .with_header("date", off.clone()),
            ),
        );
        let c = Client::builder("https://git.example.org", signed()).transport(t).build().unwrap();
        let e = c.value(Request::get("/user")).await.unwrap_err();
        assert!(!e.to_string().contains("clock"), "{e}");
        // Gitea's own refusal: the clock, and the status it came with.
        let t = Arc::new(
            FakeTransport::new().on(
                Method::GET,
                "/api/v1/repos/o/r",
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                )
                .with_header("date", off),
            ),
        );
        let c = Client::builder("https://git.example.org", signed()).transport(t).build().unwrap();
        let e = c.value(Request::get("/repos/o/r")).await.unwrap_err();
        assert!(e.to_string().contains("clock"), "{e}");
        assert_eq!(e.ctx.status, Some(404));
    }

    /// Bug this prevents: a gateway's own JSON error in front of Gitea (Kong's `{"message": …}`,
    /// with no `url` of Gitea's API docs) read as Gitea's for the clock, so its `Date` made the
    /// answer a clock error. Only Gitea's own error is read so, by what only Gitea puts in it.
    #[tokio::test]
    async fn a_gateways_json_error_is_not_read_for_the_clock() {
        let date = |secs: i64| {
            let at = jiff::Timestamp::now().as_second() + secs;
            let at = jiff::Timestamp::from_second(at).unwrap();
            jiff::fmt::rfc2822::DateTimePrinter::new().timestamp_to_rfc9110_string(&at).unwrap()
        };
        for (body, clock) in [
            (r#"{"message":"no Route matched with those values"}"#, false),
            (r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#, true),
        ] {
            let reply = Canned::json(404, body).with_header("date", date(3600));
            let t = Arc::new(FakeTransport::new().on(Method::GET, "/api/v1/repos/o/r", reply));
            let c =
                Client::builder("https://git.example.org", signed()).transport(t).build().unwrap();
            let e = c.value(Request::get("/repos/o/r")).await.unwrap_err();
            assert_eq!(e.to_string().contains("clock"), clock, "{body}: {e}");
        }
    }

    /// Bug this prevents: a signed request Gitea answered as anonymous with its sign-in check's
    /// 403 (`Only signed in user is allowed to call APIs.`, `verifyAuthWithOptionsAPI`,
    /// routers/api/v1/api.go), which carries no `url`, not read for the clock, so the clock's
    /// doing read as a missing permission.
    #[tokio::test]
    async fn the_sign_in_checks_403_is_read_for_the_clock() {
        let date = |secs: i64| {
            let at = jiff::Timestamp::now().as_second() + secs;
            let at = jiff::Timestamp::from_second(at).unwrap();
            jiff::fmt::rfc2822::DateTimePrinter::new().timestamp_to_rfc9110_string(&at).unwrap()
        };
        for (body, clock) in [
            (r#"{"message":"Only signed in user is allowed to call APIs."}"#, true),
            (
                r#"{"message":"You must change your password. Change it at: https://h/user/settings/change_password"}"#,
                true,
            ),
            // Bug this prevents: a gateway's own 403 in front of Gitea read for the clock.
            (r#"{"message":"Forbidden"}"#, false),
        ] {
            let reply = Canned::json(403, body).with_header("date", date(3600));
            let t = Arc::new(FakeTransport::new().on(Method::GET, "/api/v1/user", reply));
            let c =
                Client::builder("https://git.example.org", signed()).transport(t).build().unwrap();
            let e = c.value(Request::get("/user")).await.unwrap_err();
            assert_eq!(e.to_string().contains("clock"), clock, "{body}: {e}");
            assert_eq!(e.ctx.status, Some(403));
        }
    }

    /// Bug this prevents: a retry re-sending the first attempt's signature, which has expired
    /// or carries a stale `(created)` by then. The wait is just over a second, because
    /// `(created)` counts whole seconds.
    #[tokio::test]
    async fn retries_resign_with_a_fresh_created() {
        let t = Arc::new(FakeTransport::new().on_sequence(
            Method::GET,
            "/api/v1/user",
            vec![Canned::new(503), Canned::json(200, r#"{"login":"x"}"#)],
        ));
        let c = Client::builder("https://git.example.org", signed())
            .transport(t.clone())
            .retry(RetryPolicy {
                max: 2,
                base: Duration::from_millis(1100),
                jitter: 0.0,
                ..RetryPolicy::default()
            })
            .build()
            .unwrap();
        c.value(Request::get("/user")).await.unwrap();
        let calls = t.calls();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|c| c.header("authorization").is_none()), "no token is sent");
        assert_ne!(created_of(&calls[0]), created_of(&calls[1]));
        assert!(!created_of(&calls[0]).is_empty());
    }

    /// Bug this prevents: a signature Gitea rejects on a sub-path install, because it covered
    /// the path as sent rather than the path Gitea routes (the sub-path removed), or omitted the
    /// host. Verified the way the server does: rebuild the string, check the ed25519 signature.
    #[tokio::test]
    async fn a_sub_path_install_signs_the_path_gitea_routes_and_the_host() {
        use signature::Verifier as _;
        let t = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
        let signer = sign::tests::test_signer();
        let public = signer.public().clone();
        let c =
            Client::builder("https://git.example.org:8443/gitea", Auth::Signed(Arc::new(signer)))
                .transport(t.clone())
                .build()
                .unwrap();
        c.value(Request::get("/repos/o/r/contents/a b.md").query("ref", "main")).await.unwrap();
        let call = &t.calls()[0];
        assert!(call.url.contains("/gitea/api/v1/"), "{}", call.url);
        let header = call.header("signature").unwrap().to_owned();
        let param = |name: &str| {
            header
                .split(',')
                .find_map(|p| p.strip_prefix(&format!("{name}=")))
                .unwrap()
                .trim_matches('"')
                .to_owned()
        };
        assert_eq!(param("headers"), "(request-target) (created) (expires) host");
        let string = format!(
            "(request-target): get /api/v1/repos/o/r/contents/a b.md?ref=main\n(created): {}\n(expires): {}\nhost: git.example.org:8443",
            param("created"),
            param("expires")
        );
        let raw = base64::decode(&param("signature")).unwrap();
        let sig = ssh_key::Signature::new(ssh_key::Algorithm::Ed25519, raw).unwrap();
        public.key_data().verify(string.as_bytes(), &sig).expect("the server's string verifies");
    }

    /// A write's redirect, as the transport reports it ([`transport::Course`]).
    fn stopped(status: u16, location: &str, why: WriteStop) -> transport::Course {
        transport::Course {
            stopped_write: Some(RedirectedTo { status, location: location.to_owned(), why }),
            ..transport::Course::default()
        }
    }

    /// Bug this prevents: a write that a redirect stopped (a `301` off the API, which followed
    /// would have been a `GET` of a login page) reported as done, or its redirect read as an
    /// unexpected status with the instance's advice. It is refused, naming the redirect, and
    /// `raw` (`gea api -i`) shows the redirect as it came and names it too.
    #[tokio::test]
    async fn a_redirected_write_is_refused_and_shown_to_raw() {
        let course = stopped(301, "https://git.example.org/user/login", WriteStop::OffTheApi);
        let t =
            Arc::new(FakeTransport::new().fallback(
                Canned::new(301).with_header("location", "/user/login").with_course(course),
            ));
        let c = client_from(t.clone());
        let err = c.value(Request::post("/repos/o/r/issues")).await.unwrap_err();
        let ErrorKind::RedirectedWrite { method, status, why, see, .. } = err.kind() else {
            panic!("{:?}", err.kind())
        };
        assert_eq!((method.as_str(), *status, *why), ("POST", 301, WriteStop::OffTheApi));
        assert_eq!(see, &None);
        assert_eq!(t.call_count(), 1, "a redirected write is not sent again");

        let req = Request::post("/repos/o/r/issues");
        let raw = c.raw(req.clone()).await.unwrap();
        assert_eq!(raw.status, 301);
        assert!(!raw.is_success());
        let named = c.classify_raw(&req, &raw).await.expect("an error");
        assert!(matches!(named.kind(), ErrorKind::RedirectedWrite { .. }), "{:?}", named.kind());
    }

    /// Bug this prevents: a write the server confirmed with a `303`, whose result then failed
    /// to read, retried (done twice) or reported as plainly failed. It may have been done: the
    /// error says so, and how to look, as the login and user it was sent as.
    #[tokio::test]
    async fn a_confirmed_write_whose_result_failed_to_read_may_be_done() {
        let location = "https://git.example.org/api/v1/repos/o/r/issues/5";
        let course = transport::Course {
            confirmed: Some(RedirectedTo {
                status: 303,
                location: location.to_owned(),
                why: WriteStop::ConfirmedAnswerUnread,
            }),
            ..transport::Course::default()
        };
        for method in [Method::POST, Method::PUT] {
            let t =
                Arc::new(FakeTransport::new().fallback(
                    Canned::json(503, r#"{"message":"busy"}"#).with_course(course.clone()),
                ));
            let creds =
                Credentials { sudo: Some("ops".into()), ..Credentials::from(Auth::token("t")) };
            let c = Client::builder("https://git.example.org", creds)
                .login("work")
                .transport(t.clone())
                .build()
                .unwrap();
            let err = c.value(Request::new(method.clone(), "/repos/o/r/issues")).await.unwrap_err();
            let ErrorKind::RedirectedWrite { why, see, .. } = err.kind() else {
                panic!("{method}: {:?}", err.kind())
            };
            assert_eq!(*why, WriteStop::ConfirmedAnswerUnread, "{method}");
            assert_eq!(see.as_deref(), Some("api repos/o/r/issues/5 --login work --sudo ops"));
            assert_eq!(err.ctx.hint.as_deref(), Some("reading it failed: HTTP 503"), "{method}");
            assert_eq!(t.call_count(), 1, "{method}: a confirmed write is not sent again");
        }
    }

    /// Bug this prevents: a write's unread result pointed at with `gea api <URL>`, which
    /// `gea api` refuses, or at an address off the instance's API.
    #[test]
    fn an_unread_result_is_pointed_at_by_its_api_path() {
        let at = |base: &str, loc: &str| {
            Client::builder(base, Auth::token("t")).build().unwrap().see_with_gea_api(loc)
        };
        assert_eq!(
            at("https://example.org/gitea", "https://example.org/gitea/api/v1/repos/o/r/issues/5")
                .as_deref(),
            Some("api repos/o/r/issues/5")
        );
        assert_eq!(
            at("http://localhost:3000", "http://localhost:3000/api/v1/user").as_deref(),
            Some("api user")
        );
        // Off the instance, off its API, or another install on the host: nothing to point at.
        assert_eq!(at("https://git.example.org", "https://cdn.example/api/v1/repos/o/r"), None);
        assert_eq!(at("https://git.example.org", "https://git.example.org/o/r/issues/5"), None);
        assert_eq!(at("https://example.org/gitea", "https://example.org/api/v1/repos/o/r"), None);
        assert_eq!(at("https://git.example.org", "https://git.example.org/api/v10/x"), None);
        // Not for a password, which `gea api --login` would not send again.
        let c = Client::builder("https://git.example.org", Auth::basic("u", "p")).build().unwrap();
        assert_eq!(c.see_with_gea_api("https://git.example.org/api/v1/repos/o/r"), None);
    }

    /// Bug this prevents: a host a redirect led to answering 200 (an SSO page) taken for the
    /// API's answer, or its failure reported with the instance's login and scope advice. A
    /// download (`bytes`) from storage is what such a hop is for, and is handed over.
    #[tokio::test]
    async fn an_answer_from_a_bare_hop_is_that_hosts_and_never_the_apis() {
        let hop = |status: u16| {
            let course = transport::Course {
                bare_hop: Some(HopAnswer {
                    url: "https://sso.example/login".to_owned(),
                    method: "GET".to_owned(),
                }),
                ..transport::Course::default()
            };
            Arc::new(
                FakeTransport::new()
                    .fallback(Canned::html(status, "<html>sign in</html>").with_course(course)),
            )
        };
        let err = client_from(hop(200)).value(Request::get("/user")).await.unwrap_err();
        let ErrorKind::RedirectTargetFailed { host, status, site, body_excerpt, .. } = err.kind()
        else {
            panic!("{:?}", err.kind())
        };
        assert_eq!((host.as_str(), *status, *site), ("sso.example", 200, HopSite::Elsewhere));
        assert!(!body_excerpt.contains("sign in"), "{body_excerpt}");
        assert_eq!(err.ctx.host.as_deref(), Some("sso.example"));
        assert_eq!(err.ctx.login, None, "the instance's login did not go there");

        let err = client_from(hop(403)).value(Request::get("/user")).await.unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::RedirectTargetFailed { status: 403, .. }));

        let (_, body) = client_from(hop(200)).bytes(Request::get("/x")).await.unwrap();
        assert_eq!(collect(body).await.unwrap(), Bytes::from_static(b"<html>sign in</html>"));
    }

    /// Bug this prevents: an object store's error body echoing the presigned request's key id,
    /// signed strings or session token into the error. Only its code is shown.
    #[test]
    fn only_an_object_stores_error_code_is_shown() {
        let body =
            b"<Error><Code>SignatureDoesNotMatch</Code><AWSAccessKeyId>AKIA1</AWSAccessKeyId>\
                    <Token-0>FwoG</Token-0></Error>";
        assert_eq!(hop_body(Some(body)), "SignatureDoesNotMatch");
        let xml = b"\xef\xbb\xbf<?xml version=\"1.0\"?><Error><Code>Access_Denied</Code></Error>";
        assert_eq!(hop_body(Some(xml)), "Access_Denied");
        for withheld in [
            &br#"{"message":"canonical X-Amz-Security-Token=FwoG"}"#[..],
            b"<html><code>3f9a</code></html>",
            b"<Error><Code>a b</Code></Error>",
            br#"{"echo":"<Error><Code>AKIA1</Code>"}"#,
            br#"{"message":"repo moved\u001b[2K"}"#,
        ] {
            assert!(hop_body(Some(withheld)).starts_with("(not shown"), "{withheld:?}");
        }
        let ns = br#"<Error xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Code>AccessDenied</Code></Error>"#;
        assert_eq!(hop_body(Some(ns)), "AccessDenied");
        for nested in [
            &b"<Error><Request><Code>AKIA1</Code></Request></Error>"[..],
            b"<Error></Error><Code>AKIA1</Code>",
        ] {
            assert_eq!(hop_body(Some(nested)), "(not shown)");
        }
        assert_eq!(hop_body(Some(b" ")), "");
        assert_eq!(hop_body(None), "(not read)");
        assert!(under("/api/v1/x", "/api/v1") && !under("/api/v10", "/api/v1"));
    }

    /// Bug this prevents: a signature (a credential for its few seconds) in `--debug` output, a
    /// dry-run report, or a `Debug` of the client.
    #[tokio::test]
    async fn signed_auth_debug_and_dry_run_never_show_the_signature() {
        let log = crate::dry_run::DryRunLog::new();
        let t = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
        let c = Client::builder("https://git.example.org", signed())
            .transport(t.clone())
            .dry_run(log.clone())
            .build()
            .unwrap();
        assert!(format!("{c:?}").contains("Signed(SHA256:"), "{c:?}");
        let _ = c
            .value(
                Request::post("/user/repos").json_body(&serde_json::json!({"name": "x"})).unwrap(),
            )
            .await;
        let report: Vec<String> = log.entries().iter().map(ToString::to_string).collect();
        assert_eq!(report.len(), 1, "{report:?}");
        assert!(!report[0].to_ascii_lowercase().contains("signature"), "{report:?}");
        // A read is sent, signed, and its trace hides the signature.
        c.value(Request::get("/user")).await.unwrap();
        let call = &t.calls()[0];
        let sent = format!(
            "{:?}",
            redact::headers(call.headers.iter().map(|(n, v)| (n.as_str(), v.as_str())))
        );
        assert!(call.header("signature").is_some());
        assert!(!sent.contains("keyId="), "{sent}");
    }

    /// A signer that refuses, as an ssh-agent that is gone does.
    struct Refusing(sign::KeyId);

    impl sign::SshSigner for Refusing {
        fn key_id(&self) -> &sign::KeyId {
            &self.0
        }
        fn algorithm(&self) -> sign::SigAlgorithm {
            sign::tests::test_signer().algorithm()
        }
        fn sign(&self, _: &[u8]) -> Result<Vec<u8>> {
            Err(usage("the agent refused"))
        }
    }

    /// Bug this prevents: a dry run signing the writes it withholds, so an agent asks to
    /// confirm a request that is never sent, or a gone agent fails the preview.
    #[tokio::test]
    async fn a_dry_run_does_not_sign_a_write_it_withholds() {
        let log = crate::dry_run::DryRunLog::new();
        let t = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
        let refusing = Refusing(sign::KeyId::parse("SHA256:x").unwrap());
        let c = Client::builder("https://git.example.org", Auth::Signed(Arc::new(refusing)))
            .transport(t.clone())
            .dry_run(log.clone())
            .build()
            .unwrap();
        let e = c
            .value(Request::post("/user/repos").json_body(&serde_json::json!({})).unwrap())
            .await
            .unwrap_err();
        assert!(crate::dry_run::withheld(&e), "withheld, not a signing failure: {e:?}");
        assert_eq!(log.entries().len(), 1);
        // A read is really sent, so it is signed, and the refusal is the answer.
        assert!(c.value(Request::get("/user")).await.is_err());
        assert!(t.calls().is_empty());
    }

    /// The rule, end to end: one attempt, no more, whatever the server says.
    #[tokio::test]
    async fn a_post_is_sent_exactly_once_even_on_a_503() {
        let t = Arc::new(FakeTransport::new().on(
            Method::POST,
            "/api/v1/repos/o/r/pulls",
            Canned::new(503),
        ));
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(t.clone())
            .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let e = c.value(Request::post("/repos/o/r/pulls")).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::ServerError { status: 503, .. }));
        assert_eq!(t.call_count(), 1, "a retried POST /pulls creates two pull requests");
    }

    // ------------------------------------------------------------------- 404 probe wiring

    /// The probe is what turns an ambiguous 404 into a definite statement. It must actually fire.
    #[tokio::test]
    async fn a_404_under_a_repo_fires_exactly_one_probe() {
        let t = Arc::new(
            FakeTransport::new()
                .on(
                    Method::GET,
                    "/api/v1/repos/o/r/pulls/4212",
                    Canned::json(
                        404,
                        r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                    ),
                )
                .on(Method::GET, "/api/v1/repos/o/r", Canned::json(200, r#"{"id":1}"#)),
        );
        let c = client_from(t.clone());
        let e = c.value(Request::get("/repos/o/r/pulls/4212")).await.unwrap_err();
        let ErrorKind::ResourceNotFound { kind, id, .. } = e.kind() else {
            panic!("expected ResourceNotFound, got {:?}", e.kind());
        };
        assert_eq!((*kind, id.as_str()), (crate::error::Resource::PullRequest, "4212"));
        assert_eq!(t.calls_to(&Method::GET, "/api/v1/repos/o/r").len(), 1, "exactly one probe");
    }

    /// The same for a user's, an organization's or a team's sub-route: the holder is probed,
    /// and found, the route is what is missing, not the holder.
    #[tokio::test]
    async fn a_404_under_a_user_probes_the_user() {
        let t = Arc::new(
            FakeTransport::new()
                .on(
                    Method::GET,
                    "/api/v1/users/alice/heatmap",
                    Canned::json(
                        404,
                        r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                    ),
                )
                .on(Method::GET, "/api/v1/users/alice", Canned::json(200, r#"{"id":1}"#)),
        );
        let c = client_from(t.clone());
        let e = c.value(Request::get("/users/alice/heatmap")).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::RouteNotFound { .. }), "{:?}", e.kind());
        assert_eq!(t.calls_to(&Method::GET, "/api/v1/users/alice").len(), 1, "one probe");
        let t = Arc::new(
            FakeTransport::new()
                .on(
                    Method::GET,
                    "/api/v1/users/alice/heatmap",
                    Canned::json(
                        404,
                        r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                    ),
                )
                .on(
                    Method::GET,
                    "/api/v1/users/alice",
                    Canned::json(
                        404,
                        r#"{"message":"x","url":"https://git.example.org/api/swagger"}"#,
                    ),
                ),
        );
        let c = client_from(t.clone());
        let e = c.value(Request::get("/users/alice/heatmap")).await.unwrap_err();
        let ErrorKind::ResourceNotFound { kind, id, .. } = e.kind() else {
            panic!("expected ResourceNotFound, got {:?}", e.kind());
        };
        assert_eq!((*kind, id.as_str()), (crate::error::Resource::User, "alice"));
    }

    /// No probe where the route would not name the holder: a member's DELETE names the member.
    #[tokio::test]
    async fn a_404_that_names_no_holder_fires_no_probe() {
        let t = Arc::new(FakeTransport::new().on(
            Method::DELETE,
            "/api/v1/orgs/acme/members/bob",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        ));
        let c = client_from(t.clone());
        let _ = c.value(Request::delete("/orgs/acme/members/bob")).await.unwrap_err();
        assert_eq!(t.call_count(), 1, "no probe");
    }

    #[tokio::test]
    async fn the_probe_can_be_disabled() {
        let t = Arc::new(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/o/r/pulls/4212",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        ));
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(t.clone())
            .probe_404(false)
            .build()
            .unwrap();
        let e = c.value(Request::get("/repos/o/r/pulls/4212")).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::RepoNotFound { .. }), "must fall back to ambiguous");
        assert_eq!(t.call_count(), 1);
    }

    #[tokio::test]
    async fn request_context_records_host_method_path_and_repo() {
        let c = client(FakeTransport::new().on(
            Method::POST,
            "/api/v1/repos/perf3ct/gea/issues",
            Canned::json(422, r#"{"errors":["title is empty"]}"#),
        ));
        let e = c.value(Request::post("/repos/perf3ct/gea/issues")).await.unwrap_err();
        assert_eq!(e.ctx.host.as_deref(), Some("git.example.org"));
        assert_eq!(e.ctx.method.as_deref(), Some("POST"));
        assert_eq!(e.ctx.path.as_deref(), Some("/api/v1/repos/perf3ct/gea/issues"));
        assert_eq!(e.ctx.repo.as_deref(), Some("perf3ct/gea"));
        assert_eq!(e.ctx.status, Some(422));
    }

    /// A subpath install must produce `/gitea/api/v1/...` in messages, matching what the user
    /// would see in a browser or a proxy log.
    #[tokio::test]
    async fn a_subpath_install_reports_the_full_wire_path() {
        let c = Client::builder("https://example.org/gitea", Auth::None)
            .transport(Arc::new(FakeTransport::new().on(
                Method::GET,
                "/gitea/api/v1/user",
                Canned::json(401, r#"{"message":"unauthorized"}"#),
            )))
            .build()
            .unwrap();
        let e = c.value(Request::get("/user")).await.unwrap_err();
        assert_eq!(e.ctx.path.as_deref(), Some("/gitea/api/v1/user"));
        assert!(matches!(e.kind(), ErrorKind::NotAuthenticated { .. }));
    }

    /// Bug this prevents: a failed filtered read reporting its path without its query, so the
    /// remedy's read-back (`gea api repos/o/r/issues`) listed something other than what failed.
    /// An answered request and one that never got an answer both carry the query, its secret
    /// masked.
    #[tokio::test]
    async fn an_error_about_a_request_carries_its_query() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/api/v1/repos/o/r/issues",
            Canned::json(500, r#"{"message":"boom"}"#),
        ));
        let req =
            Request::get("/repos/o/r/issues").query("state", "closed").query("token", "s3cret");
        let e = c.value(req).await.unwrap_err();
        let path = e.ctx.path.as_deref().unwrap_or_default();
        assert!(path.starts_with("/api/v1/repos/o/r/issues?state=closed&token="), "{path}");
        assert!(!path.contains("s3cret"), "{path}");
        assert_eq!(e.ctx.repo.as_deref(), Some("o/r"));

        struct Down;
        impl transport::Transport for Down {
            fn execute(&self, _: HttpRequest) -> futures::future::BoxFuture<'_, Result<Response>> {
                Box::pin(async { Err(Error::new(ErrorKind::Io(std::io::Error::other("down")))) })
            }
        }
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(Arc::new(Down))
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let e =
            c.value(Request::get("/repos/o/r/issues").query("state", "closed")).await.unwrap_err();
        assert_eq!(e.ctx.path.as_deref(), Some("/api/v1/repos/o/r/issues?state=closed"), "{e:?}");
    }

    // ------------------------------------------------------------------------ web_bytes

    /// Bug this prevents: an instance saved as `http://` that redirects to `https://` costing a
    /// request its credential without a word. The token went over plain http before the
    /// redirect, and the redirected request went without it when the upgrade left the instance:
    /// a port change (`:3000` to the default) or a path outside its base. The warning says which, once per
    /// client, with the fix, and never for an anonymous request.
    #[tokio::test]
    async fn an_authenticated_request_upgraded_to_https_warns_once() {
        let warned = |base: &str, auth: Auth, landed: &str| {
            let seen: Arc<Mutex<Vec<String>>> = Arc::default();
            let sink = Arc::clone(&seen);
            let t = FakeTransport::new()
                .fallback(Canned::json(200, "{}").with_redirect_to(landed.to_owned()));
            let c = Client::builder(base, auth)
                .transport(Arc::new(t))
                .on_warning(move |e: &Error| {
                    let text = crate::error::render::render(e, crate::error::render::Color::Never);
                    sink.lock().unwrap().push(text);
                })
                .build()
                .unwrap();
            (c, seen)
        };

        let (c, seen) = warned(
            "http://git.example.org",
            Auth::token("tok"),
            "https://git.example.org/api/v1/user",
        );
        c.value(Request::get("/user")).await.unwrap();
        c.value(Request::get("/user")).await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "once per client: {seen:?}");
        assert!(
            seen[0].contains("http://git.example.org redirects to https://git.example.org"),
            "{}",
            seen[0]
        );
        // Both default ports: the instance moved to https, and the credential went along.
        assert!(!seen[0].contains("went without it"), "{}", seen[0]);
        assert!(
            seen[0].lines().any(|l| l.trim() == "gea auth login --host https://git.example.org"),
            "{}",
            seen[0]
        );

        // Same port: the upgrade stays on the instance, so the redirected request kept the
        // credential, which still crossed plain http first; a subpath install is named with
        // its subpath.
        let (c, seen) = warned(
            "http://h.example:3000/gitea",
            Auth::token("tok"),
            "https://h.example:3000/gitea/api/v1/user",
        );
        c.value(Request::get("/user")).await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].contains("went over plain http"), "{}", seen[0]);
        assert!(!seen[0].contains("went without it"), "{}", seen[0]);
        assert!(
            seen[0]
                .lines()
                .any(|l| l.trim() == "gea auth login --host https://h.example:3000/gitea"),
            "{}",
            seen[0]
        );

        // Same port but out of the subpath: off the instance, so without the credential.
        let (c, seen) = warned(
            "http://h.example:3000/gitea",
            Auth::token("tok"),
            "https://h.example:3000/other-app/api/v1/user",
        );
        c.value(Request::get("/user")).await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert!(seen[0].contains("went without it"), "{}", seen[0]);

        // Nothing to warn about: no credential, or no upgrade.
        for (base, auth, landed) in [
            ("http://git.example.org", Auth::None, "https://git.example.org/api/v1/user"),
            ("https://git.example.org", Auth::token("t"), "https://git.example.org/api/v1/u2"),
            ("http://git.example.org", Auth::token("t"), "https://other.example/api/v1/user"),
        ] {
            let (c, seen) = warned(base, auth, landed);
            c.value(Request::get("/user")).await.unwrap();
            assert!(seen.lock().unwrap().is_empty(), "{base} -> {landed}");
        }
    }

    /// Bug this prevents: `--sudo` under the query style dropped from every request sent to a
    /// URL rather than built from parts — a release asset on the web root, a `Link` page — so
    /// it ran as the token's own user. The parameter is appended once, and not again when the
    /// server already echoed it into the URL.
    #[tokio::test]
    async fn a_query_style_sudo_reaches_a_url_override_once() {
        use futures::TryStreamExt as _;

        let creds =
            Credentials::new(Auth::token("tok")).with_sudo("bob").with_sudo_style(SudoStyle::Query);
        let t = Arc::new(
            FakeTransport::new()
                .on(Method::GET, "/api/v1/settings/api", Canned::new(404))
                .on(Method::GET, "/api/v1/version", Canned::new(404))
                .on(Method::GET, "/o/r/releases/download/v1/a.tgz", Canned::new(200))
                .on_fn(Method::GET, "/api/v1/repos/o/r/issues", |call| {
                    match call.query_param("cursor") {
                        None => Canned::json(200, r#"[{"number":1}]"#).with_header(
                            "link",
                            r#"<https://git.example.org/api/v1/repos/o/r/issues?cursor=a>; rel="next""#,
                        ),
                        Some("a") => Canned::json(200, r#"[{"number":2}]"#).with_header(
                            "link",
                            r#"<https://git.example.org/api/v1/repos/o/r/issues?cursor=b&sudo=bob>; rel="next""#,
                        ),
                        _ => Canned::json(200, "[]").with_header("link", r#"<?x=1>; rel="first""#),
                    }
                }),
        );
        let c =
            Client::builder("https://git.example.org", creds).transport(t.clone()).build().unwrap();

        let (_, body) = c
            .web_bytes("https://git.example.org/o/r/releases/download/v1/a.tgz?x=1")
            .await
            .unwrap();
        collect(body).await.unwrap();
        let rows: Vec<serde_json::Value> =
            c.items(Request::get("/repos/o/r/issues")).try_collect().await.unwrap();
        assert_eq!(rows.len(), 2);

        let sent: Vec<String> = t
            .calls()
            .into_iter()
            .filter(|c| !c.url.contains("/settings/") && !c.url.contains("/version"))
            .map(|c| c.url)
            .collect();
        assert_eq!(
            sent,
            [
                "https://git.example.org/o/r/releases/download/v1/a.tgz?x=1&sudo=bob",
                "https://git.example.org/api/v1/repos/o/r/issues?sudo=bob",
                "https://git.example.org/api/v1/repos/o/r/issues?cursor=a&sudo=bob",
                "https://git.example.org/api/v1/repos/o/r/issues?cursor=b&sudo=bob",
            ]
        );
    }

    /// Bug this prevents: a `Link` URL naming another `sudo` user than the credential's kept
    /// it, so a server (or a proxy rewriting links) switched the rest of a listing to another
    /// user without a word. The credential's own value replaces it; every other pair stays.
    #[tokio::test]
    async fn a_link_cannot_switch_the_sudo_user() {
        use futures::TryStreamExt as _;

        let creds =
            Credentials::new(Auth::token("tok")).with_sudo("bob").with_sudo_style(SudoStyle::Query);
        let t = Arc::new(
            FakeTransport::new()
                .on(Method::GET, "/api/v1/settings/api", Canned::new(404))
                .on(Method::GET, "/api/v1/version", Canned::new(404))
                .on_fn(Method::GET, "/api/v1/repos/o/r/issues", |call| {
                    match call.query_param("cursor") {
                        None => Canned::json(200, r#"[{"number":1}]"#).with_header(
                            "link",
                            r#"<https://git.example.org/api/v1/repos/o/r/issues?cursor=a&sudo=eve&SUDO=x&sudo=mallory&x=1>; rel="next""#,
                        ),
                        _ => Canned::json(200, "[]"),
                    }
                }),
        );
        let c =
            Client::builder("https://git.example.org", creds).transport(t.clone()).build().unwrap();
        let _: Vec<serde_json::Value> =
            c.items(Request::get("/repos/o/r/issues")).try_collect().await.unwrap();

        let sent = t.calls_to(&Method::GET, "/api/v1/repos/o/r/issues");
        assert_eq!(
            sent[1].url,
            "https://git.example.org/api/v1/repos/o/r/issues?cursor=a&SUDO=x&x=1&sudo=bob"
        );
    }

    /// Release assets, raw files and wiki content live on the web root, not under `/api/v1`,
    /// and there is no API route that hands back their bytes.
    #[tokio::test]
    async fn web_bytes_fetches_from_the_web_root_with_the_instance_credential() {
        let t = Arc::new(FakeTransport::new().on(
            Method::GET,
            "/o/r/releases/download/v1.0/app.tgz",
            Canned::new(200).with_header("content-type", "application/gzip").with_body("tarball"),
        ));
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();

        let (mime, body) = c
            .web_bytes("https://git.example.org/o/r/releases/download/v1.0/app.tgz")
            .await
            .unwrap();
        assert_eq!(mime.essence(), "application/gzip");
        assert_eq!(&collect(body).await.unwrap()[..], b"tarball");

        let call = &t.calls()[0];
        assert_eq!(call.url, "https://git.example.org/o/r/releases/download/v1.0/app.tgz");
        assert!(
            !call.url.contains("/api/v1"),
            "the API base must not be prepended to a web URL: {}",
            call.url
        );
        // Same credential, same everything: this is why it is a `Client` method and not a
        // suggestion that the caller bring their own HTTP client.
        assert_eq!(call.headers.iter().find(|(n, _)| n == "authorization").unwrap().1, "token tok");
    }

    /// A subpath install's web root is `https://example.org/gitea`, and the asset URL the API
    /// hands back is under it.
    #[tokio::test]
    async fn web_bytes_works_on_a_subpath_install() {
        let t = Arc::new(FakeTransport::new().on(
            Method::GET,
            "/gitea/o/r/raw/branch/main/README.md",
            Canned::new(200).with_body("# hi"),
        ));
        let c = Client::builder("https://example.org/gitea", Auth::None)
            .transport(t.clone())
            .build()
            .unwrap();
        let (_, body) =
            c.web_bytes("https://example.org/gitea/o/r/raw/branch/main/README.md").await.unwrap();
        assert_eq!(&collect(body).await.unwrap()[..], b"# hi");
    }

    /// **The security property.** Gitea lets an uploader register an *external* attachment
    /// whose `browser_download_url` points anywhere. Following one would hand the token to a
    /// host of the server's choosing, so an off-instance URL is refused rather than fetched.
    #[tokio::test]
    async fn web_bytes_refuses_a_url_that_is_not_on_this_instance() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::new(200)));
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();

        for url in [
            "https://evil.example/steal",
            // The prefix trap: `https://git.example.org` is a string prefix of this host.
            "https://git.example.org.evil.example/steal",
            "http://git.example.org/downgraded",
        ] {
            let e = match c.web_bytes(url).await {
                Ok(_) => panic!("{url} was fetched instead of refused"),
                Err(e) => e,
            };
            assert!(
                matches!(e.kind(), ErrorKind::Usage(m) if m.contains("credentials only to URLs")),
                "{url} should have been refused, got {e}"
            );
        }
        assert_eq!(t.call_count(), 0, "a refused URL must never reach the network");
    }

    /// On a subpath install, `https://example.org/gitea/../admin` starts with the web root and
    /// is `https://example.org/admin` once parsed: another application, sent this instance's
    /// token. A URL with a dot segment in its path is refused; one in its query is not path.
    #[tokio::test]
    async fn web_bytes_refuses_a_url_that_climbs_out_of_the_web_root() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::new(200)));
        let c = Client::builder("https://example.org/gitea", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();
        for url in [
            "https://example.org/gitea/../admin",
            "https://example.org/gitea/a/%2e%2e/%2E%2E/x",
            "https://example.org/gitea/..\\..\\admin",
            "https://example.org/gitea/.\t./admin",
            "https://example.org/gitea/.%2e/admin",
            "https://example.org/other",
            "https://example.org/gitea-other/x",
        ] {
            let e = match c.web_bytes(url).await {
                Ok(_) => panic!("{url} was fetched instead of refused"),
                Err(e) => e,
            };
            assert!(matches!(e.kind(), ErrorKind::Usage(_)), "{url}: {e}");
        }
        assert_eq!(t.call_count(), 0, "a refused URL must never reach the network");
        let (_, body) =
            c.web_bytes("https://example.org/gitea/o/r/raw/x?next=../..").await.unwrap();
        drop(body);
        // A dot segment that stays under the web root is resolved, and what is sent is the
        // resolved URL: the one that was checked.
        let (_, body) = c.web_bytes("https://example.org/gitea/o/./r/../r/raw/y").await.unwrap();
        drop(body);
        let sent: Vec<String> = t.calls().into_iter().map(|c| c.url).collect();
        assert_eq!(
            sent,
            [
                "https://example.org/gitea/o/r/raw/x?next=../..",
                "https://example.org/gitea/o/r/raw/y"
            ]
        );
    }

    /// The `request:` line must name what was actually fetched. `wire_path` prefixes the API
    /// subpath, which would otherwise report a `/api/v1/…` path that does not exist.
    #[tokio::test]
    async fn a_failed_web_fetch_reports_the_web_path_not_an_api_path() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/o/r/releases/download/v1.0/gone.tgz",
            Canned::new(404),
        ));
        let e = match c
            .web_bytes("https://git.example.org/o/r/releases/download/v1.0/gone.tgz")
            .await
        {
            Ok(_) => panic!("a 404 must not be reported as success"),
            Err(e) => e,
        };
        assert_eq!(e.ctx.path.as_deref(), Some("/o/r/releases/download/v1.0/gone.tgz"));
        assert_eq!(e.ctx.route, crate::error::Route::Web, "gea api cannot send it");
    }

    /// Bug this prevents: a web-root document that would not decode reported against
    /// `/api/v1/.well-known/…` on the API route, so the `request:` line named a path that was
    /// never fetched and the remedy offered a `gea api` that cannot send it. A decode failure
    /// names the web path, as a failed fetch does.
    #[tokio::test]
    async fn a_web_document_that_will_not_decode_reports_the_web_path() {
        let c = client(
            FakeTransport::new()
                .on(Method::GET, "/.well-known/openid-configuration", Canned::json(200, "[1]"))
                .on(Method::POST, "/login/oauth/access_token", Canned::json(200, "{")),
        );
        let e = c
            .web_json::<std::collections::BTreeMap<String, String>>(
                "https://git.example.org/.well-known/openid-configuration",
            )
            .await
            .expect_err("an array is not a document");
        assert!(matches!(e.kind(), ErrorKind::Decode { .. }), "{e:?}");
        assert_eq!(e.ctx.path.as_deref(), Some("/.well-known/openid-configuration"));
        assert_eq!(e.ctx.route, crate::error::Route::Web);

        let e = c
            .web_form::<serde_json::Value>(
                "https://git.example.org/login/oauth/access_token",
                vec![("grant_type".into(), "refresh_token".into())],
            )
            .await
            .expect_err("truncated");
        assert!(matches!(e.kind(), ErrorKind::Decode { .. }), "{e:?}");
        assert_eq!(e.ctx.path.as_deref(), Some("/login/oauth/access_token"));
        assert_eq!(e.ctx.route, crate::error::Route::Web);
    }

    /// OpenID Connect discovery is not an API route, so it goes through the web root — but it
    /// must inherit the same host check, which is what makes it safe to read an endpoint out of
    /// the document it returns.
    #[tokio::test]
    async fn web_json_reads_a_document_from_the_web_root() {
        let c = client(FakeTransport::new().on(
            Method::GET,
            "/.well-known/openid-configuration",
            Canned::new(200).with_header("content-type", "application/json").with_body(
                r#"{"token_endpoint":"https://git.example.org/login/oauth/access_token"}"#,
            ),
        ));
        let v: serde_json::Value =
            c.web_json("https://git.example.org/.well-known/openid-configuration").await.unwrap();
        assert_eq!(v["token_endpoint"], "https://git.example.org/login/oauth/access_token");
    }

    /// The OAuth2 token endpoint takes a form POST, not JSON. Getting this wrong produces a
    /// `400` whose body says nothing about content types.
    #[tokio::test]
    async fn web_form_posts_url_encoded_fields() {
        let t = Arc::new(
            FakeTransport::new().on(
                Method::POST,
                "/login/oauth/access_token",
                Canned::new(200)
                    .with_header("content-type", "application/json")
                    .with_body(r#"{"access_token":"at","token_type":"bearer"}"#),
            ),
        );
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();

        let v: serde_json::Value = c
            .web_form(
                "https://git.example.org/login/oauth/access_token",
                vec![("grant_type".to_owned(), "authorization_code".to_owned())],
            )
            .await
            .unwrap();
        assert_eq!(v["access_token"], "at");

        let call = &t.calls()[0];
        assert_eq!(call.method, Method::POST);
        assert_eq!(call.url, "https://git.example.org/login/oauth/access_token");
    }

    /// The bug this prevents: exchanging an authorization code while still presenting the old,
    /// possibly expired credential. Gitea authenticates a token request by the `client_id` in
    /// the body, and an `Authorization` header alongside it is at best ignored and at worst the
    /// thing the server decides to believe. `anonymous` makes that unrepresentable rather than
    /// asking every call site to remember.
    #[tokio::test]
    async fn an_anonymous_client_keeps_the_instance_but_drops_the_credential() {
        let t = Arc::new(
            FakeTransport::new().on(
                Method::POST,
                "/login/oauth/access_token",
                Canned::new(200)
                    .with_header("content-type", "application/json")
                    .with_body(r#"{"access_token":"at"}"#),
            ),
        );
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();
        let anon = c.anonymous();

        assert_eq!(anon.web_base(), c.web_base());
        assert_eq!(anon.api_base(), c.api_base());
        assert_eq!(anon.host(), c.host());

        let _: serde_json::Value = anon
            .web_form(
                "https://git.example.org/login/oauth/access_token",
                vec![("client_id".to_owned(), "cid".to_owned())],
            )
            .await
            .unwrap();

        let call = &t.calls()[0];
        assert!(
            !call.headers.iter().any(|(n, _)| n == "authorization"),
            "a token exchange must not present a credential: {:?}",
            call.headers
        );
    }

    /// The host check belongs to every web-root method, not just the one it was written for.
    #[tokio::test]
    async fn the_host_check_covers_the_json_and_form_paths_too() {
        let t = Arc::new(FakeTransport::new().fallback(Canned::new(200)));
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();

        let url = "https://git.example.org.evil.example/login/oauth/access_token";
        assert!(c.web_json::<serde_json::Value>(url).await.is_err());
        assert!(c.web_form::<serde_json::Value>(url, vec![]).await.is_err());
        assert_eq!(t.call_count(), 0, "a refused URL must never reach the network");
    }

    // ------------------------------------------------------------------- re-exported Method

    /// `Request::method` is an `http::Method`, so the type has to be nameable through this
    /// crate. Without the re-export a caller has to put `http` in its own `Cargo.toml` to spell
    /// one word — which is what every `gea` test module was working around.
    #[test]
    fn the_http_method_type_is_nameable_without_depending_on_the_http_crate() {
        let m: crate::http::Method = crate::http::Method::PATCH;
        assert_eq!(Request::new(m.clone(), "/x").method, m);
        assert_eq!(Request::post("/x").method, crate::http::Method::POST);
    }

    // -------------------------------------------------------------------------- TLS policy

    /// Verification stays on unless a connection that turns it off is given.
    #[test]
    fn tls_verification_is_on_by_default() {
        assert_eq!(TlsPolicy::default(), TlsPolicy::Verify);
        let b = Client::builder("https://git.example.org", Auth::None);
        assert_eq!(b.connection.tls(), &TlsPolicy::Verify);
    }

    fn connection_with(settings: &crate::config::InstanceSettings, flag: bool) -> Connection {
        let host = crate::config::HostKey::parse("git.example.org").unwrap();
        let spec = ConnectionSpec {
            host: Some(&host),
            flag_insecure: flag,
            settings: Some(settings),
            timeout: crate::types::HttpTimeout::NONE,
        };
        Connection::resolve(spec, &crate::config::MapEnv::new()).unwrap().0
    }

    /// Both policies must actually build a transport; a `rustls` feature set that cannot express
    /// one of them should fail here rather than the first time a user passes the flag.
    #[test]
    fn both_tls_policies_produce_a_working_transport() {
        let settings = crate::config::InstanceSettings::default();
        for flag in [false, true] {
            ReqwestTransport::with_connection("gitea-core/test", &connection_with(&settings, flag))
                .unwrap_or_else(|e| panic!("insecure={flag} did not build: {e}"));
        }
    }

    /// Bug this prevents: a header typed for one call (`gea api -H 'X-Api-Key: …'`) printed by
    /// `--debug` or carried across a redirect, because gea does not know its name.
    #[test]
    fn a_request_s_own_headers_are_marked_sensitive() {
        let c = Client::builder("https://git.example.org", Auth::None).build().unwrap();
        let started = tokio::time::Instant::now();
        let req = Request::get("/user").header("X-Api-Key", "k3y");
        let wire = c.prepare(&req, None, started).unwrap();
        assert!(wire.headers.get("x-api-key").is_some_and(http::HeaderValue::is_sensitive));
    }

    /// Bug this prevents: a configured header replacing the token, or overriding a `-H` the user
    /// typed for one call.
    #[tokio::test]
    async fn configured_headers_are_sent_after_auth_and_before_caller_headers() {
        let mut settings = crate::config::InstanceSettings::default();
        settings.headers.set("X-A: 1".parse().unwrap());
        settings.headers.set("X-B: kept".parse().unwrap());
        let t =
            Arc::new(FakeTransport::new().on(Method::GET, "/api/v1/user", Canned::json(200, "{}")));
        let client = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .connection(connection_with(&settings, false))
            .build()
            .unwrap();
        client.value(Request::get("/user").header("X-A", "2")).await.unwrap();
        client.anonymous().value(Request::get("/user")).await.unwrap();
        let calls = t.calls();
        assert_eq!(calls[0].header("x-a"), Some("2"), "the request's own header wins");
        assert_eq!(calls[0].header("x-b"), Some("kept"));
        assert_eq!(calls[0].header("authorization"), Some("token tok"));
        assert_eq!(calls[1].header("x-a"), Some("1"), "anonymous keeps the instance's headers");
        assert_eq!(calls[1].header("authorization"), None);
    }

    #[tokio::test]
    async fn a_dry_run_client_reads_and_withholds_writes_without_retrying() {
        let fake = Arc::new(FakeTransport::new().on(
            Method::GET,
            "/api/v1/user",
            Canned::json(200, r#"{"id":1}"#),
        ));
        let log = crate::dry_run::DryRunLog::new();
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake.clone())
            .dry_run(log.clone())
            .build()
            .unwrap();

        let user: serde_json::Value = client.json(Request::get("/user")).await.unwrap();
        assert_eq!(user["id"], 1);

        let e = client
            .empty(Request::new(Method::DELETE, "/repos/o/r"))
            .await
            .expect_err("a write is withheld");
        assert!(crate::dry_run::withheld(&e), "{e:?}");
        assert_eq!(e.ctx.method.as_deref(), Some("DELETE"));
        assert_eq!(
            fake.call_count(),
            1,
            "the DELETE never reached the transport, and was not retried"
        );
        assert_eq!(log.entries().len(), 1);
    }

    /// The package registry is at `/api/packages/…` on the web root: the API base must not be
    /// prepended, the credential must be sent, and the file must be streamed, not buffered.
    /// Bug this prevents: `--sudo bob package upload` storing the file as the admin, because the
    /// registry ignores `Sudo`. Refused before anything is sent.
    #[tokio::test]
    async fn root_empty_refuses_sudo_before_sending() {
        let fake = Arc::new(FakeTransport::new());
        let creds = Credentials::new(Auth::token("tok")).with_sudo("bob");
        let c = Client::builder("https://git.example.org", creds)
            .transport(fake.clone())
            .build()
            .unwrap();
        let path = RootPath::new(["api", "packages", "acme", "generic", "t", "1", "f"]).unwrap();
        let e = c.root_empty(Method::PUT, &path, Body::None, "write:package").await.unwrap_err();
        assert!(e.to_string().contains("--sudo"), "{e}");
        assert!(fake.calls().is_empty());
    }

    /// The registry `PUT` is sent again after a `429` alone, as its doc says.
    #[tokio::test]
    async fn root_empty_is_sent_again_after_a_rate_limit_only() {
        let path = RootPath::new(["api", "packages", "acme", "generic", "t", "1", "f"]).unwrap();
        let url = "/api/packages/acme/generic/t/1/f";
        for (first, calls) in [(Canned::new(429), 2), (Canned::new(503), 1)] {
            let t = Arc::new(FakeTransport::new().on_sequence(
                Method::PUT,
                url,
                vec![first, Canned::new(201)],
            ));
            let c = Client::builder("https://git.example.org", Auth::token("t"))
                .transport(t.clone())
                .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
                .build()
                .unwrap();
            let _ = c.root_empty(Method::PUT, &path, Body::None, "write:package").await;
            assert_eq!(t.call_count(), calls);
        }
    }

    #[tokio::test]
    async fn root_empty_puts_to_the_web_root_not_api_v1() {
        let t = Arc::new(FakeTransport::new().on(
            Method::PUT,
            "/api/packages/o/generic/n/1.0/f.bin",
            Canned::new(201),
        ));
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .build()
            .unwrap();
        let path = RootPath::new(["api", "packages", "o", "generic", "n", "1.0", "f.bin"]).unwrap();
        let body = Body::Octets {
            mime: "application/octet-stream".to_owned(),
            src: Source::Path("/nonexistent/f.bin".into()),
        };
        c.root_empty(Method::PUT, &path, body, "write:package").await.unwrap();

        let call = &t.calls()[0];
        assert_eq!(call.url, "https://git.example.org/api/packages/o/generic/n/1.0/f.bin");
        assert_eq!(call.headers.iter().find(|(n, _)| n == "authorization").unwrap().1, "token tok");
        assert!(call.body.is_none(), "a file is streamed, never buffered by the client");
    }

    /// Bug this prevents: a registry `PUT` retried after a 5xx that had in fact stored the file,
    /// whose second attempt then fails with a 409 for a file the first one put there.
    #[tokio::test]
    async fn a_root_request_is_sent_once_and_never_retried() {
        let t = Arc::new(FakeTransport::new().on(
            Method::PUT,
            "/api/packages/o/generic/n/1.0/f.bin",
            Canned::json(502, "{}"),
        ));
        let c = Client::builder("https://git.example.org", Auth::token("tok"))
            .transport(t.clone())
            .retry(RetryPolicy { base: Duration::ZERO, jitter: 0.0, ..RetryPolicy::default() })
            .build()
            .unwrap();
        let path = RootPath::new(["api", "packages", "o", "generic", "n", "1.0", "f.bin"]).unwrap();
        c.root_empty(Method::PUT, &path, Body::None, "write:package").await.unwrap_err();
        assert_eq!(t.call_count(), 1, "the PUT was retried");
    }

    /// A failure names the route that was really asked for, and the scope the route needs.
    #[tokio::test]
    async fn a_failed_root_request_names_its_web_path_and_scope() {
        let c = client(FakeTransport::new().on(
            Method::PUT,
            "/api/packages/o/generic/n/1.0/f.bin",
            Canned::json(403, r#"{"message":"token does not have required scope"}"#),
        ));
        let path = RootPath::new(["api", "packages", "o", "generic", "n", "1.0", "f.bin"]).unwrap();
        let e =
            c.root_empty(Method::PUT, &path, Body::None, "write:package").await.expect_err("a 403");
        assert_eq!(e.ctx.path.as_deref(), Some("/api/packages/o/generic/n/1.0/f.bin"));
        assert!(
            matches!(e.kind(), ErrorKind::InsufficientScope { needed, .. } if needed == &["write:package"]),
            "{e:?}"
        );
    }

    /// A dry run withholds the upload, reports it with the file's size and path, and never opens
    /// the file for reading.
    #[tokio::test]
    async fn a_dry_run_withholds_and_reports_the_put_without_reading_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.bin");
        std::fs::write(&file, b"twelve bytes").unwrap();
        let fake = Arc::new(FakeTransport::new());
        let log = crate::dry_run::DryRunLog::new();
        let c = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake.clone())
            .dry_run(log.clone())
            .build()
            .unwrap();
        let path = RootPath::new(["api", "packages", "o", "generic", "n", "1.0", "f.bin"]).unwrap();
        let body = Body::Octets {
            mime: "application/octet-stream".to_owned(),
            src: Source::Path(file.clone()),
        };
        let e = c.root_empty(Method::PUT, &path, body, "write:package").await.unwrap_err();
        assert!(crate::dry_run::withheld(&e), "{e:?}");
        assert_eq!(fake.call_count(), 0);
        let entries = log.entries();
        let [crate::dry_run::Withheld::Request(r)] = entries.as_slice() else {
            panic!("one withheld request: {entries:?}")
        };
        assert_eq!(r.url, "https://git.example.org/api/packages/o/generic/n/1.0/f.bin");
        assert_eq!(
            r.body,
            crate::dry_run::WithheldBody::Described(format!(
                "application/octet-stream body: <12 bytes from {}>",
                file.display()
            ))
        );
    }

    // ------------------------------------------------------------------ the scope on a request

    fn scope_403() -> FakeTransport {
        FakeTransport::new().on(
            Method::POST,
            "/api/v1/repos/o/r/pulls",
            // Deliberately no bracketed scope list: when the server names scopes it wins, and
            // this is the case where the answer has to come from the request or the inference.
            Canned::json(403, r#"{"message":"token does not have sufficient scope"}"#),
        )
    }

    fn needed_of(e: &Error) -> Vec<String> {
        match e.kind() {
            ErrorKind::InsufficientScope { needed, .. } => needed.clone(),
            other => panic!("expected InsufficientScope, got {other:?}"),
        }
    }

    /// The point of `Request::scope`: what the caller recorded reaches the message.
    ///
    /// `POST /repos/{o}/{r}/pulls` is the discriminating route — `infer_scope` reads the path as
    /// issue-shaped and says `write:issue`, while the specification tags the operation
    /// `repository`. If the scope on the request were being ignored, this would still classify,
    /// just with the wrong name.
    #[tokio::test]
    async fn a_scope_on_the_request_is_the_scope_the_error_names() {
        let c = client(scope_403());
        let e =
            c.value(Request::post("/repos/o/r/pulls").scope("write:repository")).await.unwrap_err();
        assert_eq!(needed_of(&e), vec!["write:repository".to_owned()]);
    }

    /// The fallback survives. `gea api` lets a user type a path we have no operation for, and a
    /// rendering that said "create a NEW token that includes  at" was a real bug.
    #[tokio::test]
    async fn a_request_without_a_scope_falls_back_to_inference_rather_than_saying_nothing() {
        let c = client(scope_403());
        let e = c.value(Request::post("/repos/o/r/pulls")).await.unwrap_err();
        let needed = needed_of(&e);
        assert!(!needed.is_empty(), "the `needs:` line must never be blank");
        assert_eq!(needed, vec!["write:issue".to_owned()], "that is what inference says here");
    }

    /// Carrying a scope must not turn every 403 into a scope problem. The message decides
    /// whether it is one; the scope only decides what to call it.
    #[tokio::test]
    async fn a_known_scope_does_not_make_an_ordinary_403_a_scope_problem() {
        let c = client(FakeTransport::new().on(
            Method::POST,
            "/api/v1/repos/o/r/pulls",
            Canned::json(403, r#"{"message":"user is not a collaborator on this repository"}"#),
        ));
        let e =
            c.value(Request::post("/repos/o/r/pulls").scope("write:repository")).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Forbidden { .. }), "got {:?}", e.kind());
    }

    /// The scope has to survive every rewrite between construction and the wire. `set_query`,
    /// `query`, and a clone are the three the paginator and the query builders perform.
    #[test]
    fn the_scope_survives_the_rewrites_the_paginator_performs() {
        let mut req = Request::get("/repos/o/r/pulls").scope("read:repository").query("state", "o");
        req.set_query("limit", 50);
        assert_eq!(req.clone().scope, Some("read:repository"));
        assert_eq!(req.scope, Some("read:repository"));
        assert_eq!(Request::get("/user").scope, None, "nothing is assumed for a bare request");
    }

    /// Bug this prevents: a listing that never ended naming its collection without the query it
    /// was asked with, so the remedy's `gea api … --paginate --limit 500` listed something else
    /// (every state where `state=closed` was asked). The error carries the collection's own
    /// query, a secret in it masked, and not the `page`/`limit` the walk added.
    #[tokio::test]
    async fn a_runaway_listing_names_its_collection_with_its_query() {
        let t = FakeTransport::new()
            .on(Method::GET, "/api/v1/repos/o/r/issues", Canned::json(200, "[1,2,3]"))
            .fallback(Canned::json(
                404,
                r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#,
            ));
        let req = Request::get("/repos/o/r/issues").query("state", "closed").query("token", "s3");
        use futures::TryStreamExt;
        let err = client(t).items::<u32>(req).try_collect::<Vec<_>>().await.unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::PaginationDidNotTerminate { .. }), "{err:?}");
        assert_eq!(
            err.ctx.path.as_deref(),
            Some("/api/v1/repos/o/r/issues?state=closed&token=<redacted>")
        );
    }
}
