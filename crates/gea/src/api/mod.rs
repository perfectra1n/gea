//! Layer 1: `gea api <endpoint>`, modelled on `gh api`.
//!
//! The escape hatch. Every endpoint on the instance is reachable here whether or not the
//! specification this build was generated from mentions it, which is what makes `gea` useful
//! against a Gitea newer than the pinned spec — and what makes it possible to answer "does
//! this instance support X?" without waiting for a release.
//!
//! Deliberate choices, in the order they bite:
//!
//! * **The endpoint is a REST path, and `/api/v1` is optional.** `user`, `/user`, and
//!   `api/v1/user` are the same request. People paste all three out of documentation, and
//!   turning the third into `/api/v1/api/v1/user` would 404 with no hint why.
//! * **`{owner}`, `{repo}`, and `{branch}` are substituted from resolved context**, so
//!   `gea api 'repos/{owner}/{repo}/pulls'` works inside a clone. Context is resolved only
//!   when a placeholder actually needs it — shelling out to `git` for `gea api version` would
//!   be pure cost.
//! * **The method is inferred: `GET`, or `POST` once any field is supplied.** That is `gh`'s
//!   rule and it is right far more often than it is wrong; `-X` overrides it.
//! * **Errors go through the runtime's classifier, not through the body.** A 404 becomes the
//!   three-part diagnostic with its remedy, and `-i` is how you see the raw body anyway.

pub mod fields;
pub mod paginate;

use std::borrow::Cow;
use std::io::Write;

use clap::{ArgMatches, Args};
use gitea_core::context::{RepoContext, RepoSource};
use gitea_core::error::{Error, ErrorKind, Result, usage};
use gitea_core::http::{Accept, Body, Client, Mime, RawResponse, Request, encode, redact};
use gitea_core::types::RepoSlug;
use serde_json::Value;

use crate::cmd::support::{self, machine::Triad};
use crate::global::GlobalOpts;
use crate::output::{self, Pipeline};
use crate::runtime::Runtime;

use fields::Typing;

/// Argument ids, spelled out so the interleaving read in [`ordered_fields`] cannot silently
/// stop matching the derive's generated names.
const ID_RAW_FIELD: &str = "raw-field";
const ID_FIELD: &str = "field";

#[derive(Debug, Clone, Args)]
pub struct ApiArgs {
    /// The endpoint path, e.g. `user`, `repos/{owner}/{repo}/pulls`, `/version`.
    #[arg(value_name = "ENDPOINT")]
    pub endpoint: String,

    /// HTTP method. Inferred as GET, or POST when any field is supplied.
    #[arg(short = 'X', long, value_name = "METHOD")]
    pub method: Option<String>,

    /// Add a string field: `-f title=hi`. Always a JSON string, never a number or a boolean.
    #[arg(short = 'f', long = "raw-field", id = ID_RAW_FIELD, value_name = "KEY=VALUE")]
    pub raw_field: Vec<String>,

    /// Add a typed field: `-F draft=true`, `-F milestone=3`, `-F body=@notes.md`, `-F body=@-`.
    #[arg(short = 'F', long = "field", id = ID_FIELD, value_name = "KEY=VALUE")]
    pub field: Vec<String>,

    /// Read the whole request body from a file; `-` reads stdin. Field flags then become query
    /// parameters.
    #[arg(long, value_name = "FILE")]
    pub input: Option<String>,

    /// Add a request header: `-H 'Accept: text/plain'`.
    #[arg(short = 'H', long = "header", value_name = "KEY: VALUE")]
    pub header: Vec<String>,

    /// Print the response status line and headers before the body.
    #[arg(short = 'i', long)]
    pub include: bool,

    /// With --paginate, return every page wrapped in one JSON array.
    #[arg(long)]
    pub slurp: bool,

    /// Do not print the response body.
    #[arg(long)]
    pub silent: bool,

    /// Print the request and the response status and headers to stderr.
    #[arg(long)]
    pub verbose: bool,
}

/// Entry point from `main`.
///
/// `matches` is the `api` subcommand's own matches, needed for one thing the derive cannot
/// give: the *interleaved* order of `-f` and `-F`, which `labels[]=a labels[]=b` depends on.
pub fn run(globals: &GlobalOpts, args: &ApiArgs, matches: &ArgMatches) -> Result<()> {
    // Everything that can be decided from the command line alone is decided **before** the
    // runtime is built, so a mistyped `--jq`, a field written without an `=`, or a bare `--json`
    // is a usage error rather than `no Gitea host is set up yet`. Reporting a configuration
    // problem for a typo sends the user to fix the wrong thing.
    let mut stdin = crate::output::tty::stdin();
    let parsed = fields::parse(&ordered_fields(args, matches), &mut stdin)?;
    let method = method(args, globals)?;
    let parts = compile_output(globals)?;

    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        execute(&rt, globals, args, &parsed, &method, &parts).await
    })
}

/// `-f` and `-F` values in the order they appeared on the command line.
///
/// clap hands each flag back as its own `Vec`, which loses the interleaving. `indices_of` is the
/// only way to recover it, and it matters: `-f 'labels[]' -F 'labels[]=4'` and the reverse mean
/// different things.
fn ordered_fields(args: &ApiArgs, matches: &ArgMatches) -> Vec<(Typing, String)> {
    let mut indexed: Vec<(usize, Typing, String)> = Vec::new();
    for (id, typing, values) in
        [(ID_RAW_FIELD, Typing::Raw, &args.raw_field), (ID_FIELD, Typing::Typed, &args.field)]
    {
        match matches.indices_of(id) {
            Some(idx) => {
                for (i, v) in idx.zip(values) {
                    indexed.push((i, typing, v.clone()));
                }
            }
            // No indices means the argument is absent; fall back to the declared order so this
            // still works if the function is called with hand-built matches.
            None => indexed.extend(values.iter().map(|v| (usize::MAX, typing, v.clone()))),
        }
    }
    indexed.sort_by_key(|(i, _, _)| *i);
    indexed.into_iter().map(|(_, t, v)| (t, v)).collect()
}

