//! Test scaffolding shared by every group's unit tests.
//!
//! `http::Method` is deliberately never named here. `gea` does not depend on the `http` crate,
//! and taking a dependency purely so tests can spell one type would put a public crate in
//! `Cargo.toml` for the benefit of `#[cfg(test)]` code. [`on`] therefore takes the method as a
//! string and routes it through the same `Request` constructors the client uses, which is also
//! the shape a reader of the test wants: `on(fake, "POST", path, reply)`.
//!
//! A `#[cfg(test)]` module rather than a `tests/` file, because everything worth testing is
//! crate-private: the renderers take `&Term` and the fetchers take `&Api`, and an integration
//! test could only reach them by widening their visibility for no other reason.

use std::sync::Arc;

use gitea_client::Api;
use gitea_core::http::transport::{Canned, RecordedCall};
use gitea_core::http::{Auth, Client, FakeTransport, Request, RetryPolicy};
use serde_json::Value;

use super::emit::{Emit, FieldTable, Prepared, Shown, Sink};
use crate::global::GlobalOpts;
use crate::output::Term;

/// The base every fake-transport test that does not care about the host uses.
pub const BASE: &str = "https://forge.test";

/// An [`Api`] over a fake transport, at [`BASE`].
///
/// Retries are off so an assertion on the recorded call count measures the command's behaviour
/// rather than the retry policy's, and the 404 repository probe is off so it does not show up as
/// an extra recorded call.
pub fn api(fake: Arc<FakeTransport>) -> Api {
    api_at(BASE, fake)
}

/// A transport that answers as `fake` does, except a `GET` of `path`, which fails as a read
/// that timed out waiting for its answer: a failure with no status, unlike a canned `5xx`.
pub struct TimesOut {
    pub fake: Arc<FakeTransport>,
    pub path: &'static str,
}

impl gitea_core::http::Transport for TimesOut {
    fn execute(
        &self,
        req: gitea_core::http::transport::HttpRequest,
    ) -> futures::future::BoxFuture<'_, gitea_core::Result<gitea_core::http::transport::Response>>
    {
        let after_scheme = req.url.split_once("://").map_or(req.url.as_str(), |(_, r)| r);
        let path = after_scheme.find('/').map_or("/", |i| &after_scheme[i..]);
        let path = path.split(['?', '#']).next().unwrap_or(path);
        if req.method.as_str() == "GET" && path == self.path {
            return Box::pin(async {
                Err(gitea_core::Error::new(gitea_core::ErrorKind::Timeout {
                    host: "forge.test".into(),
                    after: std::time::Duration::from_secs(30),
                    phase: gitea_core::error::Phase::Headers,
                }))
            });
        }
        self.fake.execute(req)
    }
}

/// [`api`] over any transport: a [`TimesOut`].
pub fn api_over(transport: Arc<dyn gitea_core::http::Transport>) -> Api {
    Api::new(
        Client::builder(BASE, Auth::token("t"))
            .transport(transport)
            .retry(RetryPolicy::none())
            .probe_404(false)
            .build()
            .expect("test client"),
    )
}

/// The base the `repo`/`pr` wave's fixtures and snapshots use.
pub const EXAMPLE: &str = "https://git.example.org";

/// [`api`], at a named base, for the groups whose snapshots contain URLs.
pub fn api_at(base: &str, fake: Arc<FakeTransport>) -> Api {
    Api::new(
        Client::builder(base, Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy::none())
            .probe_404(false)
            .build()
            .expect("test client"),
    )
}

/// The repository `owner/name` on [`EXAMPLE`]'s host, as a command resolves the one it works
/// in: what a run or pull request URL on `git.example.org` is checked against.
pub fn here(owner: &str, name: &str) -> gitea_core::context::RepoContext {
    gitea_core::context::RepoContext {
        host: gitea_core::config::HostKey::parse(EXAMPLE).expect("the test host"),
        login: None,
        slug: gitea_core::types::RepoSlug::new(owner, name),
        source: gitea_core::context::RepoSource::Flag,
    }
}

