//! `gea web <path>` — layer 0, the escape hatch below the escape hatch.
//!
//! `gea api` reaches anything under `/api/v1`. This reaches anything under the instance's web
//! root, which is where Gitea keeps the features it never gave an API — Projects above all.
//! The flags are `gea api`'s, deliberately, so the muscle memory transfers; only the root and
//! the credential differ.
//!
//! # The session lifecycle lives here
//!
//! [`gitea_core::web`] knows how to mint a session and how to recognise a lapsed one. It does
//! not know where credentials are stored or when to give up, because those are decisions about
//! *this* process. So the loop is here:
//!
//! 1. send with the session we have;
//! 2. if the server says it lapsed, mint a new one, **persist it**, and retry — once;
//! 3. if minting itself fails, the remember token is gone and only a password can help.
//!
//! Step 2 is bounded at one retry on purpose. Unbounded, a dead remember token becomes a hang;
//! at zero, every ordinary session expiry becomes a failed scheduled job. One is exactly the
//! number of legitimate re-mints a single request can need.
//!
//! Persisting *before* the retry is the rule [`crate::oauth_refresh`] records for the same
//! reason: a session used but not written down is one the next invocation has to mint again.

use std::io::Write;

use clap::{ArgMatches, Args as ClapArgs};
use gitea_core::ErrorKind;
use gitea_core::dry_run::{Withheld, WithheldRequest};
use gitea_core::error::{Error, Result, usage};
use gitea_core::http::Method;
use gitea_core::web::session;
use gitea_core::web::{Cookie, SESSION_COOKIE, WebBody, WebClient, WebCredential, WebResponse};

use crate::api::fields::{self, Typing};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

const ID_RAW_FIELD: &str = "web-raw-field";
const ID_FIELD: &str = "web-field";

/// How close to expiry the remember token has to be before it is worth interrupting about.
///
/// Three days, because this is the one failure that cannot self-heal: everything else in this
/// file recovers silently, so a scheduled job's log should show this warning several runs before
/// it ever shows a failure.
const EXPIRY_WARNING: jiff::SignedDuration = jiff::SignedDuration::from_hours(72);

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct WebArgs {
    /// `[METHOD] PATH` — the method is optional and may be given here or with `-X`.
    ///
    /// Accepting it positionally is a deviation from `gea api`, which takes `-X` only. It is
    /// deliberate: these routes are transcribed from a browser's network tab or from a `curl`
    /// line, where the method leads, and `gea web POST owner/repo/projects/3/12/move` is how
    /// everyone writes it down. A leading word is treated as a method only when it IS one, so a
    /// path can never be mistaken for one.
    #[arg(value_name = "[METHOD] PATH", num_args = 1..=2, required = true)]
    pub target: Vec<String>,

    /// HTTP method; inferred as GET, or POST when any field is given
    #[arg(short = 'X', long, value_name = "METHOD")]
    pub method: Option<String>,

    /// Add a string body parameter
    #[arg(short = 'f', long = "raw-field", id = ID_RAW_FIELD, value_name = "KEY=VALUE")]
    pub raw_field: Vec<String>,

    /// Add a typed body parameter; `@file` reads a file, `@-` reads stdin
    #[arg(short = 'F', long = "field", id = ID_FIELD, value_name = "KEY=VALUE")]
    pub field: Vec<String>,

    /// Send this file as the whole body; `-` reads stdin
    #[arg(long, value_name = "FILE")]
    pub input: Option<String>,

    /// Add a request header
    #[arg(short = 'H', long = "header", value_name = "KEY: VALUE")]
    pub header: Vec<String>,

    /// Print the status line and response headers
    #[arg(short = 'i', long)]
    pub include: bool,
}

const LONG_ABOUT: &str = "\
Call a route under the instance's web root, with a signed-in session.

For the parts of Gitea that have no REST API -- project boards above all.
These routes are undocumented and unversioned, and a token will not work on
them: Gitea answers one with the same redirect it gives a signed-out
request. Sign in first with `gea auth login --with-password`.

Prefer `gea api` whenever the endpoint exists there.

  gea web GET  myorg/myrepo/projects/3
  gea web POST myorg/myrepo/projects/3/12/move --input cards.json";

/// The methods recognised in the leading position.
///
/// A closed list, so that a repository called `Get` is a path and not a verb — the check is
/// exact and case-sensitive-insensitive only against these.
const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

