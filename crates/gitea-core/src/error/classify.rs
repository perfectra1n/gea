//! HTTP status + body → [`ErrorKind`].
//!
//! # Never swallow a server message
//!
//! Gitea's error bodies come in at least four shapes, and which one you get depends on the
//! handler rather than on the status code:
//!
//! ```text
//! {"message": "…", "url": "…"}                   the APIError shape, most common
//! {"errors": ["…", "…"]}                          bulk validation
//! {"title": ["can't be blank"], "body": [ … ]}    a field map
//! <html>…</html>                                  the route does not exist at all
//! ```
//!
//! [`parse_body`] tries all of them, and when none matches it keeps the raw bytes so the
//! renderer can print them verbatim under `server says:`. That fallback is not a nicety. `tea`'s
//! single worst UX bug is printing `failed to merge PR, is it still open?` for *every* merge
//! refusal while discarding the server's actual reason — which might have been "the base branch
//! has protected-branch checks pending" or "you are not a reviewer". A message we do not
//! understand is still the only person in the conversation who knows what went wrong.
//!
//! The shapes **mix**, which is the part that is easy to get wrong. `PUT /repos/{o}/{r}/topics`
//! answers a bad topic name with
//!
//! ```text
//! {"invalidTopics": ["Bad Topic"], "message": "Topic names are invalid"}
//! ```
//!
//! — an envelope *and* a field map in one object. Recognising `message` and stopping there
//! leaves the user with "the server rejected the values in this request" and no idea which
//! value, which is the same bug as `tea`'s wearing a better hat. So the field-map pass runs in
//! two modes: on its own when the body has no envelope keys at all, and **alongside** an
//! envelope, harvesting only the keys the envelope does not claim. `invalidTopics` survives
//! either way.
//!
//! # 405 is a refusal at least as often as it is a missing route
//!
//! `405 Method Not Allowed` reads like "this instance has a different API shape", and sometimes
//! it is. But Gitea also answers a *refused operation* with it: `PUT /pulls/{n}/merge` on a
//! closed, draft, behind-its-base, or check-blocked pull request is a 405 whose body says
//! exactly which. Mapping every 405 to [`ErrorKind::RouteNotFound`] throws that body away by
//! construction — the variant has nowhere to put it. So a 405 that carries a readable message
//! becomes [`ErrorKind::StateConflict`], which prints it; only an HTML or empty-bodied 405 is
//! read as a missing route, the same test `classify_404` already applies.
//!
//! # The 404 problem
//!
//! A `404` from this API is genuinely ambiguous, and the three explanations have nothing in
//! common: the inner resource is missing, the repository is missing (or private, or on another
//! host), or the *endpoint* does not exist on this instance. Guessing wrong sends the user to
//! debug the wrong thing. So classification takes a [`RepoProbe`] result: the client fires one
//! cheap `GET /repos/{owner}/{repo}` before classifying, which collapses the first two cases
//! into a definite answer, and an HTML body or an unrecognised route root identifies the third.
//!
//! There is a **fourth** case, and it looks like the first until you notice the path. A 404 on a
//! *collection* — `POST /repos/{o}/{r}/pulls` — names no object, so no object in it can be the
//! one that is missing: what 404'd is something the request *referred to*, which for a
//! `pr create` is the head branch. `resource_of` returns an empty identifier there, and reading
//! that as an object is what produced "that pull request does not exist … the identifier is what
//! is wrong" for a user who was creating one, alongside an invitation to go and list the pull
//! requests. The identifier stays empty and the renderer reports the collection.
//!
//! Which is also where the rule at the top of this module bit hardest for longest. Gitea
//! answers exactly that request with
//!
//! ```text
//! ["could not find 'no-such-branch' to be a commit, branch or tag…"]
//! ```
//!
//! — a bare array, the third body shape, and the only thing in the whole response that knows what
//! went wrong. It was discarded **by construction**: neither [`ErrorKind::ResourceNotFound`] nor
//! [`ErrorKind::RepoNotFound`] had a field to put it in. Both do now, filled by
//! `not_found_message`, which drops a body only when it restates the status code — so
//! `server says: Not Found` never takes up a line and `could not find 'no-such-branch'…` always
//! does.

use http::HeaderMap;

use super::{ErrorKind, FieldError, Resource};
use crate::types::RepoSlug;
use crate::types::scope::{Access, Scope};

/// How much of an unparseable body to keep. Enough to recognise a Go panic or an nginx error
/// page; not enough to fill a terminal with a minified HTML document.
const EXCERPT: usize = 400;

/// The outcome of the one cheap `GET /repos/{owner}/{repo}` probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoProbe {
    /// Not asked — probing was disabled, or the probe itself failed. Classification then has to
    /// fall back to the honest, ambiguous message, and — this is the part that is easy to lose —
    /// it must say the repository was *not checked* rather than that it was not found. That is
    /// what [`ErrorKind::RepoNotFound::probed`] carries; collapsing this into
    /// [`RepoProbe::Missing`] made the two produce identical wording, so a never-checked 404
    /// claimed knowledge nobody had.
    #[default]
    NotAttempted,
    /// The repository is there, so only the inner resource is missing.
    Exists,
    /// The repository 404s too.
    Missing,
}

/// What credential a request presented, as a `401` is read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Presented {
    /// None: a `401` asks to log in.
    #[default]
    Nothing,
    /// A token, an OAuth session or an SSH signature: a `401` rejects it.
    Token,
    /// A login and password (HTTP Basic), with a two-factor code when `with_otp`. Gitea's
    /// refusals of a password are told apart, each its own reason; a `401` that is otherwise
    /// Gitea's (a JSON message, no challenge) is the login and password not accepted, never a
    /// token's rejection, whose advice (make a new token) is no way out. Another, a proxy's, is
    /// read as for a token.
    Password { with_otp: bool },
}

/// Gitea's refusal of a password (`services/auth/basic.go`), told apart by its message: a
/// security key enrolled, two-factor codes locked, or the code refused. A code refused when
/// none was sent is the code being asked for ([`ErrorKind::TwoFactorRequired`]).
fn password_refusal(status: u16, body: &[u8], with_otp: bool, host: &str) -> Option<ErrorKind> {
    if !matches!(status, 400 | 401 | 403) {
        return None;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    let reason = if text.contains("not allowed while webauthn enrolled") {
        super::BasicRefusal::WebAuthnEnrolled
    } else if text.contains("too many failed otp attempts") {
        super::BasicRefusal::TooManyOtpAttempts
    } else if text.contains("invalid provided otp") {
        if !with_otp {
            return Some(ErrorKind::TwoFactorRequired { host: host.to_owned() });
        }
        super::BasicRefusal::InvalidOtp
    } else {
        return None;
    };
    Some(ErrorKind::BasicAuthRefused { host: host.to_owned(), reason })
}

/// Everything classification needs that is not in the response itself.
#[derive(Debug, Clone, Default)]
pub struct ClassifyCtx {
    pub host: String,
    pub method: String,
    /// The request path. `/api/v1` is stripped if present, so callers may pass either form.
    pub path: String,
    /// What credential the request presented. Decides a `401` between `NotAuthenticated`,
    /// `TokenRejected` and a password refused, which have completely different remedies.
    pub presented: Presented,
    pub login: Option<String>,
    /// The scope the operation is documented to need — `OpMeta::scope` from the generated
    /// client, which codegen derives from the spec's `tags[0]` plus the HTTP method. Set it with
    /// [`ClassifyCtx::with_op_scope`]; when it is empty, [`infer_scope`] re-derives the same rule
    /// from the method and path, which agrees with codegen for every ordinary route and guesses
    /// for the odd ones.
    ///
    /// This names the scope in an `InsufficientScope` message. It deliberately does **not**
    /// decide whether a 403 *is* a scope problem — see the 403 arm of [`classify`].
    pub needed_scope: Vec<String>,
    /// The token's actual scopes, if they are somehow known. Gitea does not report them, so
    /// this is almost always `None` and the renderer says so instead of guessing.
    pub have_scopes: Option<Vec<String>>,
    /// Where to create a token. `{web_base}/user/settings/applications`.
    pub settings_url: String,
    /// From `/version`, for a `RouteNotFound` message. Display only.
    pub instance: Option<String>,
    pub repo_probe: RepoProbe,
    /// What the probe of the user, organization or team a 404's route goes past found
    /// ([`holder_probe_target`]); `NotAttempted` names the route, never the holder.
    pub holder_probe: RepoProbe,
    /// What was being uploaded, for a `413`.
    pub uploading: Option<String>,
    /// The route table to name a missing thing by; `None` is the one the client registered
    /// ([`register_routes`]). A test passes its own, so what it classifies never depends on
    /// what else in the process registered first.
    pub routes: Option<&'static RouteTable>,
    /// The request went to a web route (a release asset, an attachment), not the API: Gitea
    /// answers those in its web context's own words.
    pub web: bool,
}

impl ClassifyCtx {
    /// Record the scope codegen says this operation needs.
    ///
    /// Takes `Option<&str>` because that is exactly the shape of `OpMeta::scope` in the generated
    /// client (`Option<&'static str>`), so the call site is `cctx.with_op_scope(meta.scope)` with
    /// no massaging and no `unwrap_or_default`. `None` and `Some("")` both leave the field empty,
    /// which falls back to [`infer_scope`].
    #[must_use]
    pub fn with_op_scope(mut self, scope: Option<&str>) -> Self {
        self.needed_scope = scope
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| vec![s.to_owned()])
            .unwrap_or_default();
        self
    }

    /// The scope to *name* in a message: what was recorded, or the inference when nothing was.
    ///
    /// Never empty for a route this client knows how to call, so the `needs:` line in an
    /// `InsufficientScope` rendering is never blank.
    pub fn scope_to_name(&self) -> Vec<String> {
        if !self.needed_scope.is_empty() {
            return self.needed_scope.clone();
        }
        infer_scope(&self.method, &self.path).into_iter().map(|s| s.to_string()).collect()
    }
}

/// A Gitea error body, in whatever shape it arrived.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerBody {
    pub message: Option<String>,
    pub errors: Vec<String>,
    pub fields: Vec<FieldError>,
    /// The body as text, clipped. Always populated, because this is the fallback that keeps the
    /// promise in the module comment.
    pub raw: String,
    pub is_html: bool,
}

impl ServerBody {
    /// The best single sentence available, preferring the most structured source.
    ///
    /// Returns the raw excerpt rather than an empty string when nothing parsed. The renderer
    /// prints this under `server says:` and an empty line there means we threw information away.
    pub fn best_message(&self) -> String {
        if let Some(m) = self.message.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
            return m.to_owned();
        }
        if !self.errors.is_empty() {
            return self.errors.join("; ");
        }
        if !self.fields.is_empty() {
            return self
                .fields
                .iter()
                .map(|f| match &f.field {
                    Some(name) => format!("{name}: {}", f.message),
                    None => f.message.clone(),
                })
                .collect::<Vec<_>>()
                .join("; ");
        }
        // Last resort: whatever bytes arrived. An HTML page is not worth quoting at a user.
        if self.is_html { String::new() } else { self.raw.clone() }
    }

    pub fn is_empty(&self) -> bool {
        self.message.is_none() && self.errors.is_empty() && self.fields.is_empty()
    }
}

/// Parse an error body, trying every shape Gitea uses.
pub fn parse_body(headers: &HeaderMap, body: &[u8]) -> ServerBody {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_html = content_type.contains("text/html")
        || trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<!doctype")
        || trimmed.starts_with("<html");

    let mut out = ServerBody { raw: clip(trimmed), is_html, ..ServerBody::default() };

    let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return out;
    };
    let serde_json::Value::Object(map) = v else {
        // A bare JSON string or array. `["a","b"]` does occur.
        if let serde_json::Value::Array(items) = v {
            out.errors = items.iter().filter_map(as_message).collect();
        } else if let serde_json::Value::String(s) = v {
            out.message = Some(s);
        }
        return out;
    };

    // Shape 1: {"message": "…"}.
    if let Some(m) = map.get("message").and_then(as_message) {
        out.message = Some(m);
    }
    // Gitea occasionally uses `error` or `error_description` (the OAuth handlers do).
    if out.message.is_none() {
        out.message =
            map.get("error_description").or_else(|| map.get("error")).and_then(as_message);
    }

    // Shape 2: {"errors": […]}. Items may be strings, or objects with `message`/`field`.
    if let Some(serde_json::Value::Array(items)) = map.get("errors") {
        for item in items {
            match item {
                serde_json::Value::Object(o) => {
                    let message =
                        o.get("message").and_then(as_message).unwrap_or_else(|| item.to_string());
                    let field = o.get("field").or_else(|| o.get("resource")).and_then(as_message);
                    match field {
                        Some(f) => out.fields.push(FieldError { field: Some(f), message }),
                        None => out.errors.push(message),
                    }
                }
                other => {
                    if let Some(m) = as_message(other) {
                        out.errors.push(m);
                    }
                }
            }
        }
    }

    // Shape 3: a field map. Two modes, because the shapes mix.
    //
    // *Strict*, when nothing envelope-shaped was found: every key must be a field, so a single
    // unusable value disqualifies the whole reading. Being conservative here is what stops
    // `{"message": "..."}` being reported as a complaint about a field called `message`.
    //
    // *Supplementary*, when an envelope was found: the envelope keys are skipped rather than
    // treated as disqualifying, and whatever else is there is harvested. This is the case that
    // `PUT /repos/{o}/{r}/topics` needs — `{"invalidTopics": [...], "message": "..."}` is both
    // shapes at once, and stopping at `message` loses the only part that names the bad value.
    let strict = out.is_empty();
    let mut fields = Vec::new();
    let mut plausible = !map.is_empty();
    for (k, v) in &map {
        if ENVELOPE.contains(&k.as_str()) {
            if strict {
                plausible = false;
                break;
            }
            continue;
        }
        match v {
            serde_json::Value::String(s) if !s.trim().is_empty() => {
                fields.push(FieldError { field: Some(k.clone()), message: s.trim().to_owned() })
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    if let Some(m) = as_message(item) {
                        fields.push(FieldError { field: Some(k.clone()), message: m });
                    }
                }
            }
            // A nested object, a bool, a number, a null. In strict mode that means this is not a
            // field map at all; alongside an envelope it just means this one key is not a
            // complaint, and the rest still are.
            _ => {
                if strict {
                    plausible = false;
                    break;
                }
            }
        }
    }
    if plausible && !fields.is_empty() {
        out.fields = fields;
    }

    out
}

/// Keys that belong to the error *envelope* rather than to the request, and so are never read as
/// field complaints. `url` and `documentation_url` are pointers back at the API docs; the rest
/// carry the message itself.
const ENVELOPE: &[&str] =
    &["message", "errors", "url", "error", "error_description", "documentation_url"];