async fn execute(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ApiArgs,
    parsed: &[fields::Field],
    method: &str,
    parts: &Triad,
) -> Result<()> {
    // Fields cannot be a body when the method has no body, and cannot be a body when `--input`
    // already is one. Both cases send them as query parameters — which is what `gh` does, and
    // is the only reading that does not silently discard them.
    let fields_to_query = args.input.is_some() || method == "GET" || method == "HEAD";

    let (path, endpoint_query) = endpoint_path(method, &args.endpoint, rt, globals).await?;
    let mut req = Request::get(path).accept(Accept::Json);
    set_method(&mut req, method)?;

    // Before the `-f`/`-F` fields, so the order on the wire matches the order the user typed.
    for (key, value) in endpoint_query {
        req = req.query(key, value);
    }

    if fields_to_query {
        for (key, value) in fields::to_query(parsed) {
            req = req.query(key, value);
        }
    }

    req.body = match (&args.input, parsed.is_empty(), fields_to_query) {
        (Some(source), _, _) => Body::Json(read_input(source, &mut crate::output::tty::stdin())?),
        (None, false, false) => {
            let body = fields::to_body(parsed)?;
            serde_json::to_vec(&body)
                .map(Body::Json)
                .map_err(|e| usage(format!("could not serialise the request body: {e}")))?
        }
        _ => Body::None,
    };

    for h in &args.header {
        let (name, value) = split_header(h)?;
        req = req.header(name, value);
    }

    rt.trace(&format!("{} {}", req.method, redact::url(&request_line(rt.client(), &req))));
    if args.verbose {
        trace_request(rt.client(), &req, &args.header);
    }

    let pipeline = parts.pipeline();

    if globals.paginate {
        return paginated(rt, globals, args, &req, &pipeline).await;
    }
    single(rt, globals, args, req, &pipeline).await
}

/// The `--json`/`--jq`/`--template`/`--csv` pipeline for an arbitrary endpoint.
///
/// Layer 1 talks to endpoints this build may know nothing about, so there is no field table to
/// list — and inventing one from the first response would answer a different question than
/// "what can I select?". So a bare `--json` is refused here rather than meaning "everything".
fn compile_output(globals: &GlobalOpts) -> Result<Triad> {
    if globals.json.as_deref() == Some("") {
        // One line, because the renderer restates a `Usage` message as both the headline and
        // the `problem:` fact; a paragraph here would be printed twice.
        let flag = globals.fields_flag();
        return Err(usage(format!(
            "gea api cannot list fields for arbitrary endpoints. Specify {flag} id,name, inspect with --jq keys, or list fields with `gea raw GROUP OP {flag}`."
        )));
    }
    Triad::untabled(globals)
}

// ------------------------------------------------------------------------------ one request

async fn single(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ApiArgs,
    req: Request,
    pipeline: &Pipeline<'_>,
) -> Result<()> {
    // `raw` rather than `value`: it does not turn a non-2xx into an `Err`, which is what lets
    // `-i` print the body the user asked for *and* still exit with a classified code. It is
    // also the only exit that can tell us the content type, and layer 1 does not know in
    // advance whether an endpoint answers with JSON, plain text, or a zip file.
    let resp = crate::cmd::support::client_for(rt.client(), &req).raw(req.clone()).await?;
    if args.verbose {
        trace_response(&resp);
    }
    // A download object storage or a CDN served, where the instance sent it, is the answer.
    let failure = if rt.client().is_download(&req, &resp) {
        None
    } else {
        rt.client().classify_raw(&req, &resp).await
    };

    // On a plain failure the diagnostic already carries the server's message, and printing the
    // body as well would double it. `-i` is the explicit request to see it regardless.
    // A failure to show the body never stands in for the failure itself: that may say the
    // write was done, which run again would be done twice.
    let shown = if args.include || failure.is_none() {
        write_response(rt, globals, args, pipeline, &resp)
    } else {
        Ok(())
    };
    match failure {
        Some(e) => Err(e),
        None => shown,
    }
}

fn write_response(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ApiArgs,
    pipeline: &Pipeline<'_>,
    resp: &RawResponse,
) -> Result<()> {
    let dest = output::dest_for(globals.output.as_deref());
    let mut out = output::open_dest(&dest)?;

    if args.include {
        writeln!(out, "HTTP/1.1 {}", resp.status)?;
        for (name, value) in &resp.headers {
            // A response cannot carry our credential, but it can carry a `set-cookie` session
            // token, and `redact` already knows the list.
            writeln!(out, "{name}: {}", redact::header_value(name, value))?;
        }
        writeln!(out)?;
    }
    if args.silent {
        return Ok(());
    }

    let mime = Mime::new(resp.header("content-type").unwrap_or_default());
    if resp.body.is_empty() {
        // A 204, or a HEAD. Nothing to print, and an empty JSON parse would be a confusing
        // "expected value at line 1 column 1".
        return Ok(());
    }

    if mime.is_json() || looks_like_json(&resp.body) {
        let value: Value = serde_json::from_slice(&resp.body).map_err(|e| {
            Error::new(ErrorKind::Decode {
                pointer: "/".to_owned(),
                expected: e.to_string(),
                body_excerpt: String::from_utf8_lossy(&resp.body).chars().take(400).collect(),
            })
        })?;
        pipeline.render(value, &dest.drawn_for(rt.term()), &mut out)?;
        return Ok(());
    }

    if pipeline.is_explicit() {
        return Err(usage(format!(
            "response is {mime}, not JSON. Remove {} to print the body.",
            globals.machine_flag()
        )));
    }

    if mime.is_text() {
        // Verbatim, with no trailing newline added: `gea api repos/o/r/raw/README` is how you
        // fetch a file, and "helpfully" appending a byte corrupts it.
        out.write_all(&resp.body)?;
        return Ok(());
    }

    drop(out);
    let mut body: &[u8] = &resp.body;
    output::write_bytes(mime.as_str(), &mut body, &dest, rt.term(), globals.force)?;
    Ok(())
}

// -------------------------------------------------------------------------------- pagination

async fn paginated(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ApiArgs,
    req: &Request,
    pipeline: &Pipeline<'_>,
) -> Result<()> {
    if args.include {
        return Err(usage(
            "--include shows one response's status and headers, and --paginate makes several \
             requests; use one or the other"
                .to_owned(),
        ));
    }

    // Through the same client as one request: a milestone `DELETE` is sent once, never again
    // after an answer that was lost.
    let client = crate::cmd::support::client_for(rt.client(), req);
    let walked = paginate::walk(&client, req, globals.limit).await?;
    rt.trace(&format!(
        "paginate: {} item(s) over {} page(s); stopped because {}",
        walked.items,
        walked.pages.len(),
        walked.stopped
    ));

    let dest = output::dest_for(globals.output.as_deref());
    let mut out = output::open_dest(&dest)?;
    if args.silent {
        return Ok(());
    }

    // CSV is one table, so every page's items go under one header — with or without
    // `--slurp`, whose array-of-pages shape has no CSV form.
    if pipeline.encoding == output::Encoding::Csv {
        pipeline.render(paginate::flatten(walked.pages), &dest.drawn_for(rt.term()), &mut out)?;
        return Ok(());
    }
    if args.slurp {
        // One document: an array whose elements are the pages. `gh --slurp` does the same, and
        // it is the shape that survives `--jq 'add'`.
        pipeline.render(Value::Array(walked.pages), &dest.drawn_for(rt.term()), &mut out)?;
        return Ok(());
    }
    // One document per page, matching `gh --paginate`. The pipeline is reused, not rebuilt, so
    // a `--jq` expression is compiled once for a hundred pages.
    for page in walked.pages {
        pipeline.render(page, &dest.drawn_for(rt.term()), &mut out)?;
    }
    Ok(())
}