/// A transport whose *unmatched* requests fail loudly.
///
/// A silent fallback turns "the command built the wrong path" into "the command got an empty
/// answer", which is a much longer debugging session.
pub fn transport() -> FakeTransport {
    FakeTransport::new().fallback(Canned::json(599, r#"{"message":"no route in this test"}"#))
}

/// Register a canned reply for `(method, path)`.
pub fn on(fake: FakeTransport, method: &str, path: &str, reply: Canned) -> FakeTransport {
    fake.on(carrier(method).method, path, reply)
}

/// Register a closure that sees the whole request, for pagination and body assertions.
///
/// Prefer this to a canned reply whenever the command paginates: a canned reply ignores `?page`
/// and re-serves a full page for ever, so no termination rule can fire and the walk runs to its
/// cap. Answering off the **query** rather than off a call counter is the point — a real server
/// decides from the request it was given.
pub fn on_fn<F>(fake: FakeTransport, method: &str, path: &str, f: F) -> FakeTransport
where
    F: Fn(&RecordedCall) -> Canned + Send + Sync + 'static,
{
    fake.on_fn(carrier(method).method, path, f)
}

/// A 204, which is what most of Gitea's mutating endpoints answer with.
pub fn empty() -> Canned {
    Canned::new(204)
}

/// `http::Method` by inference, for a test that builds a `FakeTransport` by hand.
pub fn method<T: std::str::FromStr>(name: &str) -> T {
    name.parse().unwrap_or_else(|_| panic!("{name} is a literal method name"))
}

/// A route that pages by number (a search or an Actions route) holding one page of items:
/// `first` for `?page=1` (or no page), `empty` for every later page. For `on_fn`, so a walk
/// through [`super::pages`] ends where the real route would rather than reading `first` for ever.
pub fn numbered(call: &RecordedCall, first: &str, empty: &str) -> Canned {
    match call.query_param("page") {
        None | Some("1") => Canned::json(200, first.to_owned()),
        Some(_) => Canned::json(200, empty.to_owned()),
    }
}

/// Every command `said` quotes (between backticks) pastes into a shell as it is: no
/// `<placeholder>`, which a shell reads as a redirect. A known value is filled in; an unknown one
/// is a bare word such as `BRANCH` or `URL`.
#[track_caller]
pub fn assert_pasteable(said: &str) {
    for quoted in said.split('`').skip(1).step_by(2) {
        assert!(
            !quoted.contains('<') && !quoted.contains('>'),
            "a shell reads <…> as a redirect: `{quoted}` in {said}"
        );
    }
}

/// Server text that tries every trick a terminal falls for: a window-title OSC ended by BEL, a
/// conceal SGR that hides what follows, a screen clear, a right-to-left override, and a bare
/// carriage return that would overwrite the line it ends.
pub const HOSTILE: &str = "\x1b]0;owned\x07\x1b[8mhidden\x1b[0m\x1b[2J\u{202e}rtl\rover";

/// A terminal that is one (so a view draws its terminal layout) but takes no colour, so
/// anything that controls it in what was printed came from the server.
pub fn plain_tty() -> Term {
    Term { tty: true, width: 80, color: false, hyperlinks: false }
}

/// `out`, a human view drawn for [`plain_tty`] or a pipe, holds no character that controls a
/// terminal: no escape, BEL, lone carriage return or bidi override, only newlines and tabs.
#[track_caller]
pub fn assert_inert(out: &str) {
    let bad: Vec<char> = out
        .chars()
        .filter(|c| !matches!(c, '\n' | '\t') && gitea_core::text::unprintable_in_prose(*c))
        .collect();
    assert!(bad.is_empty(), "server text reached the terminal raw ({bad:?}):\n{out}");
}

/// A canned JSON page that the paginator can *terminate* on.
///
/// A bare `Canned::json` repeats for ever, and `http::paginate` deliberately refuses to treat a
/// short page as the last one (Gitea clamps `limit` silently, so that rule loses data). A
/// `Link` header with no `rel="next"` is the authoritative end-of-collection signal, and Gitea
/// does send one — so a fake that omits it is not modelling the real server.
pub fn one_page(body: &str) -> Canned {
    Canned::json(200, body)
        .with_header("link", "<https://git.example.org/api/v1/x?page=1>; rel=\"first\"")
}

/// Answer page 1 with `first` and every later page with `[]`, from the request's own `?page`.
///
/// The other way to give a paginated fake an end. See [`on_fn`] for why this reads the query
/// rather than counting calls.
pub fn paged(call: &RecordedCall, first: &str) -> Canned {
    let page: usize = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
    Canned::json(200, if page == 1 { first } else { "[]" })
}

/// Requests matching `(method, path)`.
pub fn calls(t: &FakeTransport, method: &str, path: &str) -> Vec<RecordedCall> {
    t.calls().into_iter().filter(|c| c.method == *method && c.path == path).collect()
}

/// The command's own requests, as `METHOD path`, in order.
///
/// The client's one-off capability probe (`/settings/api`, then `/version`) is left out: it is
/// cached on the client and belongs to whichever walk asked first, not to the command under test.
pub fn requests(t: &FakeTransport) -> Vec<String> {
    t.calls()
        .into_iter()
        .filter(|c| !matches!(c.path.as_str(), "/api/v1/settings/api" | "/api/v1/version"))
        .map(|c| format!("{} {}", c.method.as_str(), c.path))
        .collect()
}

/// The `?page=` and `?limit=` of every `GET` to `path`, in order, as `page=P limit=L`: the
/// request sequence of a walk that pages by number.
pub fn page_requests(t: &FakeTransport, path: &str) -> Vec<String> {
    calls(t, "GET", path)
        .iter()
        .map(|c| {
            let param = |k| c.query_param(k).unwrap_or("-").to_owned();
            format!("page={} limit={}", param("page"), param("limit"))
        })
        .collect()
}

/// The JSON body of the single request to `(method, path)`.
pub fn body(t: &FakeTransport, method: &str, path: &str) -> Value {
    let calls = calls(t, method, path);
    assert_eq!(calls.len(), 1, "expected exactly one {method} {path}, got {}", calls.len());
    serde_json::from_str(&calls[0].body_str()).unwrap_or_else(|e| {
        panic!("{method} {path} body was not JSON ({e}): {:?}", calls[0].body_str())
    })
}

/// A `GlobalOpts` asking for `--json` with the named fields, which is what a snapshot of machine
/// output wants: the whole document, in the API's own names.
pub fn json_globals(fields: &str) -> GlobalOpts {
    GlobalOpts { json: Some(fields.to_owned()), ..GlobalOpts::default() }
}

/// A colourless 100-column terminal. Wide enough that layout tests exercise real column widths
/// rather than truncation, and colourless so goldens are reviewable.
pub fn term() -> Term {
    Term::tty(100)
}

/// Run `body` with a prepared and bound [`Emit`] for `table` over a buffer, and return what it
/// wrote: what a command's output step prints, without the command around it.
pub fn emitted(
    globals: &GlobalOpts,
    table: FieldTable,
    term: &Term,
    body: impl FnOnce(&mut Emit) -> gitea_core::Result<()>,
) -> String {
    let (mut emit, buf) = buffered(globals, table, term);
    body(&mut emit).expect("output step");
    buf.text()
}

/// A prepared and bound [`Emit`] for `table` that writes into `buf`, for a test that drives a
/// verb itself and reads back with [`crate::output::capture::Buffer::text`].
pub fn emit_into(
    globals: &GlobalOpts,
    table: FieldTable,
    term: &Term,
    buf: &crate::output::capture::Buffer,
) -> Emit {
    let Prepared::Ready(emit) = Emit::prepare(globals, table).expect("output flags") else {
        panic!("a bare --json is answered before any output step")
    };
    emit.bind(term).to(Sink::Buffer(buf.clone()))
}

/// A prepared and bound [`Emit`] for `table` over a fresh buffer, for a test that drives an
/// async output step itself; read what it wrote with [`crate::output::capture::Buffer::text`].
pub fn buffered(
    globals: &GlobalOpts,
    table: FieldTable,
    term: &Term,
) -> (Emit, crate::output::capture::Buffer) {
    let buf = crate::output::capture::Buffer::default();
    (emit_into(globals, table, term, &buf), buf)
}

/// `value` the way `--json <select>` prints it, piped (so: compact, one line).
pub fn as_json<T: serde::Serialize + ?Sized>(table: FieldTable, select: &str, value: &T) -> String {
    emitted(&json_globals(select), table, &Term::piped(), |e| e.json(value))
}

/// `items` the way a list command prints them for a human on `term`: the table `fill` builds,
/// with the banner and empty-list behaviour `shown` asks for.
pub fn listed<T: serde::Serialize>(
    term: &Term,
    items: &[T],
    shown: Shown<'_>,
    fill: impl FnOnce(&mut crate::output::Table),
) -> String {
    emitted(&GlobalOpts::default(), FieldTable::Ignored, term, |e| e.list(items, shown, fill))
}

/// A throwaway [`Request`] carrying the named method, so this module never names `http::Method`.
fn carrier(name: &str) -> Request {
    let mut req = Request::get("/");
    crate::api::set_method(&mut req, name).expect("test used a valid HTTP method");
    req
}

/// Run `gea <argv>` in-process, as `main` would, against `fake` and a `git` that sees `git()`.
///
/// For a test about what a whole command line does before (or instead of) any request: the
/// answer is the command's result, and [`FakeTransport::calls`] says what reached the wire.
/// The seam and the session are reset afterwards, so the next test on this thread starts clean.
pub fn run_argv(
    argv: &[&str],
    fake: Arc<FakeTransport>,
    git: fn() -> gitea_core::context::git::FakeGit,
) -> gitea_core::Result<()> {
    run_argv_withholding(argv, fake, git).0
}

/// [`run_argv`], with what a `--dry-run` among `argv` withheld: every write it would have sent.
pub fn run_argv_withholding(
    argv: &[&str],
    fake: Arc<FakeTransport>,
    git: fn() -> gitea_core::context::git::FakeGit,
) -> (gitea_core::Result<()>, Vec<gitea_core::dry_run::Withheld>) {
    use crate::cli::{Cmd, Parsed};
    use crate::runtime::testing::{self as seam, Seam};

    seam::install(Seam { transport: fake, git });
    let mut words: Vec<std::ffi::OsString> = vec!["gea".into()];
    words.extend(argv.iter().map(Into::into));
    let result = match Parsed::from_argv(&words) {
        Ok(parsed) => {
            let mut globals = parsed.globals();
            crate::cli::start(&mut globals, &parsed.leaf_path(), parsed.leaf()).and_then(|()| {
                match &parsed.cli.command {
                    Cmd::Porcelain(p) => p.run(&globals),
                    Cmd::Api(args) => crate::api::run(&globals, args, parsed.leaf()),
                    Cmd::Web(args) => crate::web::run(&globals, args, parsed.leaf()),
                    // Parsed by `gea_raw` before the derive tree, as the binary does: never here.
                    Cmd::Raw { .. } => Ok(()),
                }
            })
        }
        Err(e) => panic!("`gea {}` does not parse: {e:?}", argv.join(" ")),
    };
    let withheld = crate::session::dry_run().map(|d| d.log().entries()).unwrap_or_default();
    seam::clear();
    crate::session::begin(&GlobalOpts::default());
    (result, withheld)
}

/// A checkout of `o/r` on branch `feature`, whose `origin` is the seam's instance.
pub fn checkout() -> gitea_core::context::git::FakeGit {
    gitea_core::context::git::FakeGit::repo()
        .with_branch("feature")
        .with_remote("origin", "https://forge.test/o/r.git")
}

/// [`run_argv`], also returning what the command wrote to standard output.
pub fn run_captured(
    argv: &[&str],
    fake: Arc<FakeTransport>,
    git: fn() -> gitea_core::context::git::FakeGit,
) -> (gitea_core::Result<()>, String) {
    let buf = crate::output::capture::install();
    let result = run_argv(argv, fake, git);
    crate::output::capture::release();
    (result, buf.text())
}

/// `gea <argv>` run twice: once as typed into a pipe, and once on a colour terminal with
/// `--output` naming a fresh file. Returns what the first printed and what the second wrote to
/// the file, having checked that the second printed nothing on stdout, wrote no escape sequence,
/// and succeeded.
///
/// For a test that a leaf's output honours `--output`: the two must be equal, because a file is
/// read by a program (`git apply`, `cut`) the way a pipe is, whatever terminal the command ran on.
pub fn printed_and_saved(
    argv: &[&str],
    fake: &Arc<FakeTransport>,
    git: fn() -> gitea_core::context::git::FakeGit,
) -> (String, String) {
    let (result, printed) = run_captured(argv, Arc::clone(fake), git);
    result.unwrap_or_else(|e| panic!("`gea {}` failed: {e}", argv.join(" ")));
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("out");
    let path_arg = path.display().to_string();
    let mut with = argv.to_vec();
    with.extend(["--output", path_arg.as_str()]);
    crate::runtime::testing::draw_for(crate::output::Term {
        tty: true,
        width: 80,
        color: true,
        hyperlinks: true,
    });
    let (result, stdout) = run_captured(&with, Arc::clone(fake), git);
    result.unwrap_or_else(|e| panic!("`gea {}` failed: {e}", with.join(" ")));
    assert_eq!(stdout, "", "`gea {}` printed on stdout despite --output", with.join(" "));
    let saved = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("`gea {}` wrote no file: {e}", with.join(" ")));
    assert!(
        !saved.contains('\x1b'),
        "`gea {}` on a terminal wrote escape sequences to its --output file: {saved:?}",
        with.join(" ")
    );
    (printed, saved)
}

/// `gea <argv> --output <file>` over a file an earlier run left behind, returning what the file
/// holds afterwards, having checked that the command succeeded.
///
/// For a test that a command whose answer is empty still replaces `--output`'s file, so a script
/// does not read the earlier run's output as this one's.
pub fn saved_over_stale(
    argv: &[&str],
    fake: &Arc<FakeTransport>,
    git: fn() -> gitea_core::context::git::FakeGit,
) -> String {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let path = dir.path().join("out");
    std::fs::write(&path, "an earlier run's output\n").expect("the stale file is written");
    let path_arg = path.display().to_string();
    let mut with = argv.to_vec();
    with.extend(["--output", path_arg.as_str()]);
    let (result, _) = run_captured(&with, Arc::clone(fake), git);
    result.unwrap_or_else(|e| panic!("`gea {}` failed: {e}", with.join(" ")));
    std::fs::read_to_string(&path).expect("the output file is still there")
}

/// Every line of `runs` through [`run_captured`], as one reviewable report: the command line,
/// what it printed, and how it ended.
///
/// For pinning a group's whole output contract (human, `--json`, `--jq`, bare `--json`, an empty
/// list) in one snapshot, so a change to any of it shows up as one reviewed diff.
pub fn output_report(
    runs: &[&[&str]],
    fake: &Arc<FakeTransport>,
    git: fn() -> gitea_core::context::git::FakeGit,
) -> String {
    let mut report = String::new();
    for argv in runs {
        let (result, out) = run_captured(argv, Arc::clone(fake), git);
        let ending = match result {
            Ok(()) => "ok".to_owned(),
            Err(e) => format!("exit {}: {e}", e.exit_code()),
        };
        report.push_str(&format!("$ gea {}\n{out}-> {ending}\n\n", argv.join(" ")));
    }
    report
}

/// The same helpers, with [`example::api`] at [`EXAMPLE`]: for the groups (`times`, `stopwatch`,
/// `wiki`, `mirror`, `package`, `nodeinfo`) whose snapshots name that host.
pub mod example {
    pub use super::{as_json, emitted, listed, method, one_page, term};

    /// An `Api` over a fake transport, at [`super::EXAMPLE`].
    pub fn api(
        fake: std::sync::Arc<gitea_core::http::transport::FakeTransport>,
    ) -> gitea_client::Api {
        super::api_at(super::EXAMPLE, fake)
    }
}

/// `line` split into words as a POSIX shell splits it, for the quoting [`shell_word`] writes:
/// blanks separate words, and `'…'` holds anything but a `'`, which is spelled `'\''`.
///
/// [`shell_word`]: gitea_core::dry_run::shell_word
pub fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' => words.extend(word.take()),
            '\'' => {
                let w = word.get_or_insert_with(String::new);
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    w.push(q);
                }
            }
            '\\' => word.get_or_insert_with(String::new).extend(chars.next()),
            other => word.get_or_insert_with(String::new).push(other),
        }
    }
    words.extend(word);
    words
}

