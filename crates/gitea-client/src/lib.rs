//! Complete Gitea API client, generated from the OpenAPI specification.
//!
//! # Getting started
//!
//! ```no_run
//! # async fn f() -> gitea_client::Result<()> {
//! use gitea_client::{Api, gitea_core::http::Auth};
//!
//! let api = Api::new(gitea_core::http::Client::new("https://codeberg.org", Auth::token("…"))?);
//! let pr = api.repo().get_pull_request("gitea", "gitea", 1).await?;
//! println!("{}", pr.title);
//! # Ok(()) }
//! ```
//!
//! [`Api`] is a thin borrow-and-dispatch wrapper: `api.repo()` hands back a zero-cost
//! [`ops::Repo`] holding a `&Client`, and every operation in the group hangs off it. One
//! accessor per API group, generated so that a group added upstream cannot be unreachable.
//!
//! # What the generated surface promises
//!
//! **Every generated method is concrete.** No type parameters, no `impl Trait` arguments, no
//! macros with logic. A body is `&gitea_model::CreateIssueOption`; a paginated collection is
//! `ItemStream<T>`; a download is `(Mime, ByteStream)`. All polymorphism lives in hand-written
//! [`gitea_core::http`]. With 506 operations, one generic parameter would monomorphise per
//! operation *and* per call site and make this crate's compile time superlinear in how much code
//! uses it.
#![forbid(unsafe_code)]
// Spec descriptions are prose written for the Swagger UI, not rustdoc. `ir/doc.rs` escapes `[`
// and `]` before emission, but a bare URL in a sentence is not something a generator can rewrite
// without mangling the sentence, and neither is worth failing a published crate's docs build
// over. The fix, if one is ever wanted, belongs in `ir/doc.rs` rather than here.
#![allow(
    rustdoc::broken_intra_doc_links,
    rustdoc::bare_urls,
    reason = "generated docs carry spec prose written for Swagger UI, not rustdoc"
)]

use futures::StreamExt;
use gitea_core::http::{Client, ItemStream, Paging, Request};

pub use gitea_core::{Error, Result};
// Re-exported so that one dependency on `gitea-client` is enough: every method signature names
// a `gitea_model` type, and a caller who cannot spell it cannot use the method.
pub use gitea_core;
pub use gitea_model;

pub mod meta_types;

mod diff_bytes;
mod status_page;

// `#[path]` rather than a `generated/mod.rs` facade: every emitter owns its own subtree of
// `src/generated/`, and `xtask codegen` deletes and rewrites that tree wholesale. A shared
// `generated/mod.rs` would have to be produced by one emitter and edited by the others, which
// is exactly the kind of cross-emitter coupling the IR contract exists to prevent.
#[path = "generated/fields/mod.rs"]
pub mod fields;
#[path = "generated/meta/mod.rs"]
pub mod meta;
#[path = "generated/ops/mod.rs"]
pub mod ops;
#[path = "generated/query/mod.rs"]
pub mod query;
#[path = "generated/spec.rs"]
pub mod spec;

// The version this crate was generated against, at the crate root because every consumer wants
// it (a `User-Agent`, a `--version` line, a bug report) and none of them should have to know
// which generated module it landed in.
pub use spec::{SPEC_SHA256, SPEC_VERSION};

/// The typed API surface: one accessor per operation group.
///
/// Deliberately thin — a `Client` and nothing else. Everything interesting (auth, retry,
/// pagination, error classification) is in the `Client`; everything typed is generated. The
/// group accessors themselves are generated too, in `ops/mod.rs`, because a hand-written list of
/// seventeen of them is a list that silently goes stale: a group added upstream would arrive with
/// no way to reach it and nothing would fail.
///
/// `Api` borrows nothing and owns one `Arc` internally, so cloning it is cheap and the group
/// structs it hands out are plain `&Client` wrappers.
#[derive(Debug, Clone)]
pub struct Api {
    client: Client,
}

/// Hand the specification's route templates to the error classifier, so a 404 names its missing
/// thing from the route it matched, exactly, rather than from the words of its path. Once per
/// process; later calls do nothing. [`Api::new`] calls it; a caller that sends through a bare
/// [`Client`] calls it too.
pub fn register_routes() {
    gitea_core::error::classify::register_routes(
        meta::OPS.iter().map(|op| (op.method, op.path, op.body.is_some())),
    );
}

impl Api {
    pub fn new(client: Client) -> Self {
        register_routes();
        Self { client }
    }

    /// The underlying client, for the runtime concerns no generated method exposes: `raw` for
    /// `-i/--include`, `value` for an untyped call, `capabilities`.
    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn into_client(self) -> Client {
        self.client
    }
}