fn as_message(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn clip(s: &str) -> String {
    // Masked before it is cut: in half a secret nothing says that it is one.
    let s = crate::http::redact::secrets_in_json_text(s);
    let s = &*crate::http::redact::urls_in_text(&s);
    if s.chars().count() <= EXCERPT {
        return s.to_owned();
    }
    let head: String = s.chars().take(EXCERPT).collect();
    format!("{head}…")
}

/// Classify a non-2xx response.
pub fn classify(status: u16, headers: &HeaderMap, body: &[u8], ctx: &ClassifyCtx) -> ErrorKind {
    let sb = parse_body(headers, body);
    let msg = sb.best_message();
    let path = api_path(&ctx.path);

    // A password's refusals, whatever the status Gitea gave them, come before the rest.
    if let Presented::Password { with_otp } = ctx.presented
        && let Some(kind) = password_refusal(status, body, with_otp, &ctx.host)
    {
        return kind;
    }

    match status {
        // 400: the server could not make sense of the request. Reported as `Validation`
        // because that is the shape of the remedy — fix a value and try again — even though the
        // complaint is about the request rather than a named field.
        400 => ErrorKind::Validation {
            fields: sb.fields.clone(),
            server_message: validation_message(&sb, &msg),
        },

        401 => {
            // A 2FA-enabled account gets a 401 that says so. Treating it as a rejected token
            // would send the user to regenerate a perfectly good credential. Not for a password:
            // Gitea's words for its codes were read above ([`password_refusal`]), and a refusal
            // naming a login that holds "otp" (`hotpink`) asks for no code.
            if !matches!(ctx.presented, Presented::Password { .. }) && mentions_two_factor(&msg) {
                return ErrorKind::TwoFactorRequired { host: ctx.host.clone() };
            }
            // Gitea's own refusal of a credential is a JSON message with no challenge; a proxy
            // in front of it answers with a page, or a `WWW-Authenticate` of its own.
            let gitea_refused = sb.message.is_some()
                && !sb.is_html
                && !headers.contains_key(http::header::WWW_AUTHENTICATE);
            match ctx.presented {
                Presented::Password { .. } if gitea_refused => ErrorKind::BasicAuthRefused {
                    host: ctx.host.clone(),
                    reason: super::BasicRefusal::WrongPassword,
                },
                Presented::Token | Presented::Password { .. } => ErrorKind::TokenRejected {
                    host: ctx.host.clone(),
                    login: ctx.login.clone(),
                    settings_url: ctx.settings_url.clone(),
                },
                Presented::Nothing => ErrorKind::NotAuthenticated { host: ctx.host.clone() },
            }
        }

        403 => {
            // Prefer scopes the server named — Gitea's own message often spells them out as
            // `required scope(s): [write:issue]`, which beats any inference we could make.
            let named = scopes_in_message(&msg);

            // **The message decides whether this is a scope problem; `needed_scope` only decides
            // what to call it.** Every operation needs some scope, so once `needed_scope` is
            // populated — which is the whole point of wiring `OpMeta::scope` through — treating a
            // known scope as evidence would report "user is not a collaborator on this
            // repository" as a missing scope and send the user to mint a token that changes
            // nothing.
            if named.is_empty() && !looks_like_scope_problem(&msg) {
                // A 403 that is not about scopes: not a collaborator, org membership required,
                // the instance forbids the action outright. The server message is the whole
                // value here, which is why it is carried verbatim.
                return ErrorKind::Forbidden { server_message: msg };
            }

            // Naming, best source first: what the server said, then the scope codegen recorded
            // for this operation, then inference from the method and path. The last is a guess
            // and the first two are not, which is why it is last.
            let needed = if named.is_empty() { ctx.scope_to_name() } else { named };

            ErrorKind::InsufficientScope {
                host: ctx.host.clone(),
                needed,
                have: ctx.have_scopes.clone(),
                settings_url: ctx.settings_url.clone(),
            }
        }

        // Something before Gitea (a proxy, a load balancer) answering with a 404 of its own says
        // nothing about the object: read as Gitea's, a deletion would call it already gone.
        // Gitea's router answers a route it has not got itself, in Go's plain text
        // (`http.NotFound`, routers/init.go): a missing endpoint, as an HTML page is.
        404 if body.trim_ascii() == b"404 page not found" => ErrorKind::RouteNotFound {
            method: ctx.method.clone(),
            path: path.clone(),
            instance: ctx.instance.clone(),
        },
        // The API's rule alone: Gitea's web routes answer a request that does not ask for HTML
        // in plain text (`Not found.`, `notFoundInternal` in services/context/context_response.go;
        // `Not Found` from `http.Error`).
        404 if !ctx.web && !sb.is_html && !is_giteas_own_404(&ctx.method, body, &path) => {
            ErrorKind::UnexpectedStatus { status, body_excerpt: sb.raw.clone() }
        }
        404 => classify_404(&sb, &path, ctx),

        // 405 reads like "this path exists but not with this method", and sometimes that is what
        // it is. But Gitea answers a refused *operation* with it too — merging a closed or
        // un-mergeable pull request is a 405 whose body says which — and `RouteNotFound` has
        // nowhere to put a message, so reading every 405 that way discards the only useful part
        // of the response. The body decides: words mean a refusal, an HTML page or silence means
        // the route really is absent.
        405 => {
            if sb.is_html || msg.trim().is_empty() {
                ErrorKind::RouteNotFound {
                    method: ctx.method.clone(),
                    path: path.clone(),
                    instance: ctx.instance.clone(),
                }
            } else {
                let (kind, id) = named_resource(routes_of(ctx), &path);
                ErrorKind::StateConflict {
                    resource: (!id.is_empty()).then(|| format!("{kind} {id}")),
                    // A 405 never states the state; the message does, in prose.
                    state: None,
                    server_message: msg,
                }
            }
        }

        409 => ErrorKind::Conflict { server_message: msg },

        // 413 is Gitea's quota response. Quotas count LFS objects, packages, and release
        // assets together, so "the repository is small" is not a contradiction.
        413 => ErrorKind::QuotaExceeded { server_message: msg, uploading: ctx.uploading.clone() },

        422 => ErrorKind::Validation {
            fields: sb.fields.clone(),
            server_message: validation_message(&sb, &msg),
        },

        423 => ErrorKind::Archived {
            slug: repo_slug_of(&path).unwrap_or_default(),
            host: ctx.host.clone(),
        },

        429 => ErrorKind::RateLimited {
            host: ctx.host.clone(),
            retry_after: headers
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(crate::http::retry::retry_after),
        },

        500..=599 => ErrorKind::ServerError { status, server_message: msg },

        _ => ErrorKind::UnexpectedStatus {
            status,
            body_excerpt: if msg.is_empty() { sb.raw.clone() } else { msg },
        },
    }
}

fn non_empty(s: &str) -> Option<String> {
    (!s.trim().is_empty()).then(|| s.to_owned())
}

/// The `server says:` line for a validation failure, or `None` when it would only repeat the
/// per-field facts printed directly above it.
///
/// This is the one place it is safe to drop part of a server message, and only because every
/// word of it is already on screen: [`ServerBody::best_message`] falls back to joining the field
/// map, so a pure shape-3 body would otherwise print `title: can't be blank` as a fact and then
/// `server says: title: can't be blank` underneath. Anything the fields do *not* already say —
/// a `message`, an `errors` array, an unparseable body — still goes through verbatim.
fn validation_message(sb: &ServerBody, msg: &str) -> Option<String> {
    if sb.message.is_none() && sb.errors.is_empty() && !sb.fields.is_empty() {
        return None;
    }
    non_empty(msg)
}

/// `(Resource::PullRequest, "4212")` for `/repos/o/r/pulls/4212/merge`.
///
/// The same walk [`classify_404`] uses to name a missing object, reused to name the object an
/// operation was refused on. Returns an empty id when the path names no identifiable thing.
fn named_resource(routes: Option<&RouteTable>, path: &str) -> (Resource, String) {
    let segs: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let (kind, id, _) = name_path(routes, &segs, "GET");
    (kind, id)
}

/// The `server says:` line for a 404, or `None` when the body only restated the status.
///
/// The counterpart of [`validation_message`], and it exists for the same narrow reason: a
/// message is dropped only when printing it would add a line that says "404" a second time.
/// Gitea's generic miss is `{"message": "The target couldn't be found."}`, which is the status
/// code in a sentence; its *specific* misses are the whole diagnosis —
/// `["could not find 'no-such-branch' to be a commit, branch or tag …"]` names the branch that a
/// `pr create` was missing, and nothing else in the response does.
///
/// The test is an exact match on the whole flattened message, never a substring: "could not
/// find …" contains "not found"'s words and must survive.
fn not_found_message(sb: &ServerBody) -> Option<String> {
    let msg = sb.best_message();
    let msg = msg.trim();
    if msg.is_empty() {
        return None;
    }
    let flat: String = msg
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || c.is_ascii_whitespace())
        .collect();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    // Nothing but punctuation survived, so the "message" was an empty envelope — `{}` or `[]`,
    // which `best_message` hands back verbatim as the last-resort raw excerpt.
    if flat.is_empty() {
        return None;
    }
    const RESTATES_THE_STATUS: &[&str] = &[
        "null",
        "not found",
        "notfound",
        "404",
        "404 not found",
        "page not found",
        "the target couldnt be found",
        "the target could not be found",
        "object does not exist",
        "resource not found",
    ];
    if RESTATES_THE_STATUS.contains(&flat.as_str()) {
        return None;
    }
    Some(msg.to_owned())
}

/// Whether a non-HTML 404 is Gitea's own answer, by what only Gitea puts in one.
///
/// - Its API's `APIError`: a `message` with the `url` of its API docs, which Gitea sets to
///   `{ROOT_URL}api/swagger` whatever the configuration (`APIErrorNotFound`,
///   services/context/api.go; `loadAPIFrom`, modules/setting/api.go). A gateway's own JSON 404
///   (Kong's `{"message": "no Route matched with those values"}`) has no such `url`.
/// - `errors`, the list of reasons older releases added.
/// - The one `error` a handler answers with (`Generate`, routers/api/v1/repo/repo.go):
///   `request owner `…` does not exist`.
/// - No body: a block check's "not blocked" (`GET /user/blocks/{name}`,
///   `GET /orgs/{org}/blocks/{name}`), and any answer to `HEAD`, which has no body.
pub(crate) fn is_giteas_own_404(method: &str, body: &[u8], path: &str) -> bool {
    let body = body.trim_ascii();
    if body.is_empty() {
        if method.eq_ignore_ascii_case("HEAD") {
            return true;
        }
        let segs: Vec<&str> = path.trim_matches('/').split('/').collect();
        return matches!(segs.as_slice(), ["user", "blocks", _] | ["orgs", _, "blocks", _]);
    }
    is_giteas_own_error(body)
}

/// Whether `body` is an error in Gitea's own JSON, by what only Gitea puts in one (see
/// [`is_giteas_own_404`]): a `message` with the `url` of its API docs, `errors`, or the one
/// handler's `error`.
pub(crate) fn is_giteas_own_error(body: &[u8]) -> bool {
    let Ok(serde_json::Value::Object(map)) =
        serde_json::from_slice::<serde_json::Value>(body.trim_ascii())
    else {
        return false;
    };
    let docs = map
        .get("url")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|u| u.trim_end_matches('/').ends_with("/api/swagger"));
    let owner = map
        .get("error")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|e| e.starts_with("request owner `"));
    (map.contains_key("message") && docs) || map.contains_key("errors") || owner
}

fn classify_404(sb: &ServerBody, path: &str, ctx: &ClassifyCtx) -> ErrorKind {
    // An HTML body means we hit the web router, not the API router: this instance has no such
    // endpoint. That is an *older Gitea*, not a missing object, and the remedy is completely
    // different — which is why it must not be reported as a missing resource.
    if sb.is_html {
        return ErrorKind::RouteNotFound {
            method: ctx.method.clone(),
            path: path.to_owned(),
            instance: ctx.instance.clone(),
        };
    }

    let segs: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let Some(root) = segs.first() else {
        return ErrorKind::RouteNotFound {
            method: ctx.method.clone(),
            path: path.to_owned(),
            instance: ctx.instance.clone(),
        };
    };

    // A path root we do not recognise cannot be a missing object, because we would not have
    // generated a call to it.
    if !KNOWN_ROOTS.contains(root) {
        return ErrorKind::RouteNotFound {
            method: ctx.method.clone(),
            path: path.to_owned(),
            instance: ctx.instance.clone(),
        };
    }

    let server_message = not_found_message(sb);

    if *root == "repos" && segs.len() >= 3 {
        let slug = format!("{}/{}", segs[1], segs[2]);
        // `/repos/{owner}/{repo}` itself: nothing inner to blame. No probe was fired for this
        // path — probing would only repeat the request that just failed — but the request *is*
        // the probe, and it 404'd, so the repository's absence is established rather than
        // assumed.
        if segs.len() == 3 {
            return ErrorKind::RepoNotFound {
                slug,
                host: ctx.host.clone(),
                login: ctx.login.clone(),
                probed: true,
                server_message,
            };
        }
        return match ctx.repo_probe {
            // The probe settled it: the repository is there, so only the inner thing is gone.
            //
            // *Unless the path never named one.* `resource_of(["pulls"])` returns an empty id,
            // because `POST /repos/{o}/{r}/pulls` ends on the collection — there is no
            // identifier in it to be wrong about. Carrying that empty id through as though it
            // were an object is what told a user creating a pull request that "that pull request
            // does not exist … the identifier is what is wrong", and sent them to
            // `gea pr list --state all` to look for the thing they were trying to make. The id
            // is left empty on purpose and the renderer reports the collection; `RouteNotFound`
            // would be wrong in the other direction, since both the repository and the endpoint
            // demonstrably exist.
            RepoProbe::Exists => {
                let (kind, id, _) = name_path(routes_of(ctx), &segs, &ctx.method);
                ErrorKind::ResourceNotFound {
                    kind,
                    id,
                    slug: Some(RepoSlug::new(segs[1], segs[2])),
                    org: None,
                    server_message,
                }
            }
            // The probe 404'd too: the repository really is unreachable, ambiguously between
            // missing, private, and wrong host, and the message names all three.
            RepoProbe::Missing => ErrorKind::RepoNotFound {
                slug,
                host: ctx.host.clone(),
                login: ctx.login.clone(),
                probed: true,
                server_message,
            },
            // Nobody asked. These used to be the same variant *and* the same wording, so a 404
            // whose repository was never checked still announced "could not find the repository
            // perf3ct/gea" — an assertion on no evidence, which `server_message` then made
            // visibly wrong by printing the server's contradicting sentence underneath it. The
            // variant is the same; `probed: false` is what stops the renderer claiming the
            // check happened.
            RepoProbe::NotAttempted => ErrorKind::RepoNotFound {
                slug,
                host: ctx.host.clone(),
                login: ctx.login.clone(),
                probed: false,
                server_message,
            },
        };
    }

    // The root is a collection itself (`/users/{username}`, `/orgs/{org}`), so it is walked too.
    // A known root alone (`/settings`, `/repos`) names nothing: its route is what is missing.
    let mut holder_at = None;
    let (kind, id, org) = match segs.as_slice() {
        [_] => (UNNAMED, String::new(), None),
        _ => {
            let (kind, id, org, at) = name_path_at(routes_of(ctx), &segs, &ctx.method);
            holder_at = at;
            (kind, id, org)
        }
    };
    // A route past a user, an organization or a team that names the holder itself: only its own
    // probe can tell a missing holder from a sub-route this Gitea does not have, as the
    // repository's probe does for a repository. Found, or not asked, the route is missing.
    if names_its_holder(&segs, holder_at) {
        match ctx.holder_probe {
            RepoProbe::Missing => {}
            // Found: the holder is there, so the route is what this Gitea lacks.
            RepoProbe::Exists => {
                return ErrorKind::RouteNotFound {
                    method: ctx.method.clone(),
                    path: path.to_owned(),
                    instance: ctx.instance.clone(),
                };
            }
            // Not checked (a 403, a redirect, a failure, or no probe): either, and said so.
            RepoProbe::NotAttempted => {
                return ErrorKind::HolderOrRouteNotFound {
                    kind,
                    id,
                    method: ctx.method.clone(),
                    path: path.to_owned(),
                    instance: ctx.instance.clone(),
                };
            }
        }
    }
    if id.is_empty() {
        // A known root with no identifier in it — `/notifications`, say. Nothing was named, so
        // nothing can be missing; the endpoint must be. (The repository branch above cannot use
        // this reading: there the probe has just proved the repository is served, so the route
        // under it exists too.)
        return ErrorKind::RouteNotFound {
            method: ctx.method.clone(),
            path: path.to_owned(),
            instance: ctx.instance.clone(),
        };
    }
    // Something an organization holds is missing *in* it: "there is no team devs in acme".
    ErrorKind::ResourceNotFound { kind, id, slug: None, org, server_message }
}