impl WebArgs {
    /// Split `target` into an optional method and the path.
    fn split(&self) -> Result<(Option<String>, String)> {
        match self.target.as_slice() {
            [one] => {
                if METHODS.contains(&one.to_ascii_uppercase().as_str()) {
                    return Err(usage(format!(
                        "{one} is an HTTP method, not a path. Give the path too, as in \
                         `gea web {one} owner/repo/projects/3`."
                    )));
                }
                Ok((None, one.clone()))
            }
            [first, second] => {
                let m = first.to_ascii_uppercase();
                if !METHODS.contains(&m.as_str()) {
                    return Err(usage(format!(
                        "{first} is not an HTTP method. Write `gea web <METHOD> <PATH>`, or give \
                         the path alone."
                    )));
                }
                Ok((Some(m), second.clone()))
            }
            // clap enforces 1..=2, so this is unreachable in practice; an error beats a panic.
            _ => Err(usage("gea web takes a path, optionally preceded by an HTTP method")),
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &WebArgs, matches: &ArgMatches) -> Result<()> {
    // Web routes carry no `Link` header, so there is no next page to follow. Silently ignoring
    // the flag would hand back one page and let a script believe it had them all.
    if globals.paginate {
        return Err(usage(
            "--paginate does not work on web routes: they carry no Link header. Ask for the \
             page you want directly.",
        ));
    }

    let specs = ordered_fields(args, matches);
    let parsed = fields::parse(&specs, &mut crate::output::tty::stdin())?;
    let mut rt = Runtime::new(globals)?;
    crate::runtime::block_on(execute(&mut rt, globals, args, parsed))
}

/// The `-f`/`-F` values in the order the user typed them, which is the order they are sent.
fn ordered_fields(args: &WebArgs, matches: &ArgMatches) -> Vec<(Typing, String)> {
    let mut all: Vec<(usize, Typing, String)> = Vec::new();
    for (id, typing, values) in
        [(ID_RAW_FIELD, Typing::Raw, &args.raw_field), (ID_FIELD, Typing::Typed, &args.field)]
    {
        let indices: Vec<usize> = matches.indices_of(id).map(Iterator::collect).unwrap_or_default();
        for (n, value) in values.iter().enumerate() {
            all.push((indices.get(n).copied().unwrap_or(0), typing, value.clone()));
        }
    }
    all.sort_by_key(|(i, _, _)| *i);
    all.into_iter().map(|(_, t, v)| (t, v)).collect()
}

async fn execute(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    args: &WebArgs,
    parsed: Vec<fields::Field>,
) -> Result<()> {
    let (_, raw_path) = args.split()?;
    let method = method(args)?;
    let body = body_for(args, &parsed, &method)?;
    let path = substitute(&raw_path, rt, globals)?;
    // A page of a repository or its owner, on a host that is only a guess, is asked nowhere; nor
    // is an API route about a repository, reached through here as `gea api` reaches it.
    if names_an_owner(&path)
        || api_route_names_a_repository(&method, &path)
        || admin_route_names_repositories(&path)
    {
        rt.refuse_a_guessed_host(globals)?;
    }
    // Every output flag is checked before anything is sent — a bare `--csv`, a `--jq` that does
    // not compile — so a usage error never follows a write that already happened.
    let triad = crate::cmd::support::machine::Triad::untabled(globals)?;

    let m: Method = method.parse().map_err(|_| usage(format!("{method} is not an HTTP method")))?;
    let client = rt.web_client()?;
    let mut reached = Reached::No;
    // The form's fields, for where a write that made a repository may have led.
    let form = match &body {
        WebBody::Form(pairs) => pairs.clone(),
        _ => Vec::new(),
    };
    let sent = request(rt, m.clone(), &path, body, &mut reached).await;
    let resp = after_request(rt.term(), globals, sent, reached)?;
    outcome(rt.term(), globals, args, &triad, &resp)?;
    if let Some(note) = classify(&resp, &path, &m, &client, &form)? {
        crate::cmd::support::warn(&note);
    }
    Ok(())
}

/// [`write_outcome`], with `--output`'s file emptied when writing it fails (a `--jq` or
/// `--template` that fails on the answer, a full disk), as every error after the request is.
/// A failure reported after the response was written on purpose leaves what was written.
fn outcome(
    term: &crate::output::Term,
    globals: &GlobalOpts,
    args: &WebArgs,
    triad: &crate::cmd::support::machine::Triad,
    resp: &WebResponse,
) -> Result<()> {
    match emptied_on_error(term, globals, write_outcome(term, globals, args, triad, resp))? {
        Some(after_writing) => Err(after_writing),
        None => Ok(()),
    }
}

/// How far a request got: whether anything went out on the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reached {
    /// Nothing was sent: no session stored, no client, a sign-in prompt refused, a dry run.
    No,
    /// A sign-in or the request itself went out.
    Network,
}

/// The request's `result`, with `--output`'s file emptied on an error once something `reached`
/// the network ([`emptied_on_error`]). An error before anything was sent leaves the file as it
/// was: this run produced no answer to replace it with, and was never going to.
fn after_request<T>(
    term: &crate::output::Term,
    globals: &GlobalOpts,
    result: Result<T>,
    reached: Reached,
) -> Result<T> {
    match reached {
        Reached::Network => emptied_on_error(term, globals, result),
        Reached::No => result,
    }
}

/// `result`, with `--output`'s file emptied when it is an error: once the request has been
/// tried, a failure must not leave an earlier run's response there for a script to read as this
/// one's. A dry run never touches the file, so neither a withheld write nor any other error in
/// one empties it.
fn emptied_on_error<T>(
    term: &crate::output::Term,
    globals: &GlobalOpts,
    result: Result<T>,
) -> Result<T> {
    if let Err(e) = &result
        && !gitea_core::dry_run::withheld(e)
        && crate::session::dry_run().is_none()
    {
        let _ = crate::cmd::support::Emit::plain(globals).bind(term).nothing();
    }
    result
}

/// One authenticated web request, with the whole session lifecycle around it.
///
/// This is the single implementation of the mint/retry/persist rule described in the module
/// comment, and every web request goes through it. Two copies of a retry rule are two places
/// for it to drift, and that rule *is* the reliability story.
pub(crate) async fn request(
    rt: &mut Runtime,
    method: Method,
    path: &str,
    body: WebBody,
    reached: &mut Reached,
) -> Result<WebResponse> {
    let client = rt.web_client()?;
    // Withheld before the session is touched, so a dry run of a board move neither moves the
    // card nor spends a sign-in on finding out it would have. A read still goes through, and
    // still signs in if it has to: credential upkeep is what any read-only command does.
    if let Some(dry_run) = crate::session::dry_run()
        && !gitea_core::dry_run::is_read(&method)
    {
        let url = client.url_for(path)?;
        return Err(dry_run.log().withhold(Withheld::Request(WithheldRequest {
            method,
            url: gitea_core::http::redact::url(&url).into_owned(),
            body: gitea_core::dry_run::describe_web_body(&url, &body),
        })));
    }
    let mut cred = rt
        .load_web_credential()?
        .ok_or_else(|| Error::new(ErrorKind::WebSessionMissing { host: rt.host().to_string() }))?;

    warn_if_expiring(&cred);

    // No session yet is normal: a credential is stored the moment it is created, and its session
    // may since have been dropped. Minting now rather than sending a cookie-less request, which
    // would take the lapsed path anyway one round trip later.
    if cred.session.is_none() {
        *reached = Reached::Network;
        cred = renew(rt, &client, cred).await?;
    }

    *reached = Reached::Network;
    let resp = send(&client, method.clone(), path, body.clone(), &cred).await?;
    if !worth_renewing(&resp) {
        return Ok(resp);
    }
    // Exactly one retry. See the module comment.
    let cred = renew(rt, &client, cred).await?;
    send(&client, method, path, body, &cred).await
}

/// Whether a response is worth one retry with a fresh session.
///
/// `session::is_lapsed` covers the signal Gitea gives for a *public* resource: a `303` to
/// `/user/login`. A **private** one is different and the difference is easy to miss — Gitea
/// answers an unauthenticated request with `404`, deliberately, so that the existence of a
/// private repository is not disclosed by its error code. A dead session on a private repo is
/// therefore indistinguishable from a genuinely missing page, and treating only the `303` as
/// "lapsed" means the renewal never fires for exactly the repositories people most want this
/// for.
///
/// So a `404` earns one retry too. The cost is a single extra request on a genuinely missing
/// page, paid only by someone who already holds a session; the alternative is a feature that
/// silently stops working on private repositories the moment a session expires. The retry is
/// still bounded at one by the caller, so a real 404 fails as a 404.
fn worth_renewing(resp: &WebResponse) -> bool {
    session::is_lapsed(resp) || resp.status.as_u16() == 404
}

/// Mint a session and write it down *before* it is used.
async fn renew(rt: &mut Runtime, client: &WebClient, cred: WebCredential) -> Result<WebCredential> {
    let fresh = session::renew(client, cred).await?;
    rt.store_web_credential(&fresh)?;
    Ok(fresh)
}

async fn send(
    client: &WebClient,
    method: Method,
    path: &str,
    body: WebBody,
    cred: &WebCredential,
) -> Result<WebResponse> {
    let cookies = match &cred.session {
        Some(s) => vec![Cookie::new(SESSION_COOKIE, s.clone())],
        None => Vec::new(),
    };
    client.send(method, path, body, &cookies).await
}

/// One line, once, when the only unrecoverable failure is approaching.
fn warn_if_expiring(cred: &WebCredential) {
    if cred.is_expiring(EXPIRY_WARNING, jiff::Timestamp::now()) {
        crate::cmd::support::warn(&format!(
            "warning: the web session for {} lapses on {}; renew it with `gea auth login \
             --with-password`",
            crate::output::table::defang_line(&cred.user),
            cred.remember_expires_at.strftime("%Y-%m-%d")
        ));
    }
}

/// The method this invocation sends: what the request is built with, and what decides whether a
/// dry run treats it as a read ([`crate::cmd::policy::Effect::of`]).
pub fn method(args: &WebArgs) -> Result<String> {
    let (positional, _) = args.split()?;
    method_for(args, positional, !args.raw_field.is_empty() || !args.field.is_empty())
}

fn method_for(args: &WebArgs, positional: Option<String>, any_field: bool) -> Result<String> {
    match (&args.method, positional) {
        // Both given and disagreeing is a typo worth stopping for, not a precedence puzzle.
        (Some(flag), Some(pos)) if flag.to_ascii_uppercase() != pos => Err(usage(format!(
            "the method is given twice and they disagree: `{pos}` and `-X {flag}`"
        ))),
        (Some(m), _) => Ok(m.to_ascii_uppercase()),
        (None, Some(pos)) => Ok(pos),
        (None, None) if any_field || args.input.is_some() => Ok("POST".to_owned()),
        (None, None) => Ok("GET".to_owned()),
    }
}

fn body_for(args: &WebArgs, parsed: &[fields::Field], method: &str) -> Result<WebBody> {
    if let Some(source) = &args.input {
        let bytes = read_input(source, &mut crate::output::tty::stdin())?;
        return Ok(WebBody::Json(bytes));
    }
    if parsed.is_empty() || method == "GET" {
        return Ok(WebBody::None);
    }
    // Gitea's web routes are HTML forms except where its own JavaScript posts JSON, and a
    // form body is what `-f`/`-F` most nearly mean. `--input` is the way to send JSON.
    Ok(WebBody::Form(fields::to_query(parsed)))
}

fn read_input(source: &str, stdin: &mut dyn std::io::Read) -> Result<Vec<u8>> {
    if source == "-" {
        return crate::cmd::support::read_stdin_bytes("", stdin);
    }
    std::fs::read(source).map_err(|e| usage(format!("could not read {source}: {e}")))
}

/// `{owner}` and `{repo}` from the resolved repository, as `gea api` does.
fn substitute(path: &str, rt: &Runtime, globals: &GlobalOpts) -> Result<String> {
    if !path.contains('{') {
        return Ok(path.to_owned());
    }
    let repo = rt.repo(globals)?;
    Ok(path.replace("{owner}", &repo.slug.owner).replace("{repo}", &repo.slug.name))
}

/// What a response leaves on `--output`'s file or stdout. The body is written first even on a
/// failure when `-i` asked for it, so the user sees what the server said rather than only that it
/// said no; otherwise a failure writes nothing, but still replaces `--output`'s file, so a
/// script does not read an earlier run's answer as this one's.
fn write_outcome(
    term: &crate::output::Term,
    globals: &GlobalOpts,
    args: &WebArgs,
    triad: &crate::cmd::support::machine::Triad,
    resp: &WebResponse,
) -> Result<Option<gitea_core::Error>> {
    if args.include || resp.status.is_success() {
        write_response(term, globals, args, triad, resp)
    } else {
        crate::cmd::support::Emit::plain(globals).bind(term).nothing().map(|()| None)
    }
}

/// The response, on `--output`'s file or stdout: as it came under `-i`, through the
/// `--json`/`--jq`/`--template` pipeline when it is JSON, verbatim otherwise. `term` is the
/// terminal the command runs on; a file is drawn for as a pipe is.
///
/// `Ok(Some(e))` is a failure reported after what there was to write was written (an HTML
/// answer to `--jq`, whose `-i` headers are still shown): the caller fails with it, leaving the
/// file as written.
fn write_response(
    term: &crate::output::Term,
    globals: &GlobalOpts,
    args: &WebArgs,
    triad: &crate::cmd::support::machine::Triad,
    resp: &WebResponse,
) -> Result<Option<gitea_core::Error>> {
    let mut emit = crate::cmd::support::Emit::plain(globals).bind(term);
    let mut out: Vec<u8> = Vec::new();
    if args.include {
        writeln!(out, "HTTP/1.1 {}", resp.status)?;
        for (name, value) in &resp.headers {
            // A sign-in answer sets a session cookie, a bearer credential like a token: masked,
            // as `gea api -i` masks it.
            let value = value.to_str().unwrap_or("<binary>");
            writeln!(
                out,
                "{name}: {}",
                gitea_core::http::redact::header_value(name.as_str(), value)
            )?;
        }
        writeln!(out)?;
    }

    let looks_json = resp
        .headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.contains("json"));