impl From<Client> for Api {
    fn from(client: Client) -> Self {
        Self::new(client)
    }
}

// ------------------------------------------------------------- support for the generated methods
//
// Three helpers the generated code calls. They are hand-written and live here rather than being
// emitted, because they are *behaviour* rather than a rendering of the IR — and a bug in one of
// them should be fixable by editing one function instead of by re-running the generator.

/// Collect a `text/plain` or `text/html` response into a `String`.
///
/// Lossy on purpose. `GET /repos/{o}/{r}/pulls/{i}.diff` is declared `text/plain` and can
/// perfectly well contain a binary file's bytes; failing the whole command with a UTF-8 error
/// would be worse than a replacement character in a hunk nobody was going to read.
pub(crate) async fn text(client: &Client, req: Request) -> Result<String> {
    Ok(String::from_utf8_lossy(&body_bytes(client, req).await?).into_owned())
}

/// Collect a response body as the bytes that arrived: [`text`] without the decoding, for a
/// caller that must hand the body on unchanged (a patch for `git am`; see [`diff_bytes`]).
pub(crate) async fn body_bytes(client: &Client, req: Request) -> Result<Vec<u8>> {
    // An API answer: a redirect target's page in its place is refused, not handed on as the
    // body.
    let (_, mut body) = client.api_bytes(req).await?;
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = body.next().await {
        buf.extend_from_slice(&chunk?);
    }
    Ok(buf)
}

/// Walk the collection `req` builds, with `Client::items`.
///
/// The request is built by a closure because building it can fail before anything is sent — a
/// path value [`encode::seg`] refuses — and a stream method has no `Result` to return that
/// through; the stream yields the error as its one item instead.
///
/// The page parameter is dropped: the paginator owns it, and a value left over from a query
/// struct would make the walk start at page 5 and then continue at page 2 — silently skipping and
/// then repeating items. A caller who wants one specific page wants the `_page` method.
///
/// [`encode::seg`]: gitea_core::http::encode::seg
pub(crate) fn items<T: serde::de::DeserializeOwned + Send + 'static>(
    client: &Client,
    page_param: &str,
    req: impl FnOnce() -> Result<Request>,
) -> ItemStream<T> {
    match req() {
        Ok(mut req) => {
            req.query.retain(|(k, _)| k.as_ref() != page_param);
            client.items(req)
        }
        Err(e) => ItemStream::failed(e),
    }
}

/// Apply a [`Paging`] to a single-page request.
///
/// Both fields reach the wire, as the one page size that satisfies them: `per_page` is the page
/// size asked for, and `limit` — a cap on items across *all* pages — can only mean "do not send
/// me more than this", so it lowers the page size rather than being silently ignored or
/// truncating a page whose `PageInfo` would then disagree with it.
///
/// Unlike `Client::items`, this does **not** clamp against `max_response_items`: that costs a
/// `/settings/api` round trip, and it exists to disambiguate a short page — which a caller
/// reading `PageInfo` itself does not need.
pub(crate) fn page_request(mut req: Request, paging: Paging) -> Request {
    let per_page = match (paging.per_page, paging.limit) {
        (Some(p), Some(l)) => Some(p.min(u32::try_from(l).unwrap_or(u32::MAX))),
        (Some(p), None) => Some(p),
        (None, Some(l)) => Some(u32::try_from(l).unwrap_or(u32::MAX)),
        (None, None) => None,
    };
    if let Some(n) = per_page {
        // Zero would ask for an empty page, which no caller means by `--limit 0`.
        req.set_query("limit", n.max(1));
    }
    req
}

#[cfg(test)]
mod route_tests {
    use gitea_core::error::ErrorKind;
    use gitea_core::error::classify::{ClassifyCtx, RepoProbe, classify};

    /// Bug this prevents: `/pulls/5.diff` matching `/pulls/{index}` and `/pulls/{index}.{diffType}`
    /// equally, so which named it depended on the order the routes were registered in. With the
    /// client's own order, the diff route wins.
    #[test]
    fn a_diff_route_beats_the_plain_one_in_the_clients_own_order() {
        super::register_routes();
        let path = "/api/v1/repos/o/r/pulls/5.diff";
        let ctx = ClassifyCtx {
            host: "h".into(),
            method: "GET".into(),
            path: path.into(),
            repo_probe: RepoProbe::Exists,
            ..ClassifyCtx::default()
        };
        let headers = reqwest::header::HeaderMap::new();
        // Gitea's own 404, as only that is a missing object.
        match classify(
            404,
            &headers,
            br#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
            &ctx,
        ) {
            ErrorKind::ResourceNotFound { id, .. } => assert_eq!(id, "5"),
            other => panic!("{other:?}"),
        }
    }
}