// ------------------------------------------------------------------------ request assembly

/// The method this invocation sends: what the request is built with, and what decides whether a
/// dry run treats it as a read ([`crate::cmd::policy::Effect::of`]).
pub fn method(args: &ApiArgs, globals: &GlobalOpts) -> Result<String> {
    let any_field = !args.raw_field.is_empty() || !args.field.is_empty();
    method_for(args, any_field && !globals.paginate)
}

/// GET, or POST once any field was supplied; `-X` wins over both.
///
/// One deliberate departure from `gh`: `any_field` is passed as `false` when `--paginate` is set,
/// so `gea api repos/o/r/issues -f state=open --paginate` stays a GET with `state` in the query
/// string. `gh` would infer POST there and send the *same write* once per page. Nothing that
/// works under `gh` behaves differently here; only a command that would have been a surprising
/// write becomes the read the user meant. An explicit `-X POST --paginate` is still honoured.
///
/// Returned as a `String` rather than an `http::Method` because that type is not nameable from
/// this crate — see [`set_method`].
fn method_for(args: &ApiArgs, any_field: bool) -> Result<String> {
    if let Some(m) = &args.method {
        let upper = m.trim().to_ascii_uppercase();
        // Validate here, so `-X 'not a method'` is a usage error rather than a request nobody
        // can explain. `set_method` re-parses; the cost is one 6-byte comparison.
        set_method(&mut Request::get("/"), &upper)?;
        return Ok(upper);
    }
    // `--input` is a body, and a body on a GET is a request most servers ignore silently.
    if any_field || args.input.is_some() {
        return Ok("POST".to_owned());
    }
    Ok("GET".to_owned())
}

/// Set a request's method by name.
///
/// `http::Method` is not a direct dependency of `gea`, so the type cannot be *named* here — but
/// it can be inferred from the field being assigned, and its `FromStr` accepts any valid HTTP
/// token. That keeps every method reachable (including `HEAD` and any extension a proxy wants)
/// without `gea` taking a dependency purely to spell one type.
pub(crate) fn set_method(req: &mut Request, name: &str) -> Result<()> {
    req.method = name.parse().map_err(|_| {
        usage(format!("{} is not an HTTP method", crate::output::table::defang_quoted(name)))
    })?;
    Ok(())
}

/// The endpoint as a path relative to `/api/v1`, with placeholders filled in, plus any query
/// the endpoint carried.
///
/// # A typed query has to leave the path
///
/// `repos/o/r/issues?limit=100` used to become [`Request::path`] whole, `?` and all. Nothing
/// downstream looks inside `path` for a query: [`Request::has_query`] inspects only the
/// structured list, so `paginate::walk`'s opt-out saw no `limit`, sent its own, and `url_for`
/// pushed a second `?` onto a URL that already had one —
/// `/api/v1/repos/o/r/issues?limit=100?limit=50&page=2`. Neither limit survives that.
///
/// Splitting here — after [`substitute`], whose values go through [`encode::seg`] and so cannot
/// contribute a `?` of their own — puts the pairs where `set_query`, `has_query`, and
/// [`encode::query_string`] all read the same one list.
async fn endpoint_path(
    method: &str,
    endpoint: &str,
    rt: &Runtime,
    globals: &GlobalOpts,
) -> Result<(String, Vec<(String, String)>)> {
    // Read as the URL parser will, before anything judges it: `https:\\h\x` is a URL too.
    let endpoint = &backslashes_as_slashes(endpoint);
    refuse_a_url(endpoint)?;
    let substituted = substitute(endpoint, rt, globals).await?;
    let trimmed = substituted.trim();
    if trimmed.is_empty() {
        return Err(usage("the endpoint is empty; try `gea api version`".to_owned()));
    }
    // Anywhere, the query included: a URL parser ends the query at a `#` too, so what follows
    // would be shown and never sent.
    if trimmed.contains('#') {
        // Quoted masked whole: a fragment can carry a credential (`#access_token=…`).
        return Err(usage(format!(
            "{:?} has a fragment (from the `#` on), which a request never sends to the server; \
             drop it (a `#` meant as part of a name or a value is written `%23`)",
            redact::typed(trimmed)
        )));
    }
    let (path, query) = match trimmed.split_once('?') {
        Some((path, qs)) => (path, split_query(qs)?),
        None => (trimmed, Vec::new()),
    };
    let path = strip_api_prefix(&as_sent(path)?);
    // A repository's route on a host that is only a guess goes nowhere.
    if names_repository(method, &path) {
        rt.refuse_a_guessed_host(globals)?;
    }
    Ok((path, query))
}

/// Whether `method path`, an API request (`GET /repos/o/r/issues`, `POST /orgs/acme/repos`), is
/// about one repository: the operation it is, matched as Gitea routes it (the method, a literal
/// word where the operation has one, any segment for a parameter, the most literal operation
/// winning), names or makes one ([`op_names_repository`]). A path under `/repos/OWNER/NAME`
/// that matches no operation (a route newer than this build) is taken for one as well.
pub(crate) fn names_repository(method: &str, path: &str) -> bool {
    let segments: Vec<&str> = path
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let best = gitea_client::meta::OPS
        .iter()
        .filter_map(|op| {
            let template: Vec<&str> = op.path.split('/').filter(|s| !s.is_empty()).collect();
            if template.len() != segments.len() {
                return None;
            }
            let mut literal = 0;
            for (t, s) in template.iter().zip(&segments) {
                if t.starts_with('{') {
                    continue;
                }
                if !t.eq_ignore_ascii_case(s) {
                    return None;
                }
                literal += 1;
            }
            // The operation of this method first; another of the path's, where none is.
            Some((op.method.eq_ignore_ascii_case(method), literal, op))
        })
        .max_by_key(|(same, literal, _)| (*same, *literal));
    match best {
        Some((true, _, op)) => op_names_repository(op),
        // Another method's operation says what the path is about, never what this request's
        // body makes: `PATCH /repos/migrate` is no migration.
        Some((false, _, op)) => {
            template_names_repository(op.path) || template_names_packages(op.path)
        }
        None => {
            let first = |word: &str| segments.first().is_some_and(|s| s.eq_ignore_ascii_case(word));
            first("repos") && segments.len() >= 3 || first("packages") && segments.len() >= 2
        }
    }
}