    let wants_pipeline =
        globals.json.is_some() || globals.jq.is_some() || globals.template.is_some();

    // Whether the answer is HTML is known only once it has come back; the request has been
    // sent by then, and the message says so rather than reading as a refusal to send it.
    if wants_pipeline && !looks_json {
        // `-i` still shows the status and headers it asked for.
        emit.render_text(|w| w.write_all(&out))?;
        return Ok(Some(usage(format!(
            "the request was sent ({}), but this route answered HTML, which --json, --jq and \
             --template cannot filter. Drop them, or use -i to see the response as it came.",
            resp.status
        ))));
    }

    if looks_json {
        let value: serde_json::Value = match serde_json::from_slice(&resp.body) {
            Ok(value) => value,
            // `-i` asked to see the response as it came: written, then the error reported.
            Err(e) if args.include => {
                out.extend_from_slice(&resp.body);
                emit.render_text(|w| w.write_all(&out))?;
                return Ok(Some(usage(format!("the response is not valid JSON: {e}"))));
            }
            Err(e) => return Err(usage(format!("the response is not valid JSON: {e}"))),
        };
        triad.render(value, emit.term(), &mut out)?;
        // What `--json`, `--jq` or `--template` made is a document, written exactly as every
        // command writes its machine output; only the bare response is a view to filter.
        if wants_pipeline {
            return emit.render_screened(|w| w.write_all(&out)).map(|()| None);
        }
    } else {
        // The body's bytes: `render_text` writes them as they are into a pipe or a file (an
        // archive must arrive whole) and decodes them only for a terminal.
        out.extend_from_slice(&resp.body);
    }
    emit.render_text(|w| w.write_all(&out)).map(|()| None)
}