/// Top-level API path segments that exist in the Gitea spec.
///
/// Used only to tell "an object under a real endpoint is missing" from "this endpoint does not
/// exist here". Being slightly out of date is harmless in one direction (a new root would be
/// reported as `RouteNotFound`, which is *approximately* true for a client generated against an
/// older spec) and this list is cheap to extend.
const KNOWN_ROOTS: &[&str] = &[
    "activitypub",
    "admin",
    "gitignore",
    "issues",
    "label",
    "label_templates",
    "labels",
    "licenses",
    "markdown",
    "markup",
    "nodeinfo",
    "notifications",
    "org",
    "orgs",
    "packages",
    "repos",
    "repositories",
    "settings",
    "signing-key.gpg",
    "teams",
    "topics",
    "user",
    "users",
    "version",
];

/// How many path segments the identifier after a collection occupies.
///
/// The distinction is not ours to invent: [`crate::http::encode`] already draws exactly this
/// line on the way *out*, because a `/` inside a path parameter is either structural or it
/// changes which route matches. The parameters it lets through unencoded — `filepath`,
/// `treePath`, `ref`, `path`, `filename` — are the ones whose values are whole paths, and the
/// collections below marked [`IdShape::Path`] are the ones the spec gives such a parameter *as
/// the final segment of the route*. Reading one segment there and dropping the rest is what
/// reported `file: src` for `GET /repos/o/r/contents/src/main.rs`.
///
/// The "final segment" qualifier is the whole safety of it. `/commits/{ref}/status` also has a
/// path-like `ref`, but something follows it, so `commits` stays [`IdShape::Segment`] rather
/// than swallowing `status` into the identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdShape {
    /// One segment: `{index}`, `{sha}`, `{username}`.
    Segment,
    /// Everything that is left: `{filepath}`, `{ref}`.
    Path,
    /// No identifier follows: the segment after it is a route word. `/wiki/page/{pageName}`
    /// and `/wiki/pages`, where reading `page` as the page's name told a user their missing
    /// page was called "page".
    Section,
}

/// Human names for collection segments, so `ResourceNotFound` can say "pull request #4212"
/// instead of "pulls 4212".
///
/// Every literal segment of the specification that a placeholder follows is here, so no route
/// names its missing thing "resource"; the test that walks every route of the spec holds that.
const KINDS: &[(&str, Resource, IdShape)] = &[
    ("archive", Resource::Other("archive"), IdShape::Path),
    ("artifacts", Resource::Other("artifact"), IdShape::Segment),
    ("assets", Resource::Asset, IdShape::Segment),
    ("assignees", Resource::User, IdShape::Segment),
    ("attachments", Resource::Attachment, IdShape::Segment),
    ("blobs", Resource::Other("git blob"), IdShape::Segment),
    ("blocks", Resource::User, IdShape::Segment),
    ("branch_protections", Resource::BranchProtection, IdShape::Segment),
    ("branches", Resource::Branch, IdShape::Segment),
    ("collaborators", Resource::Collaborator, IdShape::Segment),
    ("columns", Resource::Other("project column"), IdShape::Segment),
    ("comments", Resource::Comment, IdShape::Segment),
    ("commits", Resource::Commit, IdShape::Segment),
    ("dependencies", Resource::Issue, IdShape::Segment),
    ("compare", Resource::Other("comparison"), IdShape::Path),
    // `/repos/{owner}/{repo}/contents/{filepath}` and its siblings, all terminal.
    ("contents", Resource::File, IdShape::Path),
    ("contents-ext", Resource::File, IdShape::Path),
    ("cron", Resource::Other("cron task"), IdShape::Segment),
    ("editorconfig", Resource::File, IdShape::Path),
    ("following", Resource::User, IdShape::Segment),
    ("gpg_keys", Resource::GpgKey, IdShape::Segment),
    ("hooks", Resource::Webhook, IdShape::Segment),
    ("issues", Resource::Issue, IdShape::Segment),
    ("jobs", Resource::Job, IdShape::Segment),
    ("keys", Resource::Key, IdShape::Segment),
    ("labels", Resource::Label, IdShape::Segment),
    ("licenses", Resource::Other("license"), IdShape::Segment),
    ("media", Resource::File, IdShape::Path),
    ("members", Resource::Member, IdShape::Segment),
    ("milestones", Resource::Milestone, IdShape::Segment),
    ("notes", Resource::Other("git note"), IdShape::Segment),
    ("oauth2", Resource::Other("OAuth2 application"), IdShape::Segment),
    ("org", Resource::Org, IdShape::Segment),
    ("orgs", Resource::Org, IdShape::Segment),
    ("packages", Resource::Package, IdShape::Segment),
    ("page", Resource::WikiPage, IdShape::Segment),
    ("projects", Resource::Other("project"), IdShape::Segment),
    ("public_members", Resource::Member, IdShape::Segment),
    ("pulls", Resource::PullRequest, IdShape::Segment),
    ("push_mirrors", Resource::PushMirror, IdShape::Segment),
    ("raw", Resource::File, IdShape::Path),
    // `/repos/{owner}/{repo}/git/refs/{ref}`: `refs/heads/main` is three segments, one ref.
    ("refs", Resource::Ref, IdShape::Path),
    ("releases", Resource::Release, IdShape::Segment),
    ("requested_reviewers", Resource::User, IdShape::Segment),
    ("repositories", Resource::Other("repository"), IdShape::Segment),
    ("reviews", Resource::Review, IdShape::Segment),
    ("revisions", Resource::WikiPage, IdShape::Segment),
    ("runners", Resource::Runner, IdShape::Segment),
    ("runs", Resource::WorkflowRun, IdShape::Segment),
    ("secrets", Resource::Secret, IdShape::Segment),
    ("statuses", Resource::Commit, IdShape::Segment),
    ("subscriptions", Resource::User, IdShape::Segment),
    ("tag_protections", Resource::TagProtection, IdShape::Segment),
    ("tags", Resource::Tag, IdShape::Segment),
    ("teams", Resource::Team, IdShape::Segment),
    ("templates", Resource::Other("template"), IdShape::Segment),
    ("threads", Resource::Other("notification thread"), IdShape::Segment),
    ("times", Resource::TrackedTime, IdShape::Segment),
    ("tokens", Resource::Token, IdShape::Segment),
    ("topics", Resource::Topic, IdShape::Segment),
    ("trees", Resource::Other("git tree"), IdShape::Segment),
    ("users", Resource::User, IdShape::Segment),
    ("variables", Resource::Variable, IdShape::Segment),
    ("wiki", Resource::WikiPage, IdShape::Section),
    ("workflows", Resource::Workflow, IdShape::Segment),
];

/// A word that follows a collection where an identifier could, and is route rather than name:
/// a nested collection (`/issues/comments`, `/releases/tags`) or a fixed route
/// (`/releases/latest`, `/teams/search`). Only the pair counts: a branch may well be called
/// `latest` or `notes`. Every such pair the specification has is here, which a test holds.
const NESTED: &[(&str, &str)] = &[
    ("branch_protections", "priority"),
    ("columns", "move"),
    ("hooks", "git"),
    ("issues", "comments"),
    ("issues", "search"),
    ("issues", "pinned"),
    ("keys", "tokens"),
    ("pulls", "comments"),
    ("pulls", "pinned"),
    ("releases", "latest"),
    ("releases", "tags"),
    ("runners", "registration-token"),
    ("subscriptions", "check"),
    ("teams", "search"),
    ("topics", "search"),
    ("users", "search"),
];

/// Route words naming a feature an instance or a holder may have switched off, under which a
/// 404 says nothing of the holder: `/orgs/acme/actions/variables` with Actions off.
const FEATURES: &[&str] = &["actions"];

/// Literals before a parameter that is a position in the thing before it, not a thing of its
/// own: `/runs/{run}/attempts/{attempt}` names the run, `/issues/{index}/pin/{position}` the
/// issue.
const POSITIONS: &[&str] = &["attempts", "pin"];

/// What a path names when none of its segments is a collection this module knows.
const UNNAMED: Resource = Resource::Other("resource");

fn kind_of(seg: &str) -> Option<(Resource, IdShape)> {
    KINDS.iter().find(|(k, _, _)| *k == seg).map(|(_, name, shape)| (*name, *shape))
}

/// Name the most specific `(collection, identifier)` pair in a path tail, by its words alone:
/// the fallback for a path no route template of the specification matches ([`spec_named`]).
///
/// The *last* pair wins, because paths nest from general to specific:
/// `/issues/5/comments/91` is a missing comment, not a missing issue. The segment after a
/// collection is its identifier, whatever it says (`/branches/notes` is the branch `notes`),
/// unless the pair is a nesting of the specification's ([`NESTED`]). A tail that ends on a
/// collection, for a read (`holder`), names the thing that holds it, when one is named:
/// `GET /issues/5/comments` 404s because issue 5 does. For a write it names the collection with
/// an empty identifier, which the caller reads as "referenced resource not found": a
/// `POST /issues/5/comments` may 404 for what its body names. With nothing named at all
/// (`POST /pulls`) the identifier is empty too; with no collection this module knows, the last
/// segment is named.
///
/// An [`IdShape::Path`] collection takes the **whole** remaining tail as its identifier, because
/// its spec parameter is path-like and terminal — see [`IdShape`]. Taking one segment there
/// reported `file: src` for `/repos/o/r/contents/src/main.rs`, naming a directory that was never
/// what 404'd, with the rest of the identifier sitting unused two elements away.
fn resource_of(tail: &[&str], holder: bool) -> (Resource, String) {
    let mut best: (Resource, String) = (UNNAMED, String::new());
    let mut i = 0;
    while i < tail.len() {
        let Some((kind, shape)) = kind_of(tail[i]) else {
            i += 1;
            continue;
        };
        match (shape, tail.get(i + 1).copied()) {
            // Terminal by construction: nothing after this can be a nested collection.
            (IdShape::Path, _) => return (kind, tail[i + 1..].join("/")),
            (IdShape::Segment, Some(id)) if !id.is_empty() && !NESTED.contains(&(tail[i], id)) => {
                best = (kind, id.to_owned());
                i += 2;
                continue;
            }
            // A collection the tail ends on, for a write: what its body names may be what is
            // missing, so the holder is not blamed.
            (IdShape::Segment, None) if !holder => best = (kind, String::new()),
            // A section word, a nesting, or a collection a read ends on: the thing holding it
            // is still what the path names, if one was named.
            _ if best.1.is_empty() => best = (kind, String::new()),
            _ => {}
        }
        i += 1;
    }
    // An attachment on an issue or a comment is addressed through `assets` as a release's is.
    if best.0 == Resource::Asset && !tail.contains(&"releases") {
        best.0 = Resource::Attachment;
    }
    // No collection this module knows: name the last segment, which is usually the thing.
    if best == (UNNAMED, String::new())
        && let Some(last) = tail.last()
    {
        best.1 = (*last).to_owned();
    }
    best
}

// ------------------------------------------------------------------ the specification's routes

/// The route templates of a specification (`/repos/{owner}/{repo}/wiki/page/{pageName}`).
/// With them, a path is named exactly: which segments are parameters, and which parameter each
/// is, is read off the template it matches, and no word of a value is ever taken for a word of
/// the route.
#[derive(Debug, Default)]
pub struct RouteTable {
    templates: Vec<Template>,
}

/// One operation of a specification: its method, its path template, and whether it takes a
/// request body.
pub type RouteOp = (&'static str, &'static str, bool);

impl RouteTable {
    /// The table of `ops`, one template per path, each knowing the methods that take a body.
    pub fn new(ops: impl IntoIterator<Item = RouteOp>) -> Self {
        let mut templates: Vec<Template> = Vec::new();
        for (method, path, body) in ops {
            let at = match templates.iter().position(|t| t.path == path) {
                Some(at) => at,
                None => {
                    templates.push(Template::parse(path));
                    templates.len() - 1
                }
            };
            if body {
                templates[at].bodies.push(method);
            }
        }
        Self { templates }
    }
}

/// The table the client registers ([`register_routes`]): what [`classify`] uses when its
/// [`ClassifyCtx::routes`] names none.
static ROUTES: std::sync::OnceLock<RouteTable> = std::sync::OnceLock::new();

/// Register the specification's route templates, which the classifier then names a missing
/// thing by. The first registration wins; without one, paths are named by their words.
pub fn register_routes(ops: impl IntoIterator<Item = RouteOp>) {
    let _ = ROUTES.get_or_init(|| RouteTable::new(ops));
}