/// Whether the operation `op` is about one repository, or one owner's packages
/// ([`template_names_packages`]): its path names one ([`template_names_repository`]), or it is
/// a write that makes one, by the body the
/// specification gives it (`POST /orgs/{org}/repos`, `/user/repos`, `/repos/migrate`, a fork, a
/// repository from a template): made on a guessed instance, it would be made on the wrong one.
pub(crate) fn op_names_repository(op: &gitea_client::meta_types::OpMeta) -> bool {
    const MAKES_A_REPOSITORY: &[&str] =
        &["CreateRepoOption", "MigrateRepoOptions", "CreateForkOption", "GenerateRepoOption"];
    template_names_repository(op.path)
        || template_names_packages(op.path)
        || (!op.method.eq_ignore_ascii_case("GET")
            && op.body.is_some_and(|b| MAKES_A_REPOSITORY.contains(&b.type_name)))
}

/// Whether an operation's path `template` is about one owner's packages (`/packages/{owner}/…`):
/// read or written on a guessed instance, they may be another owner's of that name, as the
/// package commands refuse them.
pub(crate) fn template_names_packages(template: &str) -> bool {
    let mut segments = template.split('/').filter(|s| !s.is_empty());
    segments.next().is_some_and(|s| s.eq_ignore_ascii_case("packages")) && segments.next().is_some()
}

/// Whether an operation's path `template` is about one repository, by its shape: a parameter
/// naming one (`{repo}`, `{template_repo}`, `{repo_name}`), a route under
/// `/repos/{owner}/{name}`, or one repository by id (`/repositories/{id}`).
pub(crate) fn template_names_repository(template: &str) -> bool {
    let segments: Vec<&str> = template.split('/').filter(|s| !s.is_empty()).collect();
    fn param(s: &str) -> Option<&str> {
        s.strip_prefix('{').and_then(|s| s.strip_suffix('}'))
    }
    let names_one = segments
        .iter()
        .copied()
        .filter_map(param)
        .any(|name| name.ends_with("repo") || name.ends_with("repo_name"));
    let under_one = matches!(segments.as_slice(), ["repos", o, n, ..] if param(o).is_some() && param(n).is_some());
    let by_id = matches!(segments.as_slice(), ["repositories", id] if param(id).is_some());
    names_one || under_one || by_id
}

/// `endpoint` with every `\` in its path (in front of any `?`) read as the `/` a URL parser reads
/// it as. The query is the query's own: a `\` there is encoded like any other byte.
fn backslashes_as_slashes(endpoint: &str) -> String {
    match endpoint.split_once('?') {
        Some((path, query)) => format!("{}?{query}", path.replace('\\', "/")),
        None => endpoint.replace('\\', "/"),
    }
}

/// The endpoint's path as the URL parser will send it, so the dry run, `--debug` and the request
/// all name one path. A `\` is read as the `/` the parser reads it as. A tab or a line break,
/// which the parser drops, and a `.` or `..` segment, however spelled, which it resolves out of
/// the route named (or out of `/api/v1`), are refused. (A `#` is refused before the path is
/// split off, by [`endpoint_path`].)
fn as_sent(path: &str) -> Result<String> {
    if path.contains(['\t', '\r', '\n']) {
        return Err(usage(format!(
            "{:?} has a tab or a line break in its path, which a URL parser drops, so the request \
             would go to another path than the one shown",
            redact::typed(path)
        )));
    }
    let path = path.replace('\\', "/");
    encode::refuse_dots(&path)?;
    Ok(path)
}

/// A usage error for an endpoint written as a URL (`https://host/api/v1/user`, `//host/…`).
///
/// The endpoint is a path on the instance `--host` picks, so a URL would be sent as a path under
/// `/api/v1`, its host and any credentials in it quoted back in the failure. It is refused
/// before anything is sent, and quoted with its credentials masked.
fn refuse_a_url(endpoint: &str) -> Result<()> {
    let path = endpoint.split_once('?').map_or(endpoint, |(path, _)| path);
    // An endpoint with a `//` before any `?` is read whole, its query included, for an `@` after
    // that `//`: a password may hold a `?` or a `//`, so no narrower reading of where such an
    // address starts can be sure. Blunt on purpose: a rare route written with a `//` whose query
    // holds an `@` (`docs//guide.md?ref=v@2`) is refused too, and told to drop the `//`. An
    // ordinary route's query is sent as typed and never quoted, so it is not read.
    if path.contains("//") && gitea_core::types::holds_unreadable_url(endpoint) {
        // Each is told what it is: an endpoint written as a URL, to be a path; a route holding
        // an address (a `://` in it), to drop it; a route with a bare `//`, to drop the `//`.
        let message = if gitea_core::types::written_as_url(gitea_core::types::unwrapped(path)) {
            "that endpoint is a URL holding an '@', which may hide a password, and `gea api` \
             takes a path on the instance, such as `gea api user`; pick the instance with --host"
        } else if path.contains("://") {
            "that endpoint's path holds an address with an '@', which may hide a password, and \
             must not include it: write the API path alone, such as \
             `gea api repos/{owner}/{repo}`, and pick the instance with --host"
        } else {
            "that endpoint's path has a '//' with an '@' after it, which may be an address hiding \
             a password: write the path without '//', and pick the instance with --host"
        };
        return Err(usage(message));
    }
    // Read without the punctuation it may be quoted in (`<https://…>`), and with a userinfo
    // anywhere after a `://`, as every argument parser reads an address.
    if !gitea_core::types::written_as_address(path) {
        return Ok(());
    }
    Err(usage(format!(
        "{:?} is a URL, and `gea api` takes a path on the instance, such as `gea api user` or \
         `gea api repos/{{owner}}/{{repo}}`; pick the instance with --host",
        gitea_core::types::masked_text(&redact::typed(endpoint))
    )))
}

/// The `k=v&k=v` half of a typed endpoint, decoded.
///
/// Decoded, not copied verbatim, because the pairs are re-encoded by [`encode::query_string`] on
/// the way out: handing it the raw `a%20b` would emit `a%2520b`, a search for the six characters
/// the user escaped rather than the two they meant. See [`encode::decode_query`] for what that
/// round trip does and does not preserve.
///
/// A bare `k` with no `=` is a present-but-empty parameter (`?draft&state=open`), which is how
/// every server reads it — dropping it would silently discard a flag the user typed.
fn split_query(qs: &str) -> Result<Vec<(String, String)>> {
    let decode = |s: &str| {
        encode::decode_query(s).map(Cow::into_owned).ok_or_else(|| {
            usage(format!(
                "{s:?} in the endpoint's query is not valid UTF-8 once its %-escapes are decoded"
            ))
        })
    };
    qs.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            Ok((decode(k)?, decode(v)?))
        })
        .collect()
}

/// A leading `/` is optional and a leading `/api/v1` is redundant.
///
/// The client always prefixes `/api/v1`, so a path that already carries one must lose it here or
/// become `/api/v1/api/v1/…` — which 404s every request pasted out of API documentation, with
/// nothing in the message to say why.
fn strip_api_prefix(endpoint: &str) -> String {
    let rest = endpoint.trim().trim_start_matches('/');
    let rest = match rest.strip_prefix("api/v1/") {
        Some(after) => after,
        None if rest == "api/v1" => "",
        None => rest,
    };
    format!("/{rest}")
}