/// Turn a non-success status into a failure, the way `gea api` does.
///
/// Without this `gea web` exits 0 on a 404 or a 403, so a script cannot tell a refused write
/// from a successful one — and neither could this command's own integration tests, which is how
/// it was found.
fn classify(
    resp: &WebResponse,
    path: &str,
    method: &Method,
    client: &WebClient,
    form: &[(String, String)],
) -> Result<Option<String>> {
    // Not Modified is no redirect: the page is as the client already has it.
    if resp.status.is_success() || resp.status.as_u16() == 304 {
        return Ok(None);
    }
    // gea follows no redirect on a web route. After a write, a `302` or `303` back onto the
    // instance is how Gitea answers a form it took ("done, see there"): success, with where it
    // pointed said and not followed, since following it would send the session there. Any other
    // redirect is no success: Gitea redirects a renamed repository to its new name, and an
    // account that must change its password to that page.
    if matches!(resp.status.as_u16(), 301 | 302 | 303 | 307 | 308) {
        let location = resp.location().unwrap_or_default();
        let shown = gitea_core::http::redact::url(location);
        let write = !gitea_core::dry_run::is_read(method);
        // Gitea's sign-in and account pages are where it sends a request it did not act on.
        // A form Gitea refused redirects back with its error in the flash cookie.
        if let Some(said) = resp.flash_error() {
            return Err(Error::new(ErrorKind::UnexpectedStatus {
                status: resp.status.as_u16(),
                body_excerpt: format!("{path}: Gitea refused it: {said}"),
            }));
        }
        let done = write
            && matches!(resp.status.as_u16(), 302 | 303)
            && !client.is_account_detour(location);
        if done && client.holds(location) {
            return Ok(Some(format!(
                "note: {} {path}: done; the server pointed to {shown}, which gea web does not \
                 follow",
                resp.status
            )));
        }
        // On the instance's origin, outside its web root: Gitea behind a proxy that strips the
        // root's path points there after a write it took, at a page of the owner and repository
        // the write was about. Done, and said where it pointed. Anywhere else there (an SSO
        // proxy's sign-in, another application) is no "done": refused, saying the write may
        // have happened.
        if done && let Some(at) = client.origin_path(location) {
            if leads_to_the_routes_own_page(path, &at, form) {
                return Ok(Some(format!(
                    "note: {} {path}: done, most likely; the server pointed to {shown}, outside \
                     the instance's web root (a proxy in front that strips its path?), which gea \
                     web does not follow: check it there",
                    resp.status
                )));
            }
            return Err(Error::new(ErrorKind::UnexpectedStatus {
                status: resp.status.as_u16(),
                body_excerpt: format!(
                    "{path} redirected to {shown}, outside the instance's web root, which gea \
                     web does not follow; the write may have happened: check it there, or with -i"
                ),
            }));
        }
        return Err(Error::new(ErrorKind::UnexpectedStatus {
            status: resp.status.as_u16(),
            body_excerpt: format!(
                "{path} redirected to {}, which gea web does not follow; check it there, or \
                 with -i",
                if shown.is_empty() { "nowhere it named".into() } else { shown },
            ),
        }));
    }
    // Gitea answers a refused web write with a JSON `{"message": …}`; prefer its words.
    let said = serde_json::from_slice::<serde_json::Value>(&resp.body)
        .ok()
        .and_then(|v| v["message"].as_str().map(str::to_owned));
    Err(usage(match said {
        Some(m) => format!("{} {path}: {m}", resp.status.as_u16()),
        None => format!("{} {path}", resp.status),
    }))
}

/// Whether `path` is a site administrator's page of repositories (`admin/repos…`, also under
/// `-/admin/`): adopting, deleting or listing an instance's repositories, which a guessed
/// instance is no place for, as `admin repo` and `admin adopt` refuse it.
fn admin_route_names_repositories(path: &str) -> bool {
    let path = path.trim_start_matches('/');
    let path = path.strip_prefix("-/").unwrap_or(path);
    let mut segments = path.split(['/', '?', '#']);
    segments.next().is_some_and(|s| s.eq_ignore_ascii_case("admin"))
        && segments.next().is_some_and(|s| s.eq_ignore_ascii_case("repos"))
}

/// Whether `path` is an API route about one repository (`api/v1/…`, as
/// [`crate::api::names_repository`] decides it for `gea api`) or one owner's packages
/// (`api/packages/{owner}/…`, a registry's routes).
fn api_route_names_a_repository(method: &str, path: &str) -> bool {
    let path = path.trim_start_matches('/');
    let mut segments = path.split(['/', '?', '#']);
    let (api, packages, owner) = (segments.next(), segments.next(), segments.next());
    if api.is_some_and(|s| s.eq_ignore_ascii_case("api"))
        && packages.is_some_and(|s| s.eq_ignore_ascii_case("packages"))
        && owner.is_some_and(|o| !o.is_empty())
    {
        return true;
    }
    path.get(..7)
        .filter(|p| p.eq_ignore_ascii_case("api/v1/"))
        .and_then(|_| path.get(6..))
        .is_some_and(|rest| crate::api::names_repository(&method.to_ascii_uppercase(), rest))
}