/// The routes `ctx` names, else the registered ones.
fn routes_of(ctx: &ClassifyCtx) -> Option<&'static RouteTable> {
    ctx.routes.or_else(|| ROUTES.get())
}

/// The path parameters whose values are paths themselves, sent unencoded
/// ([`crate::http::encode`]): as the last segment of a template, one takes every segment left.
const PATH_PARAMS: &[&str] = &["filepath", "treePath", "ref", "path", "filename"];

/// The suffixes `{x}.{diffType}` takes.
const DIFF_TYPES: &[&str] = &["diff", "patch"];

/// One route template, split into its segments.
#[derive(Debug)]
struct Template {
    /// The template as written, which the table groups operations by.
    path: &'static str,
    segs: Vec<TemplateSeg>,
    /// The methods whose operation on this path takes a request body.
    bodies: Vec<&'static str>,
}

#[derive(Debug)]
enum TemplateSeg {
    Literal(&'static str),
    /// `{name}`.
    Param(&'static str),
    /// `{name}.{diffType}`: the value is `x.diff` or `x.patch`, and `x` is the parameter.
    Diff(&'static str),
}

impl Template {
    fn parse(template: &'static str) -> Self {
        let segs = template
            .trim_matches('/')
            .split('/')
            .map(|seg| match seg.strip_prefix('{') {
                Some(rest) => match rest.split_once("}.{") {
                    Some((name, _)) => TemplateSeg::Diff(name),
                    None => TemplateSeg::Param(rest.trim_end_matches('}')),
                },
                None => TemplateSeg::Literal(seg),
            })
            .collect();
        Self { path: template, segs, bodies: Vec::new() }
    }

    /// Whether `method` on this path takes a request body.
    fn takes_body(&self, method: &str) -> bool {
        self.bodies.iter().any(|m| m.eq_ignore_ascii_case(method))
    }

    /// The literal at segment `at`, if that segment is one.
    fn literal(&self, at: usize) -> Option<&'static str> {
        match self.segs.get(at) {
            Some(TemplateSeg::Literal(word)) => Some(word),
            _ => None,
        }
    }

    /// How specific each segment is, left to right, as the router weighs it: a literal above a
    /// `{x}.{diffType}` (which holds a literal `.`), above a plain parameter.
    fn specificity(&self) -> Vec<u8> {
        self.segs
            .iter()
            .map(|s| match s {
                TemplateSeg::Literal(_) => 2,
                TemplateSeg::Diff(_) => 1,
                TemplateSeg::Param(_) => 0,
            })
            .collect()
    }

    /// The parameters of `path` if it matches: `(name, value, the literal before it)` each, and
    /// how many literals matched, which ranks a match against another.
    fn matches<'p>(&self, path: &[&'p str]) -> Option<(Vec<Matched<'p>>, usize)> {
        let mut params = Vec::new();
        let mut literals = 0;
        let mut at = 0;
        for (i, seg) in self.segs.iter().enumerate() {
            let value = *path.get(at)?;
            let before = match i.checked_sub(1).map(|b| &self.segs[b]) {
                Some(TemplateSeg::Literal(word)) => Some(*word),
                _ => None,
            };
            match seg {
                TemplateSeg::Literal(word) if *word == value => literals += 1,
                TemplateSeg::Literal(_) => return None,
                TemplateSeg::Param(name)
                    if i + 1 == self.segs.len() && PATH_PARAMS.contains(name) =>
                {
                    params.push(Matched { name, value: path[at..].join("/"), before, at });
                    return Some((params, literals));
                }
                TemplateSeg::Param(name) => {
                    params.push(Matched { name, value: value.to_owned(), before, at });
                }
                TemplateSeg::Diff(name) => {
                    let (x, suffix) = value.rsplit_once('.')?;
                    if x.is_empty() || !DIFF_TYPES.contains(&suffix) {
                        return None;
                    }
                    params.push(Matched { name, value: x.to_owned(), before, at });
                }
            }
            at += 1;
        }
        (at == path.len()).then_some((params, literals))
    }
}

/// The template among `templates` that `segs` matches, as the router picks it: at the first
/// segment where two differ, a literal wins over a parameter (and `{x}.{diffType}` over a plain
/// one), so the earlier literal wins, whatever order the templates are in.
fn best_match<'t, 'p>(
    templates: impl Iterator<Item = &'t Template>,
    segs: &[&'p str],
) -> Option<(&'t Template, Vec<Matched<'p>>)> {
    templates
        .filter_map(|t| t.matches(segs).map(|(params, _)| (t, params)))
        .max_by(|(a, _), (b, _)| a.specificity().cmp(&b.specificity()))
}

/// A parameter a path filled.
#[derive(Debug)]
struct Matched<'p> {
    name: &'static str,
    value: String,
    /// The literal segment just before it in the template, when there is one.
    before: Option<&'p str>,
    /// Its segment's position in the path.
    at: usize,
}

/// Kinds named by the literal before a parameter in the routes [`KINDS`] has no word for.
const ROUTE_KINDS: &[(&str, Resource)] = &[
    ("git", Resource::Other("git hook")),
    ("link", Resource::Other("repository")),
    ("repos", Resource::Other("repository")),
    ("starred", Resource::Other("repository")),
    ("unadopted", Resource::Other("unadopted repository")),
];

/// What a parameter names when no literal before it says.
const PARAM_KINDS: &[(&str, Resource)] = &[
    ("org", Resource::Org),
    ("owner", Resource::User),
    ("username", Resource::User),
    ("user", Resource::User),
    ("pageName", Resource::WikiPage),
];

/// `(kind, identifier, organization)` for `segs`, a whole API path, read off the template it
/// matches; `None` when no template is registered or none matches. A route whose parameters
/// are all its repository's names no identifier.
///
/// The thing named is the last run of adjacent parameters: `/issues/{index}/comments` is the
/// issue, `/packages/{owner}/{type}/{name}/{version}` the package version. Its kind is the
/// literal's before that run, or the first parameter's own.
fn spec_named(
    routes: Option<&RouteTable>,
    segs: &[&str],
    method: &str,
) -> Option<(Resource, String, Option<String>, Option<usize>)> {
    let (template, params) = best_match(routes?.templates.iter(), segs)?;
    let root = template.literal(0);
    let repo_names = usize::from(root == Some("repos")) * 2;
    let params = params.get(repo_names.min(params.len())..).unwrap_or_default();
    // The last run: from the last parameter with a literal before it (one that is not a
    // position in its holder) up to the next such literal.
    let starts = |p: &Matched<'_>| p.before.is_some_and(|w| !POSITIONS.contains(&w));
    let Some(start) = params.iter().rposition(starts).or(params.len().checked_sub(1)) else {
        // The route's own words name the collection, never a value: a repository may be
        // called `issues`.
        let kind = template
            .segs
            .iter()
            .rev()
            .find_map(|s| match s {
                TemplateSeg::Literal(word) => kind_of(word),
                _ => None,
            })
            .map_or(UNNAMED, |(k, _)| k);
        return Some((kind, String::new(), None, None));
    };
    let end = params[start + 1..]
        .iter()
        .position(|p| p.before.is_some())
        .map_or(params.len(), |n| start + 1 + n);
    let run = &params[start..end];
    let first = &run[0];
    // A path that goes on past the run to a collection need not mean the holder is gone: a
    // create under it (`POST /pulls/5/reviews`) 404s for what its body names, and a route two
    // words deep (`/orgs/acme/actions/variables`) for a feature turned off. Only a read of a
    // holder's own list, which exists whenever the holder does, names the holder.
    let trailing: Vec<&str> = template
        .segs
        .iter()
        .rev()
        .map_while(|s| match s {
            TemplateSeg::Literal(word) => Some(*word),
            _ => None,
        })
        .collect();
    if let Some(last) = trailing.first() {
        // `blocks` and `dependencies` under an issue are issues, whatever `blocks` is elsewhere.
        let under_an_issue =
            template.segs.iter().any(|s| matches!(s, TemplateSeg::Literal("issues")));
        let collection = match *last {
            "blocks" | "dependencies" if under_an_issue => Some(Resource::Issue),
            _ => kind_of(last).map(|(k, _)| k),
        };
        // A feature the instance or the holder may have switched off: its routes 404 whole.
        let feature = trailing.iter().any(|w| FEATURES.contains(w));
        // A write with a body to a repository's collection, whatever its method (a DELETE of a
        // dependency carries the issue it names): what the body names may be what is missing,
        // so the holder is not blamed. One without a body names the holder as a read does.
        let repo_write =
            root == Some("repos") && template.takes_body(method) && collection.is_some();
        if feature || repo_write {
            return Some((collection.unwrap_or(UNNAMED), String::new(), None, None));
        }
    }
    // Something an organization holds is missing *in* it: "there is no team devs in acme".
    let org = (root == Some("orgs") && first.name != "org").then(|| segs[1].to_owned());
    let by_word = first.before.and_then(|w| {
        kind_of(w)
            .map(|(k, _)| k)
            .or_else(|| ROUTE_KINDS.iter().find(|(r, _)| *r == w).map(|(_, k)| *k))
    });
    let by_name = PARAM_KINDS.iter().find(|(n, _)| *n == first.name).map(|(_, k)| *k);
    let mut kind = match (by_word, first.name) {
        // `/times/{user}`, `/subscriptions/{user}`: the person, not their entries.
        (Some(k), "user") if !matches!(k, Resource::Member | Resource::Collaborator) => {
            Resource::User
        }
        (Some(k), _) => k,
        (None, _) => by_name.unwrap_or(UNNAMED),
    };
    // The route's word, not a name: a repository may be called `releases`.
    if kind == Resource::Asset
        && !template.segs.iter().any(|s| matches!(s, TemplateSeg::Literal("releases")))
    {
        kind = Resource::Attachment;
    }
    // `/packages/{owner}`: the owner whose packages these are.
    if kind == Resource::Package && run.len() == 1 {
        kind = Resource::User;
    }
    let values: Vec<&str> = run.iter().map(|p| p.value.as_str()).collect();
    let id = match (run.iter().map(|p| p.name).collect::<Vec<_>>().as_slice(), values.as_slice()) {
        (["base", "head"], [base, head]) => format!("{base}...{head}"),
        // A package is `type/name[/version]` of its owner.
        (["owner", "type", ..], [_, rest @ ..]) if kind == Resource::Package => rest.join("/"),
        _ => values.join("/"),
    };
    Some((kind, id, org, Some(first.at)))
}

/// [`spec_named`], else [`resource_of`] over the path's words: the repository's own segments
/// left out of a repository path, a root such as `users` walked like any collection.
fn name_path(
    routes: Option<&RouteTable>,
    segs: &[&str],
    method: &str,
) -> (Resource, String, Option<String>) {
    let (kind, id, org, _) = name_path_at(routes, segs, method);
    (kind, id, org)
}

/// [`name_path`], with the path position of the parameter the identifier came from, when it
/// came from one: what tells the holder (`/users/{alice}/…`) from a value that equals it
/// (`/users/alice/following/{alice}`).
fn name_path_at(
    routes: Option<&RouteTable>,
    segs: &[&str],
    method: &str,
) -> (Resource, String, Option<String>, Option<usize>) {
    if let Some(named) = spec_named(routes, segs, method) {
        return named;
    }
    let repo = segs.first() == Some(&"repos") && segs.len() >= 3;
    // A read or a DELETE names the holder, as `spec_named` reads them; a body-carrying write to
    // a repository's collection does not (and outside a repository, it does, as there).
    let holder = !repo || !matches!(method, "POST" | "PUT" | "PATCH");
    let (kind, id) = resource_of(if repo { &segs[3..] } else { segs }, holder);
    let org = match segs {
        ["orgs", org, _, ..] if kind != Resource::Org => Some((*org).to_owned()),
        _ => None,
    };
    // By words alone, the position is a guess: the second segment when the value is its.
    let at = (segs.get(1) == Some(&id.as_str())).then_some(1);
    (kind, id, org, at)
}

/// `owner/name` from a repository path, or `None` when the path is not repository-scoped.
///
/// Used both for classification and to populate [`super::RequestCtx::repo`], so that every error
/// message can name the repository the request was about without the caller having to plumb it
/// through.
pub fn repo_slug_of(path: &str) -> Option<String> {
    let p = api_path(path);
    let segs: Vec<&str> = p.trim_matches('/').split('/').collect();
    match segs.as_slice() {
        ["repos", owner, repo, ..] if !owner.is_empty() && !repo.is_empty() => {
            Some(format!("{owner}/{repo}"))
        }
        _ => None,
    }
}

/// The roots whose second segment is a holder a 404 under it may be about: a user, an
/// organization, a team. Probed as a repository is ([`holder_probe_target`]).
const HOLDERS: &[&str] = &["users", "orgs", "teams"];

/// The holder a 404 under a user's, an organization's or a team's route warrants probing:
/// `/users/{u}`, `/orgs/{o}` or `/teams/{id}`, for a path that goes on past it and whose 404
/// would name the holder ([`names_holder`]). A path that ends on the holder needs none: the
/// request was the probe; nor one whose 404 names something else (a member, a hook).
pub fn holder_probe_target(status: u16, path: &str, method: &str) -> Option<String> {
    if status != 404 || !names_holder(path, method) {
        return None;
    }
    let p = api_path(path);
    let segs: Vec<&str> = p.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    Some(format!("/{}/{}", segs[0], segs[1]))
}

/// Whether a 404 on `path` for `method` would name its user, organization or team holder,
/// by the registered routes: what [`holder_probe_target`] probes for.
pub fn names_holder(path: &str, method: &str) -> bool {
    names_holder_in(ROUTES.get(), path, method)
}

/// [`names_holder`] by `routes`.
fn names_holder_in(routes: Option<&RouteTable>, path: &str, method: &str) -> bool {
    let p = api_path(path);
    let segs: Vec<&str> = p.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    if segs.len() < 3 {
        return false;
    }
    let (_, _, _, at) = name_path_at(routes, &segs, method);
    names_its_holder(&segs, at)
}

/// Whether `id`, what a 404 on `segs` names, is the user, organization or team the path goes
/// on past.
fn names_its_holder(segs: &[&str], at: Option<usize>) -> bool {
    segs.len() > 2 && HOLDERS.contains(&segs[0]) && at == Some(1)
}

/// Whether a 404 on this path warrants the one cheap `GET /repos/{owner}/{repo}` probe.
///
/// Only for paths *under* a repository — probing `/repos/{o}/{r}` itself would just repeat the
/// request that already failed.
pub fn probe_target(status: u16, path: &str) -> Option<(String, String)> {
    if status != 404 {
        return None;
    }
    let p = api_path(path);
    let segs: Vec<&str> = p.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        ["repos", owner, repo, _rest, ..] => Some(((*owner).to_owned(), (*repo).to_owned())),
        _ => None,
    }
}