/// The owner and name segments of a `repos/OWNER/NAME/…` path, as written (a placeholder
/// included), or `None` for a path about no one repository.
fn repo_in_path(endpoint: &str) -> Option<(&str, &str)> {
    let path = endpoint.split(['?', '#']).next().unwrap_or_default().trim();
    let path = path.trim_start_matches('/');
    let path = path.strip_prefix("api/v1/").unwrap_or(path);
    let mut segments = path.strip_prefix("repos/")?.split('/');
    let owner = segments.next().filter(|s| !s.is_empty())?;
    let name = segments.next().filter(|s| !s.is_empty())?;
    Some((owner, name))
}

/// Replace `{owner}`, `{repo}`, and `{branch}`.
///
/// Values are percent-encoded as path segments on the way in: an owner is a single segment, and
/// a repository whose name contains a `/` (rejected by Gitea, but reachable through `-R`)
/// would otherwise silently address a different route.
async fn substitute(endpoint: &str, rt: &Runtime, globals: &GlobalOpts) -> Result<String> {
    let unclosed = || usage(format!("{endpoint:?} has an unclosed '{{'"));
    // Asked first, and only when the path has one: it may ask the server whether this checkout
    // is a fork of the repository the path names.
    let branch = if endpoint.contains("{branch}") {
        Some(branch_for(endpoint, rt, globals).await?)
    } else {
        None
    };
    encode::fill_placeholders(endpoint, unclosed, |name| {
        let value = match name {
            "owner" => rt.repo(globals)?.slug.owner.clone(),
            "repo" => rt.repo(globals)?.slug.name.clone(),
            "branch" => branch.clone().unwrap_or_default(),
            other => {
                return Err(usage(format!(
                    "{{{other}}} is not a placeholder gea substitutes; \
                     it knows {{owner}}, {{repo}}, and {{branch}}"
                )));
            }
        };
        Ok(encode::seg(&value)?.into_owned())
    })
}

/// What `{branch}` in `endpoint` is: the branch checked out here, only in a checkout of the
/// repository the path is about, by placeholder or spelled out; refused otherwise.
async fn branch_for(endpoint: &str, rt: &Runtime, globals: &GlobalOpts) -> Result<String> {
    let instead = "the branch in the path instead of {branch}";
    match repo_in_path(endpoint) {
        Some(("{owner}", "{repo}")) => {
            support::resolve::current_branch_of(rt, rt.repo(globals)?, instead).await
        }
        Some((owner, name)) => {
            let fill = |seg: &str, from: fn(&RepoSlug) -> &String| -> Result<String> {
                Ok(match seg {
                    "{owner}" | "{repo}" => from(&rt.repo(globals)?.slug).clone(),
                    literal => literal.to_owned(),
                })
            };
            let slug = RepoSlug::new(fill(owner, |s| &s.owner)?, fill(name, |s| &s.name)?);
            // The repository this checkout resolves to, spelled out, is that one, with how it
            // was resolved (a fork's `set-default` pin included); any other is only named.
            if let Ok(here) = rt.repo(globals)
                && here.slug.same_repo(&slug)
            {
                return support::resolve::current_branch_of(rt, here, instead).await;
            }
            let named =
                RepoContext { host: rt.host().clone(), login: None, slug, source: RepoSource::Url };
            support::resolve::current_branch_of(rt, &named, instead).await
        }
        None if endpoint.contains("{owner}") || endpoint.contains("{repo}") => {
            support::resolve::current_branch_of(rt, rt.repo(globals)?, instead).await
        }
        None => support::resolve::current_branch(rt.git(), instead),
    }
}

fn read_input(source: &str, stdin: &mut dyn std::io::Read) -> Result<Vec<u8>> {
    if source == "-" {
        return support::read_stdin_bytes("--input -", stdin);
    }
    std::fs::read(source).map_err(|e| usage(format!("--input {source}: {e}")))
}

fn split_header(spec: &str) -> Result<(String, String)> {
    let Some((name, value)) = spec.split_once(':') else {
        return Err(usage(format!("{spec:?} is not a header; write it as 'Name: value'")));
    };
    let name = name.trim();
    if name.is_empty() {
        return Err(usage(format!("{spec:?} has no header name before the ':'")));
    }
    Ok((name.to_owned(), value.trim().to_owned()))
}

// ---------------------------------------------------------------------------------- tracing

/// The absolute URL, for a trace line. Assembled here rather than read off the request because
/// [`Client`] builds it privately and only exposes the base.
fn request_line(client: &Client, req: &Request) -> String {
    let mut url = format!("{}{}", client.api_base(), req.path);
    let qs = encode::query_string(req.query.iter().map(|(k, v)| (k.as_ref(), v.as_str())));
    if !qs.is_empty() {
        url.push('?');
        url.push_str(&qs);
    }
    url
}

/// `--verbose`'s request half.
///
/// Only the headers *we* were asked to add are shown, and they go through
/// [`redact::header_value`]. The credential headers — `Authorization`, `Sudo`,
/// `X-GITEA-OTP` — are attached inside the client and are not visible here at all, which is
/// the strongest form of "the token cannot leak into `--verbose` output": there is nothing to
/// redact because there is nothing to see.
fn trace_request(client: &Client, req: &Request, headers: &[String]) {
    support::warn(&format!("> {} {}", req.method, redact::url(&request_line(client, req))));
    for h in headers {
        if let Some((name, value)) = h.split_once(':') {
            let value = redact::header_value(name.trim(), value.trim());
            support::warn(&format!("> {}: {value}", name.trim()));
        }
    }
    support::warn(">");
}

fn trace_response(resp: &RawResponse) {
    support::warn(&format!("< HTTP/1.1 {}", resp.status));
    for (name, value) in &resp.headers {
        support::warn(&format!("< {name}: {}", redact::header_value(name, value)));
    }
    support::warn("<");
}