/// Whether `path`, a web route, is a page of an owner or a repository (`o/r/projects/3`): every
/// route but Gitea's own top-level ones, which no owner's name can take. Those are Gitea's
/// reserved user names (`reservedUsernames` in `models/user/user.go`), less the two that are
/// accounts (`ghost`, `gitea-actions`), whose pages are an owner's, and less `org` and `repo`,
/// whose pages act on an organization's or a new repository; with the routes Gitea serves
/// at the top level outside it (`admin`, `-`, `healthz`, `devtest`, …) and the icons a browser
/// asks for there.
fn names_an_owner(path: &str) -> bool {
    const GITEA_S_OWN: &[&str] = &[
        // models/user/user.go, reservedUsernames.
        "",
        ".",
        "..",
        ".well-known",
        "api",
        "metrics",
        "v2",
        "assets",
        "attachments",
        "avatar",
        "avatars",
        "repo-avatars",
        "captcha",
        "login",
        // Not `org` (`org/NAME/…` is that organization's) nor `repo` (`repo/create`,
        // `repo/migrate`, `repo/fork/ID` make a repository): both act on an instance's
        // repositories, which a guessed instance is no place for.
        "user",
        "explore",
        "issues",
        "pulls",
        "milestones",
        "notifications",
        "favicon.ico",
        "manifest.json",
        "robots.txt",
        "sitemap.xml",
        "ssh_info",
        "swagger.v1.json",
        "openapi3.v1.json",
        // Served at the top level besides.
        "-",
        "admin",
        "devtest",
        "healthz",
        "help",
        "install",
        "user-avatars",
        "favicon.svg",
        "apple-touch-icon.png",
        "serviceworker.js",
    ];
    // Gitea's own routes under `org/` (routers/web/web.go): making an organization, and a
    // team's invitation; every other `org/NAME/…` is that organization's.
    const ORG_S_OWN: &[&str] = &["create", "invite"];
    let mut segments = path.trim_start_matches('/').split(['/', '?', '#']);
    let first = segments.next().unwrap_or_default();
    if first.eq_ignore_ascii_case("org")
        && segments.next().is_some_and(|s| ORG_S_OWN.iter().any(|own| own.eq_ignore_ascii_case(s)))
    {
        return false;
    }
    !GITEA_S_OWN.iter().any(|own| own.eq_ignore_ascii_case(first))
}