/// A printed `gea …` command parsed back by the real command line, as if pasted into a shell:
/// what it means, or clap's refusal.
pub fn parse_back(printed: &str) -> Result<clap::ArgMatches, clap::Error> {
    crate::cli::command().try_get_matches_from(shell_words(printed))
}

/// The values the argument `id` has on the leaf [`parse_back`] reached through `path`, as given;
/// empty when it has none or there is no such leaf.
pub fn leaf_values(matches: &clap::ArgMatches, path: &[&str], id: &str) -> Vec<String> {
    path.iter()
        .try_fold(matches, |m, name| m.subcommand_matches(name))
        .and_then(|leaf| leaf.get_raw(id))
        .map(|raw| raw.map(|v| v.to_string_lossy().into_owned()).collect())
        .unwrap_or_default()
}

thread_local! {
    static ASIDES: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// What [`super::aside`] said while `run` ran on this thread, as if stderr were a terminal.
pub fn asides(run: impl FnOnce()) -> Vec<String> {
    ASIDES.with(|a| *a.borrow_mut() = Some(Vec::new()));
    run();
    ASIDES.with(|a| a.borrow_mut().take().unwrap_or_default())
}

thread_local! {
    static WARNINGS: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// What [`super::warn`] said while `run` ran on this thread, as it would be printed.
pub fn warnings(run: impl FnOnce()) -> Vec<String> {
    WARNINGS.with(|w| *w.borrow_mut() = Some(Vec::new()));
    run();
    WARNINGS.with(|w| w.borrow_mut().take().unwrap_or_default())
}

/// Record `message` when a test is collecting warnings; whether it did.
pub(super) fn warned(message: &str) -> bool {
    WARNINGS.with(|w| match w.borrow_mut().as_mut() {
        Some(said) => {
            said.push(crate::output::table::inert(message).into_owned());
            true
        }
        None => false,
    })
}

/// Record `message` when a test is collecting asides; whether it did.
pub(super) fn aside(message: &str) -> bool {
    ASIDES.with(|a| match a.borrow_mut().as_mut() {
        Some(said) => {
            said.push(crate::output::table::inert(message).into_owned());
            true
        }
        None => false,
    })
}

/// The unit tests that run a real git, run with git's repository variables set, as
/// `git rebase --exec` and a hook set them. Bug this prevents: they changed the repository the
/// variables name. They run gea's own git in process, which keeps the settings a `git -c` hands
/// on, as git does: only the variables that name the repository are set.
#[test]
fn the_callers_repository_is_left_alone() {
    gea_testenv::assert_tests_leave_the_callers_repository_location_alone(&[
        "cmd::auth::setup_git::tests::",
        "cmd::pr::backport::tests::",
        "cmd::pr::checkout::tests::",
        "cmd::pr::cleanup::tests::",
        "cmd::pr::merge::tests::",
        "cmd::repo::sync::tests::",
        "cmd::support::tree_moves::tests::",
    ]);
}