/// A body whose first non-space byte is `{` or `[` is JSON whatever the header said.
///
/// Gitea answers a few endpoints with `text/plain` and a JSON body, and one with no
/// `Content-Type` at all. Sniffing here means `--jq` works on them instead of failing with
/// "the response is text/plain, not JSON".
fn looks_like_json(body: &[u8]) -> bool {
    matches!(body.iter().find(|b| !b.is_ascii_whitespace()), Some(b'{' | b'['))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, FromArgMatches, Parser};

    #[derive(Parser)]
    struct Harness {
        #[command(flatten)]
        api: ApiArgs,
    }

    fn parse(words: &[&str]) -> (ApiArgs, ArgMatches) {
        let m = Harness::command().try_get_matches_from(words).unwrap_or_else(|e| panic!("{e}"));
        let h = Harness::from_arg_matches(&m).unwrap();
        (h.api, m)
    }

    /// Bug this prevents: `gea api -X DELETE repos/o/r/milestones/7 --paginate` sent again after
    /// a `502` that came after the delete, as the single request is not: the retry reaches
    /// Gitea's fallback from an id to a title, and deletes the milestone titled `7`. Sent once,
    /// with `--paginate` or without.
    #[test]
    fn a_milestone_delete_is_sent_once_paginated_or_not() {
        use gitea_core::http::RetryPolicy;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        for argv in [
            &["api", "-X", "DELETE", "repos/o/r/milestones/7"][..],
            &["api", "-X", "DELETE", "repos/o/r/milestones/7", "--paginate"][..],
        ] {
            let fake = testing::transport()
                .on(
                    gitea_core::http::Method::GET,
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    gitea_core::http::Method::DELETE,
                    "/api/v1/repos/o/r/milestones/7",
                    vec![Canned::new(502), Canned::new(204)],
                );
            let fake = std::sync::Arc::new(fake);
            crate::runtime::testing::retry(RetryPolicy {
                base: std::time::Duration::ZERO,
                jitter: 0.0,
                ..RetryPolicy::default()
            });
            let result = testing::run_argv(argv, fake.clone(), testing::checkout);
            assert!(result.is_err(), "{argv:?}: the 502 is the answer");
            let deletes = testing::calls(&fake, "DELETE", "/api/v1/repos/o/r/milestones/7");
            assert_eq!(deletes.len(), 1, "{argv:?}");
        }
    }

    /// No endpoint, multi-byte characters anywhere in it, panics the URL refusal.
    #[test]
    fn no_endpoint_text_panics_the_url_refusal() {
        for text in crate::args::unicode_samples() {
            let _ = refuse_a_url(&text);
        }
    }

    /// Bug this prevents: `gea api https://user:pass@host/api/v1/user` sent as the path
    /// `/api/v1/https://user:pass@host/…` to the configured host, and the password printed back
    /// in the connection failure. A URL is refused before anything is sent, quoted masked.
    #[test]
    fn an_endpoint_written_as_a_url_is_refused_masked() {
        for url in [
            "https://user:pass@h/api/v1/user",
            "//user:pass@h/api/v1/user",
            " //user:pass@h/user?x=1",
            // Wrapped in the punctuation it was quoted in, it is a URL all the same.
            "<https://user:pass@forge.test/api/v1/user>",
            "(https://user:pass@h/user)",
            "\"//user:pass@h/user\"",
            "https://user:my p/ss@forge.test/api/v1/user",
            // A password with a `?` in it, which a path read up to the `?` cuts short.
            "https://user:p?ss@forge.test/api/v1/user",
            // Such an address after a route, where the path does not start as a URL.
            "repos/https://ada:pa?ss@forge.test/o",
            // A userinfo started after a bare `//`, its password running past the `?`.
            "repos/o/r//ada:pa?ss@forge.test/x",
            "repos/o/r//ada:p//ss?x@forge.test/y",
            // Blunt on purpose: a path with a `//` whose query holds an `@` is refused, a rare
            // route included, as no reading of where such an address starts can be sure. The
            // refusal says to write the path without the `//`.
            "repos/o/r/contents/docs//guide.md?ref=release@2",
        ] {
            let e = refuse_a_url(url).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{url}: {e}");
            let said = e.to_string();
            assert!(
                !said.contains("pass@") && !said.contains("user:") && !said.contains("ss@"),
                "{url}: {e}"
            );
            assert!(e.to_string().contains("--host"), "{url}: {e}");
        }
        // Each is told what it is: a URL to be a path; a route holding an address to drop it;
        // a route with a bare `//` to drop the `//`. Only a URL is called one.
        for (typed, says) in [
            ("https://user:p?ss@forge.test/api/v1/user", "is a URL"),
            ("//user:p?ss@h/user", "is a URL"),
            ("repos/https://ada:pa?ss@forge.test/o", "write the API path alone"),
            ("repos/o/r//ada:pa?ss@forge.test/x", "without '//'"),
            ("repos/o/r/contents/docs//guide.md?ref=release@2", "without '//'"),
        ] {
            let said = refuse_a_url(typed).unwrap_err().to_string();
            assert!(said.contains(says) && said.contains("--host"), "{typed}: {said}");
            let url = says == "is a URL";
            assert_eq!(said.contains("is a URL"), url, "{typed}: {said}");
            assert_eq!(said.contains("without '//'"), says == "without '//'", "{typed}: {said}");
        }
        // A query may carry a URL as a value; the path is what must not be one.
        for path in [
            "user",
            "/user",
            "repos/o/r/issues?next=https://h/x",
            // A query is sent as typed, never quoted, whatever it holds: an ordinary route's is
            // not read for an address.
            "repos/o/r/hooks?url=https://ci.example/x&email=ops@corp.org",
        ] {
            refuse_a_url(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        }
    }

    /// A placeholder filled with a dot segment would climb out of the route the user wrote:
    /// `repos/{owner}/{repo}` with a repository spelled `%2e%2e` is `repos/o/..` to a server or
    /// proxy that decodes it, which is `repos`. It is refused before anything is sent, as a
    /// usage error.
    #[test]
    fn a_placeholder_filled_with_a_dot_segment_sends_nothing() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::{Canned, FakeTransport};
        use std::sync::Arc;

        for repo in ["o/%2e%2e", "o/%2E.", "%2e/r", "o/%252e%252e", "o/..;"] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(204, "")));
            let argv = ["api", "-X", "DELETE", "repos/{owner}/{repo}", "-R", repo];
            let e = testing::run_argv(&argv, fake.clone(), testing::checkout)
                .expect_err("a dot segment");
            assert_eq!(e.exit_code(), 2, "{repo}: {e}");
            assert!(e.to_string().contains("request path"), "{repo}: {e}");
            assert!(fake.calls().is_empty(), "{repo}: {:?}", fake.calls());
        }
    }

    /// Bug this prevents: `gea api 'repos/x/y/branches/{branch}'` in a checkout of o/r on
    /// `feature` asking x/y about o/r's checked-out branch, which on x/y is another branch or
    /// none. A path that names its repository fills `{branch}` only in a checkout of that one;
    /// elsewhere it is refused, asking for the branch, before anything is sent.
    #[test]
    fn branch_is_filled_only_in_a_checkout_of_the_repository_the_path_names() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::{Canned, FakeTransport};
        use std::sync::Arc;

        for endpoint in ["repos/x/y/branches/{branch}", "/api/v1/repos/x/r/branches/{branch}"] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
            let e = testing::run_argv(&["api", endpoint], fake.clone(), testing::checkout)
                .expect_err("not a checkout of the path's repository");
            assert_eq!(e.exit_code(), 2, "{endpoint}: {e}");
            assert!(e.to_string().contains("instead of {branch}"), "{endpoint}: {e}");
            assert!(fake.calls().is_empty(), "{endpoint}: {:?}", fake.calls());
        }
        for endpoint in [
            "repos/o/r/branches/{branch}",
            "repos/{owner}/{repo}/branches/{branch}",
            "repos/{owner}/r/branches/{branch}",
        ] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
            testing::run_argv(&["api", endpoint], fake.clone(), testing::checkout)
                .unwrap_or_else(|e| panic!("{endpoint}: {e}"));
            let calls = fake.calls();
            assert!(
                calls.iter().any(|c| c.path.ends_with("/repos/o/r/branches/feature")),
                "{calls:?}"
            );
        }
    }

    /// Bug this prevents: `gea api 'repos/o/r/branches/{branch}'` in a fork pinned to o/r with
    /// `set-default` refused as "not a checkout of o/r", though `repos/{owner}/{repo}/…` there
    /// filled the branch: the path spelling out the pinned repository is that pin's.
    #[test]
    fn a_path_naming_the_pinned_repository_is_the_pins() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        use std::sync::Arc;
        let fork = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/me/r.git")
                .with_config("remote.origin.gea-resolved", "o/r")
        };
        let me_r = r#"{"name":"r","owner":{"login":"me"},"fork":true,
            "parent":{"name":"r","owner":{"login":"o"}}}"#;
        for endpoint in ["repos/o/r/branches/{branch}", "repos/{owner}/{repo}/branches/{branch}"] {
            let fake = testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/me/r",
                Canned::json(200, me_r),
            );
            let fake = Arc::new(testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/branches/feature",
                Canned::json(200, "{}"),
            ));
            testing::run_argv(&["api", endpoint], fake.clone(), fork)
                .unwrap_or_else(|e| panic!("{endpoint}: {e}"));
        }
    }

    /// Bug this prevents: a route whose repository parameter has another name
    /// (`/repos/{template_owner}/{template_repo}/generate`, a package's `{repo_name}`, a
    /// repository by id) taken for one about no repository, and sent to a guessed instance.
    #[test]
    fn every_route_about_a_repository_names_one() {
        for path in [
            "/repos/o/r",
            "/repos/o/r/issues/3",
            "/repos/o/t/generate",
            "/packages/acme/generic/tool/-/link/r",
            "/repositories/12",
            "/user/starred/o/r",
            "/repos/o/r/a-route-newer-than-this-build",
            // Gitea's router matches the path in any case.
            "/Repos/o/r/a-route-newer-than-this-build",
        ] {
            assert!(names_repository("GET", path), "{path}");
        }
        for path in
            ["/user", "/repos/search", "/repos/issues/search", "/orgs/acme/repos", "/version"]
        {
            assert!(!names_repository("GET", path), "{path}");
        }
        // A route that makes a repository only with its own method: another method there is
        // no such write, whatever the route's POST takes.
        for path in ["/repos/migrate", "/orgs/acme/repos"] {
            assert!(!names_repository("PATCH", path), "{path}");
        }
        // A write that makes a repository is about it too, by the operation's body: on a guessed
        // instance it would make it on the wrong one.
        for path in [
            "/orgs/acme/repos",
            "/user/repos",
            "/repos/migrate",
            "/admin/users/ann/repos",
            "/repos/o/r/forks",
            "/repos/o/t/generate",
        ] {
            assert!(names_repository("POST", path), "{path}");
        }
    }

    /// Bug this prevents: a `#` in an endpoint's path sent as an encoded `%23`, a path the user
    /// never meant: a `#` starts a fragment, which a request has no use for. It is refused, naming
    /// the fragment, before anything is sent.
    #[test]
    fn a_fragment_in_the_endpoint_is_refused() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::{Canned, FakeTransport};
        use std::sync::Arc;

        for endpoint in [
            "repos/o/r/issues#readme",
            "repos/o/r/contents/a#b?ref=x",
            "repos/o/r/issues?q=a#b",
            "repos/o/r/issues?state=open#access_token=Qz8",
        ] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
            let e = testing::run_argv(&["api", endpoint], fake.clone(), testing::checkout)
                .expect_err("a fragment");
            assert_eq!(e.exit_code(), 2, "{endpoint:?}: {e}");
            let said = e.to_string();
            assert!(said.contains("fragment") && said.contains("drop"), "{said}");
            assert!(fake.calls().is_empty(), "{endpoint:?}");
        }
    }

    /// Bug this prevents: an endpoint shown one way and sent another. A tab or a line break in
    /// the path is dropped by the URL parser, so it is refused, with a message that reads as one
    /// sentence; in the query it is encoded like any other byte, and kept. (A `#` in the path is
    /// refused too; see `a_fragment_in_the_endpoint_is_refused`.)
    #[test]
    fn the_path_shown_is_the_path_sent() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::{Canned, FakeTransport};
        use std::sync::Arc;

        for endpoint in ["repos/o/r/la\tbels", "repos/o/r/la\nbels", "repos/o/r/la\rbels"] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
            let e = testing::run_argv(&["api", endpoint], fake.clone(), testing::checkout)
                .expect_err("a tab or a line break in the path");
            assert_eq!(e.exit_code(), 2, "{endpoint:?}: {e}");
            let said = e.to_string();
            assert!(said.contains("tab or a line break") && !said.contains("  "), "{said}");
            assert!(fake.calls().is_empty(), "{endpoint:?}");
        }
        let endpoint = "repos/o/r/issues?q=a\tb";
        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
        testing::run_argv(&["api", endpoint], fake.clone(), testing::checkout)
            .unwrap_or_else(|e| panic!("{endpoint:?}: {e}"));
        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "{endpoint:?}");
        assert!(calls[0].url.ends_with("/api/v1/repos/o/r/issues?q=a%09b"), "{}", calls[0].url);
    }

    #[test]
    fn the_api_v1_prefix_is_optional_and_never_doubled() {
        // A path pasted out of API documentation already carries `/api/v1`; appending a second
        // one 404s every such request with no clue why.
        for input in ["user", "/user", "api/v1/user", "/api/v1/user", " user "] {
            assert_eq!(strip_api_prefix(input), "/user", "for {input}");
        }
        assert_eq!(strip_api_prefix("api/v1"), "/");
        // A path that merely *starts* with those letters is not the prefix.
        assert_eq!(strip_api_prefix("api/v1beta/x"), "/api/v1beta/x");
    }

    fn client() -> Client {
        use gitea_core::http::transport::{Canned, FakeTransport};
        gitea_core::http::Client::builder("https://git.example.org", gitea_core::http::Auth::None)
            .transport(std::sync::Arc::new(FakeTransport::new().fallback(Canned::json(200, "[]"))))
            .build()
            .unwrap()
    }

    /// Build the request the way [`execute`] does, minus everything that needs a runtime.
    fn request_for(endpoint: &str) -> Request {
        let (path, query) = match endpoint.split_once('?') {
            Some((p, qs)) => (strip_api_prefix(p), split_query(qs).unwrap()),
            None => (strip_api_prefix(endpoint), Vec::new()),
        };
        let mut req = Request::get(path);
        for (k, v) in query {
            req = req.query(k, v);
        }
        req
    }

    /// Bug this prevents: a query typed into the endpoint became part of `Request::path`
    /// wholesale, `?` and all. `has_query` only ever inspects the structured list, so
    /// `paginate::walk`'s `if base.has_query("limit")` opt-out read false, the paginator added
    /// its own paging, and `url_for` pushed a second `?` onto a URL that already had one:
    ///
    ///     /api/v1/repos/o/r/issues?limit=100?limit=50&page=2
    ///
    /// Two `?` means everything after the first is one opaque parameter value, so neither limit
    /// is honoured. The walk still terminated on the `Link` header, which is why this survived a
    /// passing integration test.
    #[test]
    fn a_query_typed_into_the_endpoint_does_not_collide_with_the_paginators() {
        let req = request_for("repos/o/r/issues?limit=100&state=open");
        assert_eq!(req.path, "/repos/o/r/issues", "the query must leave the path");
        assert!(req.has_query("limit"), "the paginator's opt-out reads this, and read false");
        assert!(req.has_query("state"));

        let url = request_line(&client(), &req);
        assert_eq!(url.matches('?').count(), 1, "malformed URL: {url}");
        assert_eq!(url, "https://git.example.org/api/v1/repos/o/r/issues?limit=100&state=open");

        // And `set_query` now *replaces* rather than appending a rival, which is the property
        // that makes the paginator's own `limit`/`page` unambiguous.
        let mut paged = req;
        paged.set_query("limit", 50);
        paged.set_query("page", 2);
        let url = request_line(&client(), &paged);
        assert_eq!(url.matches('?').count(), 1, "malformed URL: {url}");
        assert_eq!(url.matches("limit=").count(), 1, "two limits: {url}");
    }

    /// A user's `%`-escape must not be re-escaped on its way back out: `?q=a%20b` is a search
    /// for `a b`, and `q=a%2520b` searches for the six characters they typed to avoid it.
    #[test]
    fn a_percent_escape_in_the_endpoint_is_not_double_encoded() {
        let url = request_line(&client(), &request_for("repos/o/r/issues?q=a%20b&t=c%2B%2B"));
        assert_eq!(url, "https://git.example.org/api/v1/repos/o/r/issues?q=a%20b&t=c%2B%2B");

        // A bare key is a present-but-empty parameter, which is how a server reads it; dropping
        // it would silently discard a flag the user typed.
        let url = request_line(&client(), &request_for("repos/o/r/issues?draft&state=open"));
        assert_eq!(url, "https://git.example.org/api/v1/repos/o/r/issues?draft=&state=open");

        // An escape that is not UTF-8 has no `String` form, so it is a usage error rather than
        // a silently mangled search term.
        assert!(split_query("q=%FF").is_err());
    }

    #[test]
    fn the_method_is_get_until_a_field_appears() {
        let (args, _) = parse(&["gea", "user"]);
        assert_eq!(method_for(&args, false).unwrap(), "GET");
        // A field means the user is sending something, and sending something means POST.
        assert_eq!(method_for(&args, true).unwrap(), "POST");

        let (args, _) = parse(&["gea", "user", "-X", "delete"]);
        assert_eq!(method_for(&args, true).unwrap(), "DELETE");

        let (args, _) = parse(&["gea", "user", "--input", "-"]);
        assert_eq!(method_for(&args, false).unwrap(), "POST");

        let (args, _) = parse(&["gea", "user", "-X", "SLURP"]);
        assert!(method_for(&args, false).is_ok(), "an extension method is not our business");
        let (args, _) = parse(&["gea", "user", "-X", "not a method"]);
        assert_eq!(method_for(&args, false).unwrap_err().exit_code(), 2);
    }

    /// Bug this prevents: reading `-f` and `-F` as two separate lists, so
    /// `-F 'labels[]=1' -f 'labels[]'` clears the list the user just built.
    #[test]
    fn interleaved_field_flags_keep_their_command_line_order() {
        let (args, m) = parse(&["gea", "x", "-F", "a=1", "-f", "b=2", "-F", "c=3"]);
        let specs = ordered_fields(&args, &m);
        assert_eq!(
            specs,
            vec![
                (Typing::Typed, "a=1".to_owned()),
                (Typing::Raw, "b=2".to_owned()),
                (Typing::Typed, "c=3".to_owned()),
            ]
        );
    }

    #[test]
    fn headers_are_split_on_the_first_colon_only() {
        assert_eq!(
            split_header("Accept: application/vnd.x; q=1").unwrap(),
            ("Accept".to_owned(), "application/vnd.x; q=1".to_owned())
        );
        assert!(split_header("Accept").is_err());
        assert!(split_header(": nope").is_err());
    }

    #[test]
    fn a_json_body_is_sniffed_when_the_header_lies() {
        assert!(looks_like_json(b"  {\"a\":1}"));
        assert!(looks_like_json(b"[1]"));
        assert!(!looks_like_json(b"# heading"));
        assert!(!looks_like_json(b""));
    }

    /// Bare `--json` cannot list fields for an arbitrary endpoint, and the message has to say
    /// what to do instead rather than just refusing.
    #[test]
    fn bare_json_on_layer_one_explains_the_alternatives() {
        let globals = GlobalOpts { json: Some(String::new()), ..GlobalOpts::default() };
        let e = compile_output(&globals).unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("--jq"), "{msg}");
        assert!(msg.contains("gea raw"), "{msg}");
        assert_eq!(e.exit_code(), 2);
    }

    /// Bug this prevents: `gea api … --paginate --csv` writing a header row per page, and
    /// `--slurp --csv` failing on its array of arrays.
    #[test]
    fn paginated_csv_is_one_table_under_one_header() {
        let pages = vec![
            serde_json::json!([{"id": 1, "name": "a"}, {"id": 2, "name": "b"}]),
            serde_json::json!([{"id": 3, "name": "c"}]),
        ];
        let fields = vec!["id".to_owned(), "name".to_owned()];
        let mut buf = Vec::new();
        Pipeline::new()
            .fields(Some(&fields))
            .encoding(output::Encoding::Csv)
            .render(paginate::flatten(pages), &output::Term::piped(), &mut buf)
            .unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "id,name\n1,a\n2,b\n3,c\n");
    }

    #[test]
    fn a_json_field_list_is_split_and_trimmed() {
        let globals = GlobalOpts { json: Some(" id , name ,".to_owned()), ..GlobalOpts::default() };
        let parts = compile_output(&globals).unwrap();
        assert_eq!(parts.pipeline().fields, Some(&["id".to_owned(), "name".to_owned()][..]));
    }
}