/// Strip a `/api/v1` prefix so callers may pass either the wire path or the API-relative one.
fn api_path(path: &str) -> String {
    let p = path.split(['?', '#']).next().unwrap_or(path);
    let p = p.strip_prefix("/api/v1").unwrap_or(p);
    if p.is_empty() { "/".to_owned() } else { p.to_owned() }
}

/// Derive the scope an operation probably needs, from its method and path.
///
/// Mirrors the codegen rule — `read:` for GET/HEAD and `write:` otherwise, over the route group
/// from the spec's `tags[0]` — so an inferred scope and a generated one agree. It is a *guess*
/// and the renderer presents it as one; the server's own message is always preferred when it
/// names scopes.
pub fn infer_scope(method: &str, path: &str) -> Option<Scope> {
    let p = api_path(path);
    let segs: Vec<&str> = p.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let root = segs.first()?;
    let area = match *root {
        // Issue-shaped routes live under /repos/... but are tagged `issue` in the spec, and the
        // scope follows the tag, not the URL prefix. A user told to create `write:repository`
        // when they need `write:issue` gets a second 403 and stops trusting the tool.
        "repos" | "repositories"
            if segs.iter().any(|s| {
                matches!(
                    *s,
                    "issues" | "pulls" | "milestones" | "labels" | "times" | "issue_templates"
                )
            }) =>
        {
            "issue"
        }
        "repos" | "repositories" => "repository",
        "issues" => "issue",
        "user" | "users" => "user",
        "org" | "orgs" | "teams" => "organization",
        "admin" => "admin",
        "notifications" => "notification",
        "packages" => "package",
        "activitypub" => "activitypub",
        _ => "misc",
    };
    Some(Scope::new(Access::for_method(method), area))
}

/// Pull scope names out of a server message like
/// `token does not have at least one of required scope(s): [write:issue]`.
///
/// Worth the twenty lines: when the server tells us the answer, inference is strictly worse.
fn scopes_in_message(msg: &str) -> Vec<String> {
    let lower = msg.to_ascii_lowercase();
    if !lower.contains("scope") {
        return Vec::new();
    }
    let Some(open) = msg.find('[') else { return Vec::new() };
    let Some(close) = msg[open..].find(']').map(|i| open + i) else { return Vec::new() };
    msg[open + 1..close]
        .split([',', ' ', '\t'])
        .map(|s| s.trim().trim_matches('"').trim_matches('\''))
        .filter(|s| s.contains(':'))
        .map(str::to_owned)
        .collect()
}

fn looks_like_scope_problem(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("scope")
        || m.contains("insufficient")
        || (m.contains("token") && (m.contains("permission") || m.contains("not allowed")))
}