/// Whether `at`, a redirect's path from the origin's root, is a page of the owner and repository
/// (or the owner alone) the web route `path` is about: where Gitea, behind a proxy that strips
/// its web root, sends a write it took (`o/r/projects/new` to `/o/r/projects/3`).
///
/// Gitea's own `repo/…` routes (create, migrate, fork) make a repository, and lead to its page:
/// the one the form (`form`) named by `repo_name`, under its `owner` when it gives one, or that
/// owner's page. `org/NAME/…` is `NAME`'s, and leads to its pages, under `org/` or not.
fn leads_to_the_routes_own_page(path: &str, at: &str, form: &[(String, String)]) -> bool {
    let route: Vec<&str> = path
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut page: Vec<&str> = at.split('/').filter(|s| !s.is_empty()).collect();
    let is = |s: Option<&&str>, word: &str| s.is_some_and(|s| s.eq_ignore_ascii_case(word));
    if is(route.first(), "repo") {
        // The repository the form named (`repo_name`, under `owner` when the form gives one),
        // or that owner's own page; nothing else, an SSO proxy's `/oauth2/start` included.
        let field = |name: &str| {
            form.iter().find(|(k, _)| k == name).map(|(_, v)| v.trim()).filter(|v| !v.is_empty())
        };
        let (repo, owner) = (field("repo_name"), field("owner"));
        let owner_is = |p: &str| owner.is_none_or(|o| o.eq_ignore_ascii_case(p));
        return match page.as_slice() {
            [o] => owner.is_some_and(|w| w.eq_ignore_ascii_case(o)),
            [o, r, ..] => {
                names_an_owner(o) && repo.is_some_and(|n| n.eq_ignore_ascii_case(r)) && owner_is(o)
            }
            [] => false,
        };
    }
    let route = if is(route.first(), "org") {
        if is(page.first(), "org") {
            page.remove(0);
        }
        // The organization alone: `org/acme/settings` is acme's, and no repository's.
        &route[1..route.len().min(2)]
    } else {
        &route[..]
    };
    let owner_and_repo = route.len().min(2);
    // The owner alone (`/o`), or the owner and the repository; compared as far as the page goes.
    owner_and_repo > 0
        && !page.is_empty()
        && route[..owner_and_repo].iter().zip(&page).all(|(r, p)| r.eq_ignore_ascii_case(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a write Gitea answered with a redirect to the owner's own page (a
    /// repository deleted, the org's page next), behind a proxy that strips the web root, taken
    /// for a failure: the doc says the owner alone counts, and now it does. Another owner, or a
    /// sign-in page, still does not.
    #[test]
    fn a_redirect_to_the_routes_owner_alone_is_its_own_page() {
        assert!(leads_to_the_routes_own_page("o/r/settings", "/o", &[]));
        assert!(leads_to_the_routes_own_page("o/r/projects/new", "/O/r/projects/3", &[]));
        assert!(!leads_to_the_routes_own_page("o/r/settings", "/p", &[]));
        assert!(!leads_to_the_routes_own_page("o/r/settings", "/sso/login", &[]));
        assert!(!leads_to_the_routes_own_page("o/r/settings", "/", &[]));
    }

    /// Bug this prevents: a write under Gitea's own `repo/` (create, migrate, fork) or `org/NAME`
    /// routes taken for a failure when Gitea, behind a proxy that strips its web root, sent it to
    /// the page it made: the new repository's, the organization's. `repo/…` leads to any owner's
    /// repository; `org/NAME/…` to `NAME`'s pages, under `org/` or not.
    #[test]
    fn a_route_of_gitea_s_own_leads_to_the_page_it_made() {
        let form = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
        };
        let named = form(&[("uid", "1"), ("repo_name", "new")]);
        assert!(leads_to_the_routes_own_page("repo/create", "/me/new", &named));
        assert!(leads_to_the_routes_own_page("repo/migrate", "/acme/new", &named));
        let owned = form(&[("owner", "acme"), ("repo_name", "new")]);
        assert!(leads_to_the_routes_own_page("repo/fork/12", "/acme/new", &owned));
        assert!(leads_to_the_routes_own_page("repo/fork/12", "/acme", &owned));
        assert!(!leads_to_the_routes_own_page("repo/fork/12", "/other/new", &owned));
        // Bug this prevents: any `/X/Y` taken for the repository made, an oauth2-proxy's
        // `/oauth2/start` among them, so a write it never let through was "done".
        assert!(!leads_to_the_routes_own_page("repo/create", "/oauth2/start", &named));
        assert!(!leads_to_the_routes_own_page("repo/create", "/me/other", &named));
        assert!(!leads_to_the_routes_own_page("repo/create", "/me/new", &[]));
        assert!(!leads_to_the_routes_own_page("repo/create", "/me", &named));
        assert!(!leads_to_the_routes_own_page("repo/create", "/user/login", &named));
        assert!(leads_to_the_routes_own_page("org/acme/settings", "/org/acme/settings", &[]));
        assert!(leads_to_the_routes_own_page("org/acme/teams/new", "/org/acme/teams/devs", &[]));
        assert!(leads_to_the_routes_own_page("org/acme/settings", "/acme", &[]));
        assert!(!leads_to_the_routes_own_page("org/acme/settings", "/org/other", &[]));
        assert!(!leads_to_the_routes_own_page("org/acme/settings", "/other", &[]));
    }

    /// Bug this prevents: a page of Gitea's own outside an owner's namespace (`.well-known/…`,
    /// `avatar/…`, the container registry's `v2/…`) refused in a checkout that could be on two
    /// instances, as if it named an owner. Gitea's reserved top-level names are its own.
    #[test]
    fn gitea_s_own_top_level_routes_name_no_owner() {
        for path in [
            ".well-known/openid-configuration",
            "avatar/0123abcd",
            "avatars/9",
            "repo-avatars/9",
            "v2/",
            "sitemap.xml",
            "ssh_info",
            "openapi3.v1.json",
            "user/settings",
            "explore/repos",
            // Bug this prevents: Gitea's fixed `org/` routes (making an organization, a team's
            // invitation) taken for an organization named `create` or `invite`, and refused.
            "org/create",
            "org/invite/abc123",
        ] {
            assert!(!names_an_owner(path), "{path}");
        }
        // `org/NAME/…` is that organization's; `repo/create`, `repo/migrate`, `repo/fork/ID` make
        // a repository on an instance: guessing it would act on the wrong one.
        for path in [
            "o/r/settings",
            "acme",
            "o/r/projects/3",
            "ghost",
            "org/acme/settings",
            "repo/create",
            "repo/migrate",
            "repo/fork/12",
        ] {
            assert!(names_an_owner(path), "{path}");
        }
    }

    /// Bug this prevents: `gea web … --output page.json` printing the response on stdout and
    /// leaving the file unwritten, because the response bypassed the output facade.
    #[test]
    fn the_response_goes_to_the_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.json");
        let globals = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let mut resp = WebResponse {
            status: "200".parse().unwrap(),
            headers: Default::default(),
            body: bytes::Bytes::from_static(br#"{"ok":true}"#),
        };
        resp.headers.insert("content-type", "application/json".parse().unwrap());
        let triad = crate::cmd::support::machine::Triad::untabled(&globals).unwrap();
        let printed = crate::output::capture::install();
        let tty = crate::output::Term { tty: true, width: 80, color: true, hyperlinks: true };
        let written = write_response(&tty, &globals, &args(&["o/r/projects"]), &triad, &resp);
        crate::output::capture::release();
        written.unwrap();
        assert_eq!(printed.text(), "", "nothing reaches stdout when --output names a file");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"ok\":true}\n");
    }

    /// Bug this prevents: `gea web … --jq .name` on a terminal writing the filter's answer
    /// through the human-view filter, so a value came out escaped where every other command's
    /// `--jq` prints it as it is. `--json` and `--jq` output is a document, written exactly.
    #[test]
    fn jq_output_on_a_terminal_is_exact() {
        let globals = GlobalOpts { jq: Some(".name".to_owned()), ..GlobalOpts::default() };
        let mut resp = WebResponse {
            status: "200".parse().unwrap(),
            headers: Default::default(),
            body: bytes::Bytes::from_static(b"{\"name\":\"a\\u202eb\"}"),
        };
        resp.headers.insert("content-type", "application/json".parse().unwrap());
        let triad = crate::cmd::support::machine::Triad::untabled(&globals).unwrap();
        let printed = crate::output::capture::install();
        let tty = crate::output::Term { tty: true, width: 80, color: false, hyperlinks: false };
        let written = write_response(&tty, &globals, &args(&["o/r/projects"]), &triad, &resp);
        crate::output::capture::release();
        written.unwrap();
        assert_eq!(printed.text(), "a\u{202e}b\n");
    }

    /// Bug this prevents: a refused request leaving an earlier run's response in `--output`'s
    /// file, so a script that reads it after a 404 takes the old answer for this one.
    #[test]
    fn a_failed_request_still_replaces_the_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.json");
        std::fs::write(&path, "an earlier run's response\n").unwrap();
        let globals = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let resp = WebResponse {
            status: "404".parse().unwrap(),
            headers: Default::default(),
            body: bytes::Bytes::from_static(b"not found"),
        };
        let triad = crate::cmd::support::machine::Triad::untabled(&globals).unwrap();
        let term = crate::output::Term::piped();
        write_outcome(&term, &globals, &args(&["o/r/projects"]), &triad, &resp).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    /// Bug this prevents: a request that failed on the way (the connection refused) or a JSON
    /// answer that would not parse leaving an earlier run's response in `--output`'s file, for
    /// a script to read as this one's. Every error after the request is tried empties it.
    #[test]
    fn every_error_after_the_request_empties_the_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.json");
        let globals = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let term = crate::output::Term::piped();

        std::fs::write(&path, "an earlier run's response\n").unwrap();
        let failed: Result<()> = Err(usage("connection refused"));
        assert!(emptied_on_error(&term, &globals, failed).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");

        std::fs::write(&path, "an earlier run's response\n").unwrap();
        let mut resp = WebResponse {
            status: "200".parse().unwrap(),
            headers: Default::default(),
            body: bytes::Bytes::from_static(b"{not json"),
        };
        resp.headers.insert("content-type", "application/json".parse().unwrap());
        let triad = crate::cmd::support::machine::Triad::untabled(&globals).unwrap();
        let written = outcome(&term, &globals, &args(&["o/r/projects"]), &triad, &resp);
        assert!(written.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    /// Bug this prevents: `gea web POST … --dry-run --output f` emptying `f`, an earlier
    /// run's answer, though a dry run touches nothing: the withheld write came back as an
    /// error, and every error emptied the file. A dry run, and a withheld write, leave it.
    #[test]
    fn a_dry_run_leaves_the_output_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.json");
        std::fs::write(&path, "kept\n").unwrap();
        let globals = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let term = crate::output::Term::piped();
        let withheld = gitea_core::Error::new(gitea_core::error::ErrorKind::DryRunWithheld {
            what: "POST /o/r/projects".to_owned(),
        });
        assert!(emptied_on_error::<()>(&term, &globals, Err(withheld)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept\n");
        crate::session::begin(&GlobalOpts { dry_run: true, ..globals.clone() });
        assert!(emptied_on_error::<()>(&term, &globals, Err(usage("refused"))).is_err());
        crate::session::begin(&GlobalOpts::default());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept\n");
    }

    /// Bug this prevents: a `--jq` that fails on the answer (`.a.b` where `.a` is a number)
    /// leaving an earlier run's response in `--output`'s file. Writing the outcome is under the
    /// same rule as the request: an error empties the file.
    #[test]
    fn a_filter_that_fails_on_the_answer_empties_the_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.json");
        std::fs::write(&path, "an earlier run's response\n").unwrap();
        let globals = GlobalOpts {
            output: Some(path.clone()),
            jq: Some(".a.b".to_owned()),
            ..GlobalOpts::default()
        };
        let mut resp = WebResponse {
            status: "200".parse().unwrap(),
            headers: Default::default(),
            body: bytes::Bytes::from_static(br#"{"a":1}"#),
        };
        resp.headers.insert("content-type", "application/json".parse().unwrap());
        let triad = crate::cmd::support::machine::Triad::untabled(&globals).unwrap();
        let term = crate::output::Term::piped();
        assert!(outcome(&term, &globals, &args(&["o/r/projects"]), &triad, &resp).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    /// Bug this prevents: `gea web … --output f` with no web session stored emptying `f`,
    /// an earlier run's answer, though nothing was sent: the missing session, a client that
    /// could not be built and a refused sign-in prompt all fail before the network. Only an
    /// error after a request (or a sign-in) went out empties the file.
    #[test]
    fn an_error_before_anything_is_sent_leaves_the_output_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.json");
        let globals = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let term = crate::output::Term::piped();
        let missing = || -> Result<()> {
            Err(gitea_core::Error::new(gitea_core::error::ErrorKind::WebSessionMissing {
                host: "git.example.org".to_owned(),
            }))
        };
        std::fs::write(&path, "kept\n").unwrap();
        assert!(after_request(&term, &globals, missing(), Reached::No).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept\n");
        assert!(after_request(&term, &globals, missing(), Reached::Network).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    /// Bug this prevents: `gea web -i …` on a route that says JSON but sends something else
    /// losing the status line, the headers and the body `-i` asked to see, and emptying
    /// `--output`, because the parse error returned before anything was written. Under `-i`
    /// the response is written as it came, then the error reported.
    #[test]
    fn include_keeps_the_response_when_its_json_does_not_parse() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page");
        let globals = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let mut resp = WebResponse {
            status: "200".parse().unwrap(),
            headers: Default::default(),
            body: bytes::Bytes::from_static(b"{not json"),
        };
        resp.headers.insert("content-type", "application/json".parse().unwrap());
        let triad = crate::cmd::support::machine::Triad::untabled(&globals).unwrap();
        let mut with_i = args(&["o/r/projects"]);
        with_i.include = true;
        let term = crate::output::Term::piped();
        assert!(outcome(&term, &globals, &with_i, &triad, &resp).is_err());
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with("HTTP/1.1 200"), "{written:?}");
        assert!(written.contains("content-type: application/json"), "{written:?}");
        assert!(written.ends_with("{not json"), "{written:?}");
    }

    /// Bug this prevents: `gea web o/r/archive/main.zip --output main.zip` writing a broken
    /// archive, because a body that was not JSON went through lossy UTF-8 decoding, so every
    /// invalid byte became U+FFFD. Into a pipe or a file the body is its exact bytes; only a
    /// terminal decodes it.
    #[test]
    fn a_binary_body_is_written_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.zip");
        let globals = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        let body: &[u8] = b"PK\x03\x04\xff\xfe\x00binary";
        let mut resp = WebResponse {
            status: "200".parse().unwrap(),
            headers: Default::default(),
            body: bytes::Bytes::from_static(b"PK\x03\x04\xff\xfe\x00binary"),
        };
        resp.headers.insert("content-type", "application/zip".parse().unwrap());
        let triad = crate::cmd::support::machine::Triad::untabled(&globals).unwrap();
        let term = crate::output::Term::piped();
        outcome(&term, &globals, &args(&["o/r/archive/main.zip"]), &triad, &resp).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), body);
    }

    fn args(target: &[&str]) -> WebArgs {
        WebArgs {
            target: target.iter().map(|s| (*s).to_owned()).collect(),
            method: None,
            raw_field: Vec::new(),
            field: Vec::new(),
            input: None,
            header: Vec::new(),
            include: false,
        }
    }

    /// Bug this prevents: a redirect from a web route reported as success, exit 0, though Gitea
    /// answers a renamed repository and an account that must change its password with one. A
    /// write's `302`/`303` back onto the instance is Gitea's "done", and is success, said; any
    /// other redirect fails, and not as a usage error.
    #[test]
    fn only_a_writes_redirect_onto_the_instance_is_success() {
        let answer = |status: u16, location: Option<&str>| {
            let mut resp = WebResponse {
                status: status.to_string().parse().unwrap(),
                headers: Default::default(),
                body: Default::default(),
            };
            if let Some(l) = location {
                resp.headers.insert("location", l.parse().unwrap());
            }
            resp
        };
        let client = WebClient::new("https://h.example/gitea", "gea/test").unwrap();
        let (get, post) = (Method::GET, Method::POST);
        let ok = |s, l, m: &Method| classify(&answer(s, l), "o/r/projects", m, &client, &[]);
        assert_eq!(ok(200, None, &get).unwrap(), None);
        // Not Modified is no redirect: the page is as the client has it.
        assert_eq!(ok(304, None, &get).unwrap(), None);
        assert_eq!(ok(304, None, &post).unwrap(), None);
        for (status, location) in
            [(303, "/gitea/o/r/projects/3"), (302, "https://h.example/gitea/o/r")]
        {
            let note = ok(status, Some(location), &post).unwrap().expect("said");
            assert!(note.contains(location), "{note}");
        }
        // A proxy that strips the sub-path in front of Gitea: Gitea's own "done, see there"
        // points outside the saved web root, on the same origin. Done, and said where.
        for location in ["/o/r/projects/3", "https://h.example/o/r"] {
            let note = ok(303, Some(location), &post).unwrap().expect("said");
            assert!(note.contains("outside") && note.contains(location), "{note}");
        }
        // Anywhere else on the origin (an SSO proxy's sign-in, another application) is no
        // "done": refused, saying the write may have happened.
        for location in ["/oauth2/start?rd=%2Fgitea%2Fo%2Fr", "/other-app/x", "/x/y/z"] {
            let e = ok(303, Some(location), &post).unwrap_err();
            assert_eq!(e.exit_code(), 1, "{location}: {e}");
            let shown = gitea_core::error::render::render(
                &e,
                gitea_core::error::render::Color::from_tty(false),
            );
            assert!(shown.contains("may have happened"), "{location}: {shown}");
        }
        for (status, location, method) in [
            (303, Some("/gitea/o/r/projects"), &get),
            (307, Some("/gitea/o/r/projects"), &post),
            // Where Gitea sends a write it did not act on, behind a proxy that strips the path.
            (303, Some("/user/login?redirect_to=%2Fo%2Fr"), &post),
            (303, Some("https://evil.example/x?token=s3cret"), &post),
            (302, None, &post),
            (301, Some("/gitea/new/r/projects"), &get),
            // Where Gitea sends a write it did not act on.
            (303, Some("/gitea/user/login?redirect_to=%2Fgitea%2Fo%2Fr"), &post),
            (302, Some("/gitea/user/settings/change_password"), &post),
            (302, Some("/gitea/user/activate"), &post),
            (303, Some("https://h.example/gitea/user/two_factor"), &post),
            (302, Some("/gitea/user/webauthn"), &post),
            (302, Some("/gitea/user/link_account"), &post),
            (302, Some("/gitea/user/login/openid"), &post),
        ] {
            let e = ok(status, location, method).unwrap_err();
            assert_eq!(e.exit_code(), 1, "{status} {location:?}: {e}");
            assert!(!e.to_string().contains("s3cret"), "{e}");
        }
        // A form Gitea refused comes back to itself with the error in its flash cookie: no
        // success, and Gitea's words said.
        for cookie in [
            "gitea_flash=error%3DThe%2Bname%2Bis%2Balready%2Btaken; Path=/",
            "gitea_flash=error=The+name+is+already+taken; Path=/",
        ] {
            let mut refused = answer(303, Some("/gitea/o/r/projects/new"));
            refused.headers.insert("set-cookie", cookie.parse().unwrap());
            let e = classify(&refused, "o/r/projects/new", &post, &client, &[]).unwrap_err();
            assert_eq!(e.exit_code(), 1, "{cookie}");
            let shown = gitea_core::error::render::render(
                &e,
                gitea_core::error::render::Color::from_tty(false),
            );
            assert!(shown.contains("The name is already taken"), "{cookie}: {shown}");
        }
        let mut done = answer(303, Some("/gitea/o/r/projects/3"));
        done.headers.insert("set-cookie", "gitea_flash=success%3DCreated; Path=/".parse().unwrap());
        assert!(classify(&done, "o/r/projects/new", &post, &client, &[]).unwrap().is_some());
    }

    #[test]
    fn a_leading_http_method_is_recognised_and_a_path_is_not() {
        let (m, p) = args(&["POST", "o/r/projects/3/12/move"]).split().expect("splits");
        assert_eq!(m.as_deref(), Some("POST"));
        assert_eq!(p, "o/r/projects/3/12/move");

        let (m, p) = args(&["o/r/projects/3"]).split().expect("splits");
        assert_eq!(m, None);
        assert_eq!(p, "o/r/projects/3");
    }

    /// Bug this prevents: a repository or owner whose name happens to read like a verb being
    /// swallowed as the method, leaving the real path missing.
    #[test]
    fn only_an_exact_http_method_leads() {
        let err = args(&["getting", "o/r/x"]).split().expect_err("refuses");
        assert!(err.to_string().contains("not an HTTP method"), "{err}");
        // And a single path that merely starts with those letters is a path.
        let (m, p) = args(&["getty/repo/projects/1"]).split().expect("splits");
        assert_eq!(m, None);
        assert_eq!(p, "getty/repo/projects/1");
    }

    /// A method with no path is a truncated command line, and guessing a path would be worse
    /// than saying so.
    #[test]
    fn a_method_alone_is_refused_with_the_shape_to_use() {
        let err = args(&["POST"]).split().expect_err("refuses");
        assert!(err.to_string().contains("gea web POST"), "{err}");
    }

    #[test]
    fn the_method_given_twice_and_disagreeing_is_an_error_not_a_precedence_puzzle() {
        let mut a = args(&["POST", "o/r/x"]);
        a.method = Some("delete".to_owned());
        let err = method_for(&a, Some("POST".to_owned()), false).expect_err("refuses");
        assert!(err.to_string().contains("disagree"), "{err}");

        // Agreeing in different cases is fine.
        let mut a = args(&["POST", "o/r/x"]);
        a.method = Some("post".to_owned());
        assert_eq!(method_for(&a, Some("POST".to_owned()), false).expect("agrees"), "POST");
    }

    #[test]
    fn the_method_is_inferred_the_way_gea_api_infers_it() {
        assert_eq!(method_for(&args(&["o/r/x"]), None, false).expect("get"), "GET");
        assert_eq!(method_for(&args(&["o/r/x"]), None, true).expect("post"), "POST");
        let mut a = args(&["o/r/x"]);
        a.input = Some("-".to_owned());
        assert_eq!(method_for(&a, None, false).expect("post"), "POST");
    }
}