fn mentions_two_factor(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("otp") || m.contains("two-factor") || m.contains("two factor") || m.contains("2fa")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`resource_of`] for a read.
    fn resource_of_get(tail: &[&str]) -> (Resource, String) {
        resource_of(tail, true)
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                http::HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn json() -> HeaderMap {
        headers(&[("content-type", "application/json")])
    }

    fn ctx() -> ClassifyCtx {
        ClassifyCtx {
            routes: Some(spec_table()),
            host: "git.example.org".into(),
            method: "GET".into(),
            path: "/api/v1/repos/perf3ct/gea/pulls/4212".into(),
            presented: Presented::Token,
            settings_url: "https://git.example.org/user/settings/applications".into(),
            ..ClassifyCtx::default()
        }
    }

    /// The full user-visible diagnostic for a response, so a snapshot shows what actually
    /// reaches the terminal rather than which variant was chosen. The point of this module is
    /// what the user reads; asserting on the enum alone would let the message be lost one layer
    /// later and never notice.
    fn rendered(status: u16, headers: &HeaderMap, body: &[u8], c: &ClassifyCtx) -> String {
        let kind = classify(status, headers, body, c);
        let err = crate::error::Error {
            kind: Box::new(kind),
            ctx: Box::new(crate::error::RequestCtx {
                host: Some(c.host.clone()),
                method: Some(c.method.clone()),
                path: Some(c.path.clone()),
                repo: repo_slug_of(&c.path),
                status: Some(status),
                ..crate::error::RequestCtx::default()
            }),
        };
        crate::error::render::render(&err, crate::error::render::Color::Never)
    }

    // ------------------------------------------------------------------- body shapes

    /// Shape 1: the APIError envelope. The most common, and the one whose message must never be
    /// discarded.
    #[test]
    fn parses_the_message_envelope() {
        let b = parse_body(&json(), br#"{"message":"branch already exists","url":"https://x"}"#);
        assert_eq!(b.message.as_deref(), Some("branch already exists"));
        assert_eq!(b.best_message(), "branch already exists");
    }

    #[test]
    fn parses_the_errors_array() {
        let b = parse_body(&json(), br#"{"errors":["title is empty","body too long"]}"#);
        assert_eq!(b.errors, vec!["title is empty", "body too long"]);
        assert_eq!(b.best_message(), "title is empty; body too long");
    }

    #[test]
    fn parses_a_field_map() {
        let b = parse_body(&json(), br#"{"title":["can't be blank"],"body":"too long"}"#);
        // `serde_json` is built with `preserve_order`, so field order matches the body — which
        // is what we want in a message: complaints appear in the order the server listed them.
        assert_eq!(
            b.fields,
            vec![
                FieldError { field: Some("title".into()), message: "can't be blank".into() },
                FieldError { field: Some("body".into()), message: "too long".into() },
            ]
        );
    }

    /// A field map must not swallow the envelope shape: reading `{"message": …}` as a field
    /// called `message` would produce "message: branch already exists".
    #[test]
    fn the_envelope_is_never_mistaken_for_a_field_map() {
        let b = parse_body(&json(), br#"{"message":"nope","url":"https://x"}"#);
        assert!(b.fields.is_empty());
        assert_eq!(b.best_message(), "nope");
    }

    /// THE promise of this module: an unrecognised body is still reported verbatim. `tea` prints
    /// a canned string here and throws the server's reason away.
    #[test]
    fn an_unparseable_body_is_kept_verbatim() {
        let b = parse_body(&headers(&[]), b"pq: duplicate key value violates unique constraint");
        assert!(b.is_empty(), "nothing structured parsed");
        assert_eq!(b.best_message(), "pq: duplicate key value violates unique constraint");
    }

    #[test]
    fn an_html_body_is_recognised_and_not_quoted_at_the_user() {
        let b = parse_body(&headers(&[("content-type", "text/html")]), b"<html>404 page</html>");
        assert!(b.is_html);
        assert_eq!(b.best_message(), "", "an HTML page is not a message");
    }

    /// Bug this prevents: a secret in an error body quoted back at the user as its raw excerpt.
    #[test]
    fn a_quoted_body_masks_the_secrets_in_it() {
        let b = parse_body(&headers(&[]), br#"{"sha1":"AAAABBBBCCCCDDDD","id":3"#);
        assert!(!b.raw.contains("AAAABBBB"), "{}", b.raw);
        assert!(b.raw.contains(r#""id":3"#), "{}", b.raw);
    }

    #[test]
    fn a_huge_body_is_clipped() {
        let big = "x".repeat(5000);
        let b = parse_body(&headers(&[]), big.as_bytes());
        assert!(b.raw.chars().count() <= EXCERPT + 1, "{}", b.raw.chars().count());
    }

    // ---------------------------------------------------------------------- statuses

    /// The distinction that decides whether the user is told to log in or told their existing
    /// credential was refused.
    #[test]
    fn a_401_distinguishes_no_credential_from_a_rejected_one() {
        let mut c = ctx();
        c.presented = Presented::Token;
        assert!(matches!(
            classify(401, &json(), br#"{"message":"unauthorized"}"#, &c),
            ErrorKind::TokenRejected { .. }
        ));
        c.presented = Presented::Nothing;
        assert!(matches!(
            classify(401, &json(), br#"{"message":"unauthorized"}"#, &c),
            ErrorKind::NotAuthenticated { .. }
        ));
        // A password refused is the login and password, never a token to remake.
        c.presented = Presented::Password { with_otp: false };
        assert!(matches!(
            classify(401, &json(), br#"{"message":"unauthorized"}"#, &c),
            ErrorKind::BasicAuthRefused { reason: super::super::BasicRefusal::WrongPassword, .. }
        ));
        // A 401 that is not Gitea's refusal of the credential, a proxy's in front of it (a
        // challenge of its own, or no JSON message), is not read as the password's.
        let mut challenged = json();
        challenged.insert("www-authenticate", "Basic realm=\"proxy\"".parse().unwrap());
        assert!(matches!(
            classify(401, &challenged, br#"{"message":"unauthorized"}"#, &c),
            ErrorKind::TokenRejected { .. }
        ));
        assert!(matches!(
            classify(401, &HeaderMap::new(), b"<html>401 Authorization Required</html>", &c),
            ErrorKind::TokenRejected { .. }
        ));
        // A refusal naming a login that holds "otp" asks for no code: for a password, only
        // Gitea's own words for its codes do (`a_password_refusal_is_told_apart_on_any_route`).
        assert!(matches!(
            classify(
                401,
                &json(),
                br#"{"message":"user's password is invalid [name: hotpink]"}"#,
                &c
            ),
            ErrorKind::BasicAuthRefused { .. }
        ));
    }

    /// Bug this prevents: a route of a password client other than minting reading Gitea's
    /// refusals of the password (a security key enrolled, a code refused) as a wrong password
    /// or a rejected token, or a code asked for, with none sent, as a code refused.
    #[test]
    fn a_password_refusal_is_told_apart_on_any_route() {
        use super::super::BasicRefusal;
        let mut c = ctx();
        let reason = |status, message: &str, c: &ClassifyCtx| {
            let body = format!(r#"{{"message":"{message}"}}"#);
            classify(status, &json(), body.as_bytes(), c)
        };
        c.presented = Presented::Password { with_otp: false };
        let webauthn = "basic authorization is not allowed while WebAuthn enrolled";
        for status in [401, 403] {
            assert!(matches!(
                reason(status, webauthn, &c),
                ErrorKind::BasicAuthRefused { reason: BasicRefusal::WebAuthnEnrolled, .. }
            ));
        }
        assert!(matches!(
            reason(401, "invalid provided OTP", &c),
            ErrorKind::TwoFactorRequired { .. }
        ));
        c.presented = Presented::Password { with_otp: true };
        assert!(matches!(
            reason(401, "invalid provided OTP", &c),
            ErrorKind::BasicAuthRefused { reason: BasicRefusal::InvalidOtp, .. }
        ));
        // A token is never read as a password refused.
        c.presented = Presented::Token;
        assert!(matches!(reason(401, webauthn, &c), ErrorKind::TokenRejected { .. }));
    }

    /// A 2FA prompt reported as a rejected token sends the user to regenerate a credential that
    /// was never the problem.
    #[test]
    fn a_401_mentioning_otp_is_a_two_factor_prompt() {
        let body = br#"{"message":"missing otp code, two-factor is enabled"}"#;
        assert!(matches!(
            classify(401, &json(), body, &ctx()),
            ErrorKind::TwoFactorRequired { .. }
        ));
    }

    /// When the server names the scope, use its answer rather than our inference.
    #[test]
    fn a_403_prefers_the_scopes_the_server_named() {
        let body =
            br#"{"message":"token does not have at least one of required scope(s): [write:issue]"}"#;
        let ErrorKind::InsufficientScope { needed, have, .. } =
            classify(403, &json(), body, &ctx())
        else {
            panic!("expected InsufficientScope");
        };
        assert_eq!(needed, vec!["write:issue"]);
        assert_eq!(have, None, "Gitea does not report a token's scopes");
    }

    #[test]
    fn a_403_with_no_scope_signal_is_plain_forbidden_and_keeps_the_message() {
        let body = br#"{"message":"user is not a collaborator on this repository"}"#;
        let ErrorKind::Forbidden { server_message } = classify(403, &json(), body, &ctx()) else {
            panic!("expected Forbidden");
        };
        assert_eq!(server_message, "user is not a collaborator on this repository");
    }

    #[test]
    fn scope_inference_follows_the_tag_not_the_url_prefix() {
        // Tagged `issue` in the spec despite living under /repos/.
        assert_eq!(
            infer_scope("POST", "/api/v1/repos/o/r/issues").map(|s| s.to_string()),
            Some("write:issue".to_owned())
        );
        assert_eq!(
            infer_scope("GET", "/repos/o/r/branches").map(|s| s.to_string()),
            Some("read:repository".to_owned())
        );
        assert_eq!(
            infer_scope("DELETE", "/admin/users/x").map(|s| s.to_string()),
            Some("write:admin".to_owned())
        );
    }

    // ------------------------------------------------------------------------ 404s

    /// The probe said the repository is there, so only the pull request is missing — and the
    /// message can say so with confidence.
    #[test]
    fn a_404_under_an_existing_repo_names_the_inner_resource() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Exists;
        let ErrorKind::ResourceNotFound { kind, id, slug, org: None, server_message } = classify(
            404,
            &json(),
            br#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            &c,
        ) else {
            panic!("expected ResourceNotFound");
        };
        assert_eq!((kind, id.as_str()), (Resource::PullRequest, "4212"));
        assert_eq!(slug.map(|s| s.to_string()).as_deref(), Some("perf3ct/gea"));
        assert_eq!(server_message, None, "a bare `not found` only restates the status code");
    }

    // ------------------------------------------------- a 404 on a collection, and its body
    //
    // Both defects that the live Forgejo 16.0.4 (measured for fjo, which gea was ported from) run turned up, as tests. `gea pr create --head
    // no-such-branch` is a `POST /repos/{o}/{r}/pulls`: the repository exists, the endpoint
    // exists, and the only thing that does not is a branch named in the request body.

    fn create_pull_ctx() -> ClassifyCtx {
        let mut c = ctx();
        c.method = "POST".into();
        c.path = "/api/v1/repos/perf3ct/gea/pulls".into();
        c.repo_probe = RepoProbe::Exists;
        c
    }

    /// **Defect 1.** The path ends on the collection, so `resource_of` hands back an empty id.
    /// Reporting that as an object left the user hunting for a pull request they were trying to
    /// create; the id stays empty and the renderer reports the collection.
    #[test]
    fn a_404_on_a_collection_does_not_invent_an_identifier() {
        let body = br#"{"message":"could not find 'no-such-branch' to be a commit, branch or tag","url":"https://git.example.org/api/swagger"}"#;
        let ErrorKind::ResourceNotFound { kind, id, slug, .. } =
            classify(404, &json(), body, &create_pull_ctx())
        else {
            panic!("expected ResourceNotFound");
        };
        assert_eq!(kind, Resource::PullRequest);
        assert!(id.is_empty(), "the path named no pull request, so nothing in it can be wrong");
        assert_eq!(slug.map(|s| s.to_string()).as_deref(), Some("perf3ct/gea"));
    }

    /// **Defect 2.** The body is the entire diagnosis, and the variant had nowhere to put it.
    /// Each shape of Gitea's own 404 carries it: its `APIError`, the `errors` older releases
    /// added to it, and the list alone.
    #[test]
    fn a_404_keeps_whatever_the_server_said() {
        let want = "could not find 'no-such-branch' to be a commit, branch or tag";
        for body in [
            br#"{"message":"could not find 'no-such-branch' to be a commit, branch or tag","url":"https://git.example.org/api/swagger"}"#.as_slice(),
            br#"{"message":"","url":"https://git.example.org/api/swagger","errors":["could not find 'no-such-branch' to be a commit, branch or tag"]}"#,
            br#"{"errors":["could not find 'no-such-branch' to be a commit, branch or tag"]}"#,
        ] {
            let ErrorKind::ResourceNotFound { server_message, .. } =
                classify(404, &json(), body, &create_pull_ctx())
            else {
                panic!("expected ResourceNotFound for {}", String::from_utf8_lossy(body));
            };
            assert_eq!(server_message.as_deref(), Some(want));
        }
    }

    /// A body that only restates the status is dropped, so `server says: Not Found` never takes
    /// up a line. This is the only thing `not_found_message` is allowed to discard.
    #[test]
    fn a_404_that_only_restates_the_status_says_nothing_extra() {
        for body in [
            br#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#.as_slice(),
            br#"{"message":"The target couldn't be found.","url":"https://git.example.org/api/swagger"}"#,
            br#"{"errors":["404 Not Found"]}"#,
        ] {
            let ErrorKind::ResourceNotFound { server_message, .. } =
                classify(404, &json(), body, &create_pull_ctx())
            else {
                panic!("expected ResourceNotFound for {}", String::from_utf8_lossy(body));
            };
            assert_eq!(server_message, None, "{}", String::from_utf8_lossy(body));
        }
    }

    /// The probe is what decides *which* 404 variant this is, and the fix must not have moved
    /// that line. With the probe off, the same request is ambiguous again — and the server's
    /// sentence has to survive the trip through the other variant too.
    #[test]
    fn the_probe_still_decides_which_404_this_is() {
        let body = br#"{"message":"could not find 'no-such-branch' to be a commit, branch or tag","url":"https://git.example.org/api/swagger"}"#;
        let mut c = create_pull_ctx();
        c.repo_probe = RepoProbe::NotAttempted;
        let ErrorKind::RepoNotFound { slug, server_message, .. } = classify(404, &json(), body, &c)
        else {
            panic!("expected RepoNotFound when the probe never ran");
        };
        assert_eq!(slug, "perf3ct/gea");
        assert_eq!(
            server_message.as_deref(),
            Some("could not find 'no-such-branch' to be a commit, branch or tag")
        );

        c.repo_probe = RepoProbe::Missing;
        assert!(matches!(classify(404, &json(), body, &c), ErrorKind::RepoNotFound { .. }));

        // ...and the probe is still asked for, which is the half of the mechanism that lives in
        // the transport.
        assert_eq!(
            probe_target(404, &c.path),
            Some(("perf3ct".to_owned(), "gea".to_owned())),
            "the disambiguation probe must still fire for a collection path"
        );
    }

    /// The end-to-end rendering of a create's 404 for a branch that is not there, in Gitea's
    /// `APIError` shape. Before this change it
    /// read "that pull request does not exist … the identifier is what is wrong" and pointed at
    /// `gea pr list --state all`, for a create.
    #[test]
    fn snapshot_404_post_to_a_collection_names_the_real_reason() {
        insta::assert_snapshot!(rendered(
            404,
            &json(),
            br#"{"message":"could not find 'no-such-branch' to be a commit, branch or tag, or the branch does not exist","url":"https://git.example.org/api/swagger"}"#,
            &create_pull_ctx()
        ));
    }

    /// The same failure when the probe did not run: a different variant, the same sentence.
    #[test]
    fn snapshot_404_post_to_a_collection_without_the_probe() {
        let mut c = create_pull_ctx();
        c.repo_probe = RepoProbe::NotAttempted;
        insta::assert_snapshot!(rendered(
            404,
            &json(),
            br#"{"message":"could not find 'no-such-branch' to be a commit, branch or tag, or the branch does not exist","url":"https://git.example.org/api/swagger"}"#,
            &c
        ));
    }

    /// A 404 that *does* name an object keeps both: the identifier it named and the server's
    /// reason for rejecting it.
    #[test]
    fn snapshot_404_on_an_object_keeps_the_message_as_well() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Exists;
        insta::assert_snapshot!(rendered(
            404,
            &json(),
            br#"{"message":"pull request 4212 has been deleted","url":"https://git.example.org/api/swagger"}"#,
            &c
        ));
    }

    /// The probe 404'd too. This really is ambiguous — missing, private, or wrong host — and the
    /// renderer must be allowed to say all three.
    #[test]
    fn a_404_with_a_missing_repo_is_reported_as_ambiguous() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Missing;
        assert!(matches!(
            classify(
                404,
                &json(),
                br#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                &c
            ),
            ErrorKind::RepoNotFound { .. }
        ));
    }

    /// An HTML body means we reached the web router: the API endpoint does not exist on this
    /// instance. Reporting a missing object here sends the user hunting for a pull request that
    /// was never the problem.
    #[test]
    fn a_404_with_an_html_body_is_a_missing_endpoint() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Exists;
        c.instance = Some("gitea 7.0.0".into());
        let ErrorKind::RouteNotFound { instance, .. } = classify(
            404,
            &headers(&[("content-type", "text/html")]),
            b"<!DOCTYPE html><html>Not Found</html>",
            &c,
        ) else {
            panic!("expected RouteNotFound");
        };
        assert_eq!(instance.as_deref(), Some("gitea 7.0.0"));
    }

    /// Bug this prevents: a proxy's own 404 (an empty body, a line of text, JSON of its own)
    /// read as Gitea saying the object is not there, so a deletion reported it "already gone"
    /// and exited 0. Gitea's own 404 is always a JSON object with a `message` (an `error` in one
    /// handler).
    #[test]
    fn only_giteas_own_404_says_the_object_is_missing() {
        let c = ctx();
        let text = headers(&[("content-type", "text/plain")]);
        for (h, body) in [
            (&HeaderMap::new(), &b""[..]),
            (&text, &b"Not Found"[..]),
            (&json(), &b"{}"[..]),
            (&json(), &br#"{"status":404}"#[..]),
            (&json(), &b"[]"[..]),
            // Bug this prevents: a gateway's own JSON 404 (Kong's) taken for Gitea's, so a route
            // it has not got was reported as a missing object.
            (&json(), &br#"{"message":"no Route matched with those values"}"#[..]),
            (&json(), &br#"{"error":"not found"}"#[..]),
            (&json(), &br#"["not found"]"#[..]),
        ] {
            let kind = classify(404, h, body, &c);
            assert!(
                matches!(kind, ErrorKind::UnexpectedStatus { status: 404, .. }),
                "{body:?}: {kind:?}"
            );
        }
        for body in [
            &br#"{"message":"not found","url":"https://h/api/swagger"}"#[..],
            br#"{"message":"","url":"https://h/gitea/api/swagger","errors":["x"]}"#,
            br#"{"errors":["user does not exist"]}"#,
            br#"{"error":"request owner `bob` does not exist"}"#,
        ] {
            let kind = classify(404, &json(), body, &c);
            assert!(!matches!(kind, ErrorKind::UnexpectedStatus { .. }), "{body:?}: {kind:?}");
        }
        // An answer to HEAD has no body, Gitea's own included.
        let head = ClassifyCtx { method: "HEAD".into(), ..ctx() };
        let kind = classify(404, &HeaderMap::new(), b"", &head);
        assert!(!matches!(kind, ErrorKind::UnexpectedStatus { .. }), "HEAD: {kind:?}");
        // The one bodiless 404 Gitea sends otherwise: a block check's "not blocked".
        for path in ["/api/v1/user/blocks/bob", "/api/v1/orgs/acme/blocks/bob"] {
            let c = ClassifyCtx { path: path.into(), ..ctx() };
            let kind = classify(404, &HeaderMap::new(), b"", &c);
            assert!(!matches!(kind, ErrorKind::UnexpectedStatus { .. }), "{path}: {kind:?}");
        }
    }

    /// Bug this prevents: a 404 of Gitea's web routes (a release asset, an attachment) taken
    /// for something before Gitea. Its web context answers a request that does not ask for HTML
    /// in plain text, `Not found.` (`notFoundInternal`, services/context/context_response.go),
    /// so the API's rule for its own 404 is no rule for them.
    #[test]
    fn a_web_routes_404_in_plain_text_is_giteas() {
        let plain = headers(&[("content-type", "text/plain; charset=utf-8")]);
        let web = ClassifyCtx { web: true, ..ctx() };
        for body in [&b"Not found.\n"[..], b"Not Found\n"] {
            let kind = classify(404, &plain, body, &web);
            assert!(!matches!(kind, ErrorKind::UnexpectedStatus { .. }), "{body:?}: {kind:?}");
            let kind = classify(404, &plain, body, &ctx());
            assert!(matches!(kind, ErrorKind::UnexpectedStatus { .. }), "API {body:?}: {kind:?}");
        }
    }

    /// Bug this prevents: a route this Gitea has not got (an older release, an optional feature
    /// that is off) read as an object that is not there. Gitea's router answers it itself, with
    /// Go's `http.NotFound` (`routers/init.go`), in plain text.
    #[test]
    fn a_404_from_the_router_is_a_missing_endpoint() {
        let plain = headers(&[("content-type", "text/plain; charset=utf-8")]);
        let kind = classify(404, &plain, b"404 page not found\n", &ctx());
        assert!(matches!(kind, ErrorKind::RouteNotFound { .. }), "{kind:?}");
    }

    #[test]
    fn a_404_on_an_unknown_root_is_a_missing_endpoint() {
        let mut c = ctx();
        c.path = "/api/v1/quota/attachments".into();
        assert!(matches!(
            classify(
                404,
                &json(),
                br#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
                &c
            ),
            ErrorKind::RouteNotFound { .. }
        ));
    }

    #[test]
    fn a_404_on_the_repository_itself_needs_no_probe() {
        let mut c = ctx();
        c.path = "/api/v1/repos/perf3ct/nope".into();
        let body = br#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#;
        let ErrorKind::RepoNotFound { slug, .. } = classify(404, &json(), body, &c) else {
            panic!("expected RepoNotFound");
        };
        assert_eq!(slug, "perf3ct/nope");
        assert_eq!(probe_target(404, &c.path), None, "probing would repeat the failed request");
    }

    #[test]
    fn probe_target_names_the_repo_for_inner_paths_only() {
        assert_eq!(
            probe_target(404, "/api/v1/repos/o/r/pulls/1"),
            Some(("o".to_owned(), "r".to_owned()))
        );
        assert_eq!(probe_target(404, "/api/v1/repos/o/r"), None);
        assert_eq!(probe_target(200, "/api/v1/repos/o/r/pulls/1"), None);
        assert_eq!(probe_target(404, "/api/v1/user"), None);
    }

    /// Paths nest general → specific, so the *last* pair is the thing that is missing:
    /// `/issues/5/comments/91` is a missing comment.
    #[test]
    fn the_most_specific_resource_in_the_path_is_named() {
        assert_eq!(
            resource_of_get(&["issues", "5", "comments", "91"]),
            (Resource::Comment, "91".to_owned())
        );
        assert_eq!(resource_of_get(&["pulls", "4212"]), (Resource::PullRequest, "4212".to_owned()));
        assert_eq!(
            resource_of_get(&["releases", "tags", "v1.0"]),
            (Resource::Tag, "v1.0".to_owned())
        );
        assert_eq!(
            resource_of_get(&["contents", "src/main.rs"]),
            (Resource::File, "src/main.rs".to_owned())
        );
        // A read ending on a collection names what holds it: `GET /issues/5/comments` 404s
        // because issue 5 does not exist. A top-level collection still names nothing.
        assert_eq!(
            resource_of_get(&["issues", "5", "comments"]),
            (Resource::Issue, "5".to_owned())
        );
        assert_eq!(resource_of_get(&["pulls"]), (Resource::PullRequest, String::new()));
        // Nothing the walk knows: the last segment, which is usually the thing.
        assert_eq!(resource_of_get(&["frobnicate", "x"]), (UNNAMED, "x".to_owned()));
    }

    /// The vendored specification's route templates, registered as the client registers them.
    fn spec_routes() -> &'static [&'static str] {
        static SPEC: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
        SPEC.get_or_init(|| {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../spec/gitea-v28.4.0.json");
            let text = std::fs::read_to_string(path).expect("the vendored specification");
            let spec: serde_json::Value = serde_json::from_str(&text).expect("JSON");
            spec["paths"]
                .as_object()
                .expect("paths")
                .keys()
                .map(|k| &*Box::leak(k.clone().into_boxed_str()))
                .collect()
        })
    }

    /// Every operation of the vendored specification: its method, path and whether it takes a
    /// body (a parameter `in: body`), as the client registers them from `meta::OPS`.
    fn spec_ops() -> Vec<RouteOp> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../spec/gitea-v28.4.0.json");
        let text = std::fs::read_to_string(path).expect("the vendored specification");
        let spec: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        let mut ops = Vec::new();
        for (route, methods) in spec["paths"].as_object().expect("paths") {
            let route: &'static str = Box::leak(route.clone().into_boxed_str());
            for (method, op) in methods.as_object().into_iter().flatten() {
                if !["get", "post", "put", "patch", "delete"].contains(&method.as_str()) {
                    continue;
                }
                let body = op["parameters"]
                    .as_array()
                    .is_some_and(|ps| ps.iter().any(|p| p["in"] == "body"));
                let method: &'static str = Box::leak(method.to_ascii_uppercase().into_boxed_str());
                ops.push((method, route, body));
            }
        }
        ops
    }

    /// The vendored specification's routes as a table, for a [`ClassifyCtx`] to carry.
    fn spec_table() -> &'static RouteTable {
        static TABLE: std::sync::OnceLock<RouteTable> = std::sync::OnceLock::new();
        TABLE.get_or_init(|| RouteTable::new(spec_ops()))
    }

    /// The thing a 404 on `path` names, with the specification's routes registered.
    fn named(path: &str) -> (Resource, String, Option<String>) {
        named_by("GET", path)
    }

    /// [`named`] for a request with `method`.
    fn named_by(method: &str, path: &str) -> (Resource, String, Option<String>) {
        spec_routes();
        let mut c = ctx();
        c.method = method.into();
        c.path = path.into();
        c.repo_probe = RepoProbe::Exists;
        // The holder's probe found it gone, as the repository's would: what a route past it
        // names then is the holder.
        c.holder_probe = RepoProbe::Missing;
        match classify_404(&ServerBody::default(), path, &c) {
            ErrorKind::ResourceNotFound { kind, id, org, .. } => (kind, id, org),
            ErrorKind::RouteNotFound { .. } => (UNNAMED, "<route>".to_owned(), None),
            other => panic!("{path}: {other:?}"),
        }
    }

    /// Bug this prevents: an older Gitea without a user's, an organization's or a team's
    /// sub-route answering 404, reported as "there is no user alice" though alice is there.
    /// The holder is named missing only once its own probe says so; found, or not asked, the
    /// route is what is missing. A route that ends on the holder needs no probe.
    #[test]
    fn a_holder_is_named_missing_only_once_its_probe_says_so() {
        let classify_with = |method: &str, path: &str, probe: RepoProbe| {
            let mut c = ctx();
            c.method = method.into();
            c.path = path.into();
            c.holder_probe = probe;
            match classify_404(&ServerBody::default(), path, &c) {
                ErrorKind::ResourceNotFound { kind, id, .. } => (kind, id),
                ErrorKind::RouteNotFound { .. } => (UNNAMED, "<route>".to_owned()),
                ErrorKind::HolderOrRouteNotFound { kind, .. } => (kind, "<either>".to_owned()),
                other => panic!("{path}: {other:?}"),
            }
        };
        // A user following a user of the same name names the one followed, not the holder.
        assert!(!names_holder_in(Some(spec_table()), "/users/alice/following/alice", "GET"));
        assert_eq!(
            classify_with("GET", "/users/alice/following/alice", RepoProbe::Exists),
            (Resource::User, "alice".to_owned())
        );
        // A holder is probed only when what the route would name is the holder.
        for (method, path) in [
            ("DELETE", "/orgs/acme/members/bob"),
            ("GET", "/orgs/acme/hooks/3"),
            ("GET", "/teams/7/repos/o/r"),
            ("GET", "/orgs/acme/actions/variables"),
            ("GET", "/users/alice"),
        ] {
            assert!(!names_holder_in(Some(spec_table()), path, method), "{method} {path}");
        }
        for (method, path, kind, id) in [
            ("GET", "/users/alice/activities/feeds", Resource::User, "alice"),
            ("GET", "/teams/7/activities/feeds", Resource::Team, "7"),
            ("POST", "/orgs/acmee/teams", Resource::Org, "acmee"),
        ] {
            let missing = classify_with(method, path, RepoProbe::Missing);
            assert_eq!(missing, (kind, id.to_owned()), "{path}");
            let (_, found) = classify_with(method, path, RepoProbe::Exists);
            assert_eq!(found, "<route>", "{path} with its holder found");
            // Not asked (a 403, a redirect, a failure): either, and said so.
            let (_, unprobed) = classify_with(method, path, RepoProbe::NotAttempted);
            assert_eq!(unprobed, "<either>", "{path} with its holder not checked");
            assert!(names_holder_in(Some(spec_table()), path, method), "{method} {path}");
        }
        assert_eq!(
            classify_with("GET", "/users/alice", RepoProbe::NotAttempted),
            (Resource::User, "alice".to_owned())
        );
        assert_eq!(
            holder_probe_target(404, "/api/v1/users/alice/activities/feeds", "GET").as_deref(),
            Some("/users/alice")
        );
        assert_eq!(
            holder_probe_target(404, "/api/v1/orgs/acme/teams", "POST").as_deref(),
            Some("/orgs/acme")
        );
        assert_eq!(holder_probe_target(404, "/api/v1/users/alice", "GET"), None);
        assert_eq!(holder_probe_target(500, "/api/v1/users/alice/feeds", "GET"), None);
        assert_eq!(holder_probe_target(404, "/api/v1/orgs/acme/hooks/3", "GET"), None);
        // A path of one word, a known root alone, names nothing: the route is missing.
        assert_eq!(classify_with("GET", "/settings", RepoProbe::NotAttempted).1, "<route>");
        assert_eq!(classify_with("GET", "/repos", RepoProbe::NotAttempted).1, "<route>");
    }

    /// Bug this prevents: a route a word or two past its holder reported as a missing route or
    /// "resource", when only the holder can be what is missing: a stopwatch on issue 5, a
    /// subscription check, a user's or a team's feed; and a write to an organization's teams,
    /// hooks or labels, whose organization is what is gone.
    #[test]
    fn a_route_past_its_holder_names_the_holder_unless_it_is_a_feature() {
        for (method, path, kind, id) in [
            ("POST", "/repos/o/r/issues/5/stopwatch/start", Resource::Issue, "5"),
            ("POST", "/repos/o/r/issues/5/stopwatch/stop", Resource::Issue, "5"),
            ("DELETE", "/repos/o/r/issues/5/stopwatch/delete", Resource::Issue, "5"),
            ("GET", "/repos/o/r/issues/5/subscriptions/check", Resource::Issue, "5"),
            ("GET", "/users/alice/activities/feeds", Resource::User, "alice"),
            ("GET", "/teams/7/activities/feeds", Resource::Team, "7"),
            ("POST", "/orgs/acmee/teams", Resource::Org, "acmee"),
            ("POST", "/orgs/acmee/hooks", Resource::Org, "acmee"),
            ("POST", "/orgs/acmee/labels", Resource::Org, "acmee"),
        ] {
            let (k, i, _) = named_by(method, path);
            assert_eq!((k, i.as_str()), (kind, id), "{method} {path}");
        }
    }

    /// Bug this prevents: a 404 on a collection under a holder blamed on the holder when the
    /// holder need not be gone. `/orgs/acme/actions/variables` 404s when Actions is off, and
    /// `POST /pulls/5/reviews` when something the review names is missing; only a read of a
    /// holder's own list, which exists whenever the holder does, names it.
    #[test]
    fn a_collection_under_a_holder_does_not_blame_the_holder() {
        assert_eq!(named("/orgs/acme/actions/variables").1, "<route>");
        let (_, id, _) = named_by("POST", "/repos/o/r/pulls/5/reviews");
        assert_eq!(id, "", "the collection, not pull request 5");
        assert_eq!(named("/orgs/acme/members"), (Resource::Org, "acme".to_owned(), None));
        assert_eq!(named("/repos/o/r/issues/5/comments").1, "5");
        // A write without a body names the holder as a read does: nothing else could be missing.
        assert_eq!(named_by("DELETE", "/repos/o/r/issues/5/labels").1, "5");
        assert_eq!(named_by("DELETE", "/repos/o/r/issues/5/times").1, "5");
        // One with a body, of whatever method, may 404 for what the body names.
        for (method, path) in [
            ("DELETE", "/repos/o/r/issues/5/dependencies"),
            ("POST", "/repos/o/r/issues/5/dependencies"),
            ("DELETE", "/repos/o/r/issues/5/blocks"),
            ("POST", "/repos/o/r/issues/5/assignees"),
            ("DELETE", "/repos/o/r/pulls/5/requested_reviewers"),
        ] {
            assert_eq!(named_by(method, path).1, "", "{method} {path}");
        }
        // `blocks` under an issue is issues, not the user blocks of `/user/blocks`.
        assert_eq!(named_by("POST", "/repos/o/r/issues/5/blocks").0, Resource::Issue);
        assert_eq!(named_by("POST", "/repos/o/r/issues/5/dependencies").0, Resource::Issue);
        assert_eq!(named("/user/blocks/alice").0, Resource::User);
        // An action on the holder is still about it.
        assert_eq!(named_by("POST", "/repos/o/r/pulls/5/merge").1, "5");
        // And by the words alone, for a path no route matches.
        assert_eq!(
            resource_of(&["pulls", "5", "reviews"], false),
            (Resource::Review, String::new())
        );
        assert_eq!(resource_of(&["pulls", "5", "reviews"], true).1, "5");
        // A DELETE with no route matched names the holder too.
        static NONE: std::sync::OnceLock<RouteTable> = std::sync::OnceLock::new();
        let words = Some(NONE.get_or_init(RouteTable::default));
        assert_eq!(
            name_path(words, &["repos", "o", "r", "pulls", "5", "reviews"], "DELETE").1,
            "5"
        );
    }

    /// Bug this prevents: what a test classifies depending on which test registered routes
    /// first. The table is the context's: the same path names one thing with the
    /// specification's routes and another by its words alone, whatever the process holds.
    #[test]
    fn the_route_table_is_the_contexts_not_the_processs() {
        static NONE: std::sync::OnceLock<RouteTable> = std::sync::OnceLock::new();
        let mut c = ctx();
        c.path = "/api/v1/repos/o/r/hooks/git/pre-receive".into();
        c.repo_probe = RepoProbe::Exists;
        let name = |c: &ClassifyCtx| match classify(
            404,
            &json(),
            br#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
            c,
        ) {
            ErrorKind::ResourceNotFound { kind, id, .. } => (kind, id),
            other => panic!("{other:?}"),
        };
        assert_eq!(name(&c), (Resource::Other("git hook"), "pre-receive".to_owned()));
        c.routes = Some(NONE.get_or_init(RouteTable::default));
        assert_eq!(name(&c).0, Resource::Webhook, "by the words alone");
    }

    /// The route a path matches is the router's: the template whose literal comes first, left
    /// to right, whatever order the routes were registered in.
    #[test]
    fn ties_go_to_the_earlier_literal_as_the_router_breaks_them() {
        let templates = [Template::parse("/a/b/{y}"), Template::parse("/a/{x}/c")];
        let segs = ["a", "b", "c"];
        let best = best_match(templates.iter(), &segs).map(|(t, _)| t as *const Template);
        assert_eq!(best, Some(&templates[0] as *const Template));
        let flipped = [Template::parse("/a/{x}/c"), Template::parse("/a/b/{y}")];
        let best = best_match(flipped.iter(), &segs).map(|(t, _)| t as *const Template);
        assert_eq!(best, Some(&flipped[1] as *const Template));
    }

    /// A repository called `releases` does not make an issue's attachment a release's.
    #[test]
    fn the_route_not_the_names_tells_an_attachment_from_a_release_asset() {
        let (kind, ..) = named("/repos/o/releases/issues/comments/3/assets/9");
        assert_eq!(kind, Resource::Attachment);
        let (kind, ..) = named("/repos/o/r/releases/3/assets/9");
        assert_eq!(kind, Resource::Asset);
    }

    /// Bug this prevents: a value that is also a route word taken for the route. The branch
    /// `notes` is not a git note, the user `org` not an organization, the file
    /// `a/repos/b/c` not a repository, and `main...feature/x` one comparison.
    #[test]
    fn a_value_is_never_read_as_a_word_of_the_route() {
        let check = |path: &str, kind: Resource, id: &str| {
            let (k, i, _) = named(path);
            assert_eq!((k, i.as_str()), (kind, id), "{path}");
        };
        check("/repos/o/r/branches/notes", Resource::Branch, "notes");
        check("/users/org", Resource::User, "org");
        check("/users/teams", Resource::User, "teams");
        check("/repos/o/r/contents/a/repos/b/c", Resource::File, "a/repos/b/c");
        check(
            "/repos/o/r/compare/main...feature/x",
            Resource::Other("comparison"),
            "main...feature/x",
        );
        check("/repos/o/r/pulls/5.diff", Resource::PullRequest, "5");
        check("/repos/o/r/pulls/main/feature", Resource::PullRequest, "main...feature");
        check("/repos/o/r/issues/5/comments", Resource::Issue, "5");
        check("/repos/o/r/hooks/git/pre-receive", Resource::Other("git hook"), "pre-receive");
        // A repository called `issues` is no issue: the kind is the route's, never the names'.
        assert_ne!(named("/repos/o/issues/languages").0, Resource::Issue);
        assert_eq!(named("/orgs/acme/hooks/3").2.as_deref(), Some("acme"));
        assert_eq!(named("/orgs/acme/teams").2, None);
        // The same by words alone, for a path no template matches.
        assert_eq!(resource_of_get(&["branches", "notes"]), (Resource::Branch, "notes".to_owned()));
        assert_eq!(resource_of_get(&["users", "org"]), (Resource::User, "org".to_owned()));
        assert_eq!(
            resource_of_get(&["compare", "main...feature", "x"]),
            (Resource::Other("comparison"), "main...feature/x".to_owned())
        );
    }

    /// The word walk's nestings are the specification's: every literal that follows a
    /// collection word in some route is in [`NESTED`], so the fallback reads none of them as an
    /// identifier.
    #[test]
    fn every_nesting_of_the_spec_is_known_to_the_word_walk() {
        let mut missing = Vec::new();
        for route in spec_routes() {
            let segs: Vec<&str> = route.trim_matches('/').split('/').collect();
            for pair in segs.windows(2) {
                let [word, next] = pair else { continue };
                let collection = kind_of(word).is_some_and(|(_, shape)| shape == IdShape::Segment);
                if collection && !next.contains('{') && !NESTED.contains(&(*word, *next)) {
                    missing.push(format!("{route}: ({word}, {next})"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "nestings the word walk would misread:\n{}",
            missing.join("\n")
        );
    }

    /// Bug this prevents: a 404 naming a route word, or nothing better than "resource", as the
    /// missing thing: `wiki page "page"` for `/wiki/page/Home`, `there is no resource alice` for
    /// `/users/alice`, `resource "<name>"` for a push mirror, a package or a notification
    /// thread. Every route of the specification is classified with a distinct value in each
    /// placeholder: the kind is never "resource", the identifier is never a word of the route,
    /// and a route ending on a placeholder names that placeholder's value.
    #[test]
    fn every_route_of_the_spec_names_what_is_missing() {
        let routes = spec_routes();
        let mut offenders = Vec::new();
        for route in routes.iter().filter(|r| r.contains('{')) {
            // `{index}` becomes `v-index`, which no route word is.
            let filled = route.replace("{diffType}", "diff").replace('{', "v-").replace('}', "");
            let segs: Vec<&str> = filled.trim_matches('/').split('/').collect();
            let words: Vec<&str> =
                route.trim_matches('/').split('/').filter(|s| !s.contains('{')).collect();
            let mut c = ctx();
            c.path = filled.clone();
            c.repo_probe = RepoProbe::Exists;
            c.holder_probe = RepoProbe::Missing;
            let last = segs.last().copied().unwrap_or_default();
            // A route under a feature past its last parameter reads as its collection: the
            // holder need not be what is missing.
            let deep = !last.starts_with("v-")
                && route
                    .rsplit('/')
                    .take_while(|w| !w.contains('{'))
                    .any(|w| FEATURES.contains(&w));
            let (kind, id) = match classify_404(&ServerBody::default(), &filled, &c) {
                ErrorKind::RouteNotFound { .. } if deep => continue,
                ErrorKind::ResourceNotFound { id, .. } if deep && id.is_empty() => continue,
                ErrorKind::ResourceNotFound { kind, id, .. } => (kind, id),
                // `/repos/{owner}/{repo}` itself, the one route that is the repository.
                ErrorKind::RepoNotFound { .. } if segs.len() == 3 => continue,
                other => {
                    offenders.push(format!("{route}: {other:?}"));
                    continue;
                }
            };
            let inner = if segs[0] == "repos" { &segs[3..] } else { &segs[..] };
            let named_a_placeholder = inner.iter().any(|s| s.starts_with("v-"));
            if kind == UNNAMED && named_a_placeholder {
                offenders.push(format!("{route}: named \"resource\""));
            }
            if words.iter().any(|w| id.split(['/', '.']).any(|piece| piece == *w)) {
                offenders.push(format!("{route}: names the route word in {id:?} as {kind}"));
            }
            if last.starts_with("v-") && !id.contains(last.split('.').next().unwrap_or(last)) {
                // Positions and attempts name what they are a position or attempt of.
                const OF_THEIR_HOLDER: &[&str] = &["v-position", "v-attempt"];
                if !OF_THEIR_HOLDER.contains(&last) {
                    offenders.push(format!("{route}: {kind} {id:?} is not {last}"));
                }
            }
        }
        assert!(offenders.is_empty(), "routes misnamed on a 404:\n{}", offenders.join("\n"));
    }

    /// The wiki's own routes, through the renderer: the headline names the page.
    #[test]
    fn a_missing_wiki_page_is_named_in_the_headline() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Exists;
        c.path = "/api/v1/repos/perf3ct/gea/wiki/page/Release-Process".into();
        let text = rendered(
            404,
            &json(),
            br#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
            &c,
        );
        assert!(text.contains("there is no wiki page Release-Process"), "{text}");
        c.path = "/api/v1/users/alice".into();
        let text = rendered(
            404,
            &json(),
            br#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
            &c,
        );
        assert!(text.contains("there is no user alice"), "{text}");
        c.path = "/api/v1/orgs/acme/teams".into();
        c.holder_probe = RepoProbe::Missing;
        let text = rendered(
            404,
            &json(),
            br#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
            &c,
        );
        assert!(text.contains("there is no organization acme"), "{text}");
    }

    /// Bug this prevents: `GET /repos/o/r/contents/src/main.rs` reported as `file: src`. A URL
    /// arrives here already split on `/`, so a path-like parameter is several elements of the
    /// tail and taking one of them names a directory that was never what 404'd.
    #[test]
    fn a_path_like_identifier_keeps_every_segment_of_itself() {
        assert_eq!(
            resource_of_get(&["contents", "src", "main.rs"]),
            (Resource::File, "src/main.rs".to_owned())
        );
        assert_eq!(
            resource_of_get(&["raw", "docs", "guide", "index.md"]),
            (Resource::File, "docs/guide/index.md".to_owned())
        );
        assert_eq!(
            resource_of_get(&["media", "img", "logo.png"]),
            (Resource::File, "img/logo.png".to_owned())
        );
        assert_eq!(
            resource_of_get(&["editorconfig", "src", "lib.rs"]),
            (Resource::File, "src/lib.rs".to_owned())
        );
        // `git/refs/{ref}`: `refs/heads/feature/x` is four segments and one ref.
        assert_eq!(
            resource_of_get(&["git", "refs", "refs", "heads", "feature", "x"]),
            (Resource::Ref, "refs/heads/feature/x".to_owned())
        );
        // Ending on the collection still yields no identifier, which the caller reads as "the
        // path named nothing".
        assert_eq!(resource_of_get(&["contents"]), (Resource::File, String::new()));

        // And the qualifier that keeps this safe: `commits` is *not* path-like, because its
        // path-like `{ref}` is followed by more route. Swallowing the tail there would report a
        // missing commit called `abc123/status`.
        assert_eq!(
            resource_of_get(&["commits", "abc123", "status"]),
            (Resource::Commit, "abc123".to_owned())
        );
    }

    /// The same thing through the real entry point, since that is where the segments get split.
    #[test]
    fn a_404_on_a_nested_file_names_the_whole_path() {
        let mut c = ctx();
        c.repo_probe = RepoProbe::Exists;
        c.path = "/api/v1/repos/perf3ct/gea/contents/src/main.rs".into();
        let ErrorKind::ResourceNotFound { kind, id, .. } = classify(
            404,
            &json(),
            br#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
            &c,
        ) else {
            panic!("expected ResourceNotFound");
        };
        assert_eq!((kind, id.as_str()), (Resource::File, "src/main.rs"));
    }

    // -------------------------------------------------------------- the rest of the table

    #[test]
    fn the_remaining_statuses_map_as_specified() {
        let c = ctx();
        assert!(matches!(
            classify(409, &json(), br#"{"message":"already exists"}"#, &c),
            ErrorKind::Conflict { .. }
        ));
        assert!(matches!(
            classify(413, &json(), br#"{"message":"quota exceeded"}"#, &c),
            ErrorKind::QuotaExceeded { .. }
        ));
        assert!(matches!(
            classify(422, &json(), br#"{"errors":["title is empty"]}"#, &c),
            ErrorKind::Validation { .. }
        ));
        assert!(matches!(classify(423, &json(), b"{}", &c), ErrorKind::Archived { .. }));
        assert!(matches!(
            classify(500, &json(), b"{}", &c),
            ErrorKind::ServerError { status: 500, .. }
        ));
        assert!(matches!(
            classify(418, &json(), b"teapot", &c),
            ErrorKind::UnexpectedStatus { .. }
        ));
    }

    #[test]
    fn a_423_names_the_archived_repository() {
        let ErrorKind::Archived { slug, .. } = classify(423, &json(), b"{}", &ctx()) else {
            panic!("expected Archived");
        };
        assert_eq!(slug, "perf3ct/gea");
    }

    #[test]
    fn a_429_honours_retry_after() {
        let h = headers(&[("content-type", "application/json"), ("retry-after", "42")]);
        let ErrorKind::RateLimited { retry_after, .. } = classify(429, &h, b"{}", &ctx()) else {
            panic!("expected RateLimited");
        };
        assert_eq!(retry_after, Some(std::time::Duration::from_secs(42)));
    }

    // ------------------------------------------------ the three 422 shapes, end to end
    //
    // One snapshot per shape, of the *rendered* diagnostic. Together they are the executable
    // form of the rule in the module comment: whichever shape Gitea picks, its words reach the
    // user.

    fn topics_ctx() -> ClassifyCtx {
        let mut c = ctx();
        c.method = "PUT".into();
        c.path = "/api/v1/repos/perf3ct/gea/topics".into();
        c
    }

    #[test]
    fn snapshot_422_message_envelope() {
        insta::assert_snapshot!(rendered(
            422,
            &json(),
            br#"{"message":"user does not exist [name: nope]","url":"https://git.example.org/api/swagger"}"#,
            &ctx()
        ));
    }

    #[test]
    fn snapshot_422_errors_array() {
        insta::assert_snapshot!(rendered(
            422,
            &json(),
            br#"{"errors":["title is empty","body is longer than 65535 characters"]}"#,
            &ctx()
        ));
    }

    #[test]
    fn snapshot_422_field_map() {
        insta::assert_snapshot!(rendered(
            422,
            &json(),
            br#"{"title":["can't be blank"],"assignees":["user does not exist [name: nope]"]}"#,
            &ctx()
        ));
    }

    /// **The topics regression.** `PUT /repos/{o}/{r}/topics` answers a bad name with an envelope
    /// *and* a field map in one object. Recognising `message` and stopping there is what left the
    /// user with "the server rejected the values in this request" and no idea which value.
    #[test]
    fn snapshot_422_invalid_topics_names_the_bad_value() {
        insta::assert_snapshot!(rendered(
            422,
            &json(),
            br#"{"invalidTopics":["Bad Topic","another bad one"],"message":"Topic names are invalid"}"#,
            &topics_ctx()
        ));
    }

    #[test]
    fn invalid_topics_survives_alongside_the_message() {
        let b = parse_body(
            &json(),
            br#"{"invalidTopics":["Bad Topic"],"message":"Topic names are invalid"}"#,
        );
        assert_eq!(b.message.as_deref(), Some("Topic names are invalid"));
        assert_eq!(
            b.fields,
            vec![FieldError { field: Some("invalidTopics".into()), message: "Bad Topic".into() }],
            "the rejected value must survive the envelope"
        );

        let ErrorKind::Validation { fields, server_message } = classify(
            422,
            &json(),
            br#"{"invalidTopics":["Bad Topic"],"message":"Topic names are invalid"}"#,
            &topics_ctx(),
        ) else {
            panic!("expected Validation");
        };
        assert_eq!(fields.len(), 1);
        assert_eq!(server_message.as_deref(), Some("Topic names are invalid"));
    }

    /// The supplementary pass must skip envelope keys rather than adopt them, and must not be
    /// derailed by a key whose value is not a complaint.
    #[test]
    fn the_supplementary_field_pass_ignores_envelope_and_non_string_keys() {
        let b = parse_body(
            &json(),
            br#"{"message":"nope","url":"https://x","documentation_url":"https://y","ok":false,"invalidTopics":["Bad"]}"#,
        );
        assert_eq!(
            b.fields,
            vec![FieldError { field: Some("invalidTopics".into()), message: "Bad".into() }]
        );
    }

    // ------------------------------------------------------------------------ 405

    /// The defect this module comment now documents: a 405 is Gitea's answer to an un-mergeable
    /// pull request, and `RouteNotFound` has nowhere to put the reason.
    #[test]
    fn snapshot_405_merge_refusal_keeps_the_reason() {
        let mut c = ctx();
        c.method = "POST".into();
        c.path = "/api/v1/repos/perf3ct/gea/pulls/4212/merge".into();
        insta::assert_snapshot!(rendered(
            405,
            &json(),
            br#"{"message":"Please try again later: the head branch is out of date with the base branch"}"#,
            &c
        ));
    }

    #[test]
    fn a_405_with_a_message_is_a_state_conflict_that_names_the_resource() {
        let mut c = ctx();
        c.method = "POST".into();
        c.path = "/api/v1/repos/perf3ct/gea/pulls/4212/merge".into();
        let ErrorKind::StateConflict { resource, server_message, .. } =
            classify(405, &json(), br#"{"message":"the pull request is closed"}"#, &c)
        else {
            panic!("expected StateConflict");
        };
        assert_eq!(resource.as_deref(), Some("pull request 4212"));
        assert_eq!(server_message, "the pull request is closed");
    }

    /// A 405 with nothing to say, or an HTML page, really is a missing route — the same test
    /// `classify_404` applies, and the reason the 405 arm is not simply always a refusal.
    #[test]
    fn a_405_with_no_message_is_still_a_missing_route() {
        let mut c = ctx();
        c.method = "DELETE".into();
        c.path = "/api/v1/repos/perf3ct/gea/actions/runs/12".into();
        assert!(matches!(classify(405, &json(), b"", &c), ErrorKind::RouteNotFound { .. }));
        assert!(matches!(
            classify(
                405,
                &headers(&[("content-type", "text/html")]),
                b"<!DOCTYPE html><html>Method Not Allowed</html>",
                &c
            ),
            ErrorKind::RouteNotFound { .. }
        ));
    }

    // -------------------------------------------------------------- the scope wiring

    /// `OpMeta::scope` reaches the `needs:` line. `with_op_scope` takes exactly the shape the
    /// generated table holds, so the call site is one expression.
    #[test]
    fn the_operations_own_scope_names_the_needs_line() {
        let c = ctx().with_op_scope(Some("write:issue"));
        assert_eq!(c.needed_scope, vec!["write:issue".to_owned()]);

        let ErrorKind::InsufficientScope { needed, .. } =
            classify(403, &json(), br#"{"message":"token does not have required scope"}"#, &c)
        else {
            panic!("expected InsufficientScope");
        };
        assert_eq!(needed, vec!["write:issue"]);

        let text =
            rendered(403, &json(), br#"{"message":"token does not have required scope"}"#, &c);
        let needs =
            text.lines().find(|l| l.trim_start().starts_with("needs:")).expect("a needs: line");
        assert_eq!(needs.split_whitespace().collect::<Vec<_>>(), ["needs:", "write:issue"]);
    }

    /// **The regression this restructuring exists to prevent.** Every operation needs *some*
    /// scope, so once `needed_scope` is populated it cannot be allowed to decide that a 403 is a
    /// scope problem — or "user is not a collaborator" turns into advice to mint a token that
    /// will not help.
    #[test]
    fn a_known_scope_does_not_turn_every_403_into_a_scope_problem() {
        let c = ctx().with_op_scope(Some("write:issue"));
        let ErrorKind::Forbidden { server_message } = classify(
            403,
            &json(),
            br#"{"message":"user is not a collaborator on this repository"}"#,
            &c,
        ) else {
            panic!("expected Forbidden even though the operation's scope is known");
        };
        assert_eq!(server_message, "user is not a collaborator on this repository");
    }

    /// Priority: what the server named beats what codegen recorded.
    #[test]
    fn the_servers_own_scope_list_outranks_the_recorded_one() {
        let c = ctx().with_op_scope(Some("write:repository"));
        let ErrorKind::InsufficientScope { needed, .. } = classify(
            403,
            &json(),
            br#"{"message":"token does not have at least one of required scope(s): [write:issue]"}"#,
            &c,
        ) else {
            panic!("expected InsufficientScope");
        };
        assert_eq!(needed, vec!["write:issue"]);
    }

    #[test]
    fn with_op_scope_treats_none_and_empty_alike() {
        assert!(ctx().with_op_scope(None).needed_scope.is_empty());
        assert!(ctx().with_op_scope(Some("  ")).needed_scope.is_empty());
        // And the fallback still names something, so `needs:` is never blank.
        assert_eq!(ctx().with_op_scope(None).scope_to_name(), vec!["read:issue".to_owned()]);
    }

    /// A 5xx from a Go panic or a reverse proxy is not JSON, and its text is the only clue.
    #[test]
    fn a_500_keeps_a_non_json_body() {
        let ErrorKind::ServerError { server_message, .. } = classify(
            502,
            &headers(&[("content-type", "text/plain")]),
            b"upstream connect error",
            &ctx(),
        ) else {
            panic!("expected ServerError");
        };
        assert_eq!(server_message, "upstream connect error");
    }
}
