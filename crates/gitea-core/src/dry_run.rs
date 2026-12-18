//! Dry runs: send the reads, withhold the writes, and say what the writes would have been.
//!
//! # The shape, and why it is structural
//!
//! A dry run is not something each command implements. It is a property of the two seams every
//! command already goes through to change anything: the HTTP [`Transport`] and the [`GitCtx`]
//! that runs `git`. [`DryRunTransport`] and [`DryRunGit`] wrap those seams, so a command that
//! was written before dry runs existed — or one written next year by somebody who never heard of
//! them — withholds its writes without a line of code to forget.
//!
//! - A **read** passes through untouched: `GET`, `HEAD` and `OPTIONS` on the wire; `rev-parse`,
//!   `log`, `config --get` and their kin in git. A dry run that refused to read could not find
//!   the issue it was about to close, and would preview nothing.
//! - A **write** is recorded in the shared [`DryRunLog`] and answered with
//!   [`ErrorKind::DryRunWithheld`]. The command therefore **stops at its first write**: there is
//!   no invented response for it to carry on with, so it cannot go on to print a URL for a pull
//!   request that does not exist, or to act on an id the server never assigned.
//!
//! The binary prints the log when the command returns. A loop over independent targets can keep
//! going past a withheld write ([`withheld`] tells it which error that is) and every write it
//! would have made ends up in the same log.
//!
//! # What is printed is what would have been sent, minus the secrets
//!
//! URLs go through [`redact::url`]; JSON and form bodies have every value under a
//! secret-looking key replaced with [`redact::MASK`] (see [`redact::is_sensitive_body_key`]).
//! A dry run exists to be read and pasted into a review, which is exactly where a leaked
//! password would end up.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use http::Method;
use serde_json::Value;

use crate::context::git::{GitCtx, GitIo, GitOutput, Remote};
use crate::error::{Error, ErrorKind, Result};
use crate::http::multipart::Part;
use crate::http::transport::{HttpRequest, OutBody, Response, Transport};
use crate::http::{Source, redact};

/// Everything a dry run withheld, in the order it was withheld.
///
/// Shared (`Arc`) between the transports, the git wrapper and whoever prints the report. A
/// `std` mutex because it is only ever held for one push or one clone, never across an `.await`.
#[derive(Debug, Default)]
pub struct DryRunLog {
    entries: Mutex<Vec<Withheld>>,
}

impl DryRunLog {
    /// A fresh, empty log, already shareable.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Record a withheld write and return the error that stops the command there.
    pub fn withhold(&self, what: Withheld) -> Error {
        let err = Error::new(ErrorKind::DryRunWithheld { what: what.to_string() });
        if let Ok(mut entries) = self.entries.lock() {
            entries.push(what);
        }
        err
    }

    /// Everything withheld so far.
    pub fn entries(&self) -> Vec<Withheld> {
        self.entries.lock().map(|e| e.clone()).unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.lock().map(|e| e.is_empty()).unwrap_or(true)
    }
}

/// Whether `err` is a dry run's withheld write rather than a real failure.
///
/// For a command that acts on several independent targets: it may treat a withheld write as
/// done and carry on to the next target, so the report lists all of them. It must not print a
/// per-target success line for it.
pub fn withheld(err: &Error) -> bool {
    matches!(err.kind(), ErrorKind::DryRunWithheld { .. })
}

/// One write a dry run did not perform.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Withheld {
    /// An HTTP request other than a read.
    Request(WithheldRequest),
    /// A local command that would have changed something: a `git push`, a `git clone`.
    Command(WithheldCommand),
}

impl fmt::Display for Withheld {
    /// The one-line form: `POST https://host/api/v1/…` or `git -C dir push origin main`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(r) => write!(f, "{} {}", r.method, r.url),
            Self::Command(c) => c.fmt(f),
        }
    }
}

/// An HTTP request a dry run withheld. The URL is already redacted.
#[derive(Debug, Clone, PartialEq)]
pub struct WithheldRequest {
    pub method: Method,
    pub url: String,
    pub body: WithheldBody,
}

/// The body of a withheld request, in the most readable form available.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum WithheldBody {
    None,
    /// A JSON document, secret values masked.
    Json(Value),
    /// `application/x-www-form-urlencoded` pairs, secret values masked.
    Form(Vec<(String, String)>),
    /// A body that is not shown byte for byte: an upload, a multipart form, opaque bytes. The
    /// text says what it would have been.
    Described(String),
}

/// A local command a dry run withheld.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithheldCommand {
    pub program: String,
    /// Where it would have run; `None` is the current directory.
    pub dir: Option<PathBuf>,
    /// Arguments, credentials in URLs already redacted.
    pub args: Vec<String>,
}

impl fmt::Display for WithheldCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.program)?;
        if let Some(dir) = &self.dir {
            write!(f, " -C {}", shell_word(&dir.to_string_lossy()))?;
        }
        for arg in &self.args {
            write!(f, " {}", shell_word(arg))?;
        }
        Ok(())
    }
}

/// Quote a word only when a shell would split or expand it, so the common case stays readable
/// and the uncommon one stays pasteable.
fn shell_word(s: &str) -> String {
    let plain = !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./:=@,+%^".contains(&b));
    if plain { s.to_owned() } else { format!("'{}'", s.replace('\'', r"'\''")) }
}

// ------------------------------------------------------------------------------------ HTTP

/// Whether an HTTP method only reads.
///
/// The three a dry run sends. Everything else — including methods nobody uses against Gitea —
/// is a write until proven otherwise, which is the safe direction to be wrong in.
pub fn is_read(method: &Method) -> bool {
    *method == Method::GET || *method == Method::HEAD || *method == Method::OPTIONS
}

/// A transport that sends reads through `inner` and withholds everything else.
pub struct DryRunTransport {
    inner: Arc<dyn Transport>,
    log: Arc<DryRunLog>,
}

impl DryRunTransport {
    pub fn new(inner: Arc<dyn Transport>, log: Arc<DryRunLog>) -> Self {
        Self { inner, log }
    }
}

impl fmt::Debug for DryRunTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DryRunTransport").field("inner", &self.inner.name()).finish()
    }
}

impl Transport for DryRunTransport {
    fn execute(&self, req: HttpRequest) -> BoxFuture<'_, Result<Response>> {
        if is_read(&req.method) {
            return self.inner.execute(req);
        }
        let err = self.log.withhold(Withheld::Request(describe_request(&req)));
        Box::pin(async move { Err(err) })
    }

    fn name(&self) -> &'static str {
        "DryRunTransport"
    }
}

/// The record of a request, built from what would have gone on the wire.
pub fn describe_request(req: &HttpRequest) -> WithheldRequest {
    let secret_data = req.url.contains("/actions/secrets/");
    WithheldRequest {
        method: req.method.clone(),
        url: redact::url(&req.url).into_owned(),
        body: describe_body(&req.body, secret_data),
    }
}

/// Describe a request body. `secret_data` marks an Actions secret, whose `data` is the secret.
pub fn describe_body(body: &OutBody, secret_data: bool) -> WithheldBody {
    match body {
        OutBody::Empty => WithheldBody::None,
        OutBody::Bytes { mime, data } => describe_bytes(mime, data, secret_data),
        OutBody::Stream { mime, src, .. } => {
            WithheldBody::Described(format!("{mime} body from {}", describe_source(src)))
        }
        OutBody::Multipart { parts, .. } => WithheldBody::Described(format!(
            "multipart form: {}",
            parts.iter().map(describe_part).collect::<Vec<_>>().join(", ")
        )),
    }
}

fn describe_bytes(mime: &str, data: &[u8], secret_data: bool) -> WithheldBody {
    let essence = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if (essence == "application/json" || essence.ends_with("+json"))
        && let Ok(mut value) = serde_json::from_slice::<Value>(data)
    {
        redact::json_body(&mut value, secret_data);
        return WithheldBody::Json(value);
    }
    if essence == "application/x-www-form-urlencoded" {
        let decoded: Vec<(String, String)> = String::from_utf8_lossy(data)
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|pair| {
                let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
                (form_decode(k), form_decode(v))
            })
            .collect();
        return form(&decoded);
    }
    WithheldBody::Described(format!("{} bytes of {mime}", data.len()))
}

/// Describe a web-route request body, as [`crate::web::WebClient`] would have sent it.
pub fn describe_web_body(body: &crate::web::client::WebBody) -> WithheldBody {
    use crate::web::client::WebBody;
    match body {
        WebBody::None => WithheldBody::None,
        WebBody::Form(fields) => form(fields),
        WebBody::Json(data) => describe_bytes("application/json", data, false),
    }
}

/// Form fields as a dry run shows them: every value through [`redact::body_pairs`].
fn form(fields: &[(String, String)]) -> WithheldBody {
    WithheldBody::Form(redact::body_pairs(fields.iter().map(|(k, v)| (k.as_str(), v.as_str()))))
}

/// Decode one half of a form pair, with the same rules the query string uses. A value that does
/// not decode to UTF-8 is shown as sent rather than dropped.
fn form_decode(s: &str) -> String {
    crate::http::encode::decode_query(s).map_or_else(|| s.to_owned(), |d| d.into_owned())
}

fn describe_source(src: &Source) -> String {
    match src {
        Source::Path(p) => p.display().to_string(),
        Source::Bytes(b) => format!("{} bytes in memory", b.len()),
        Source::Stdin => "stdin".to_owned(),
    }
}

fn describe_part(part: &Part) -> String {
    match &part.filename {
        Some(name) => format!("{} = {name} ({})", part.name, describe_source(&part.src)),
        None => format!("{} ({})", part.name, describe_source(&part.src)),
    }
}

// ------------------------------------------------------------------------------------- git

/// A [`GitCtx`] that runs reads and withholds writes.
///
/// Wraps the context a command was going to use, so `clone`, `fetch`, `push`, `checkout` and
/// every other provided method — all written in terms of [`GitCtx::exec`] — are covered by
/// classifying one argv.
pub struct DryRunGit<G> {
    inner: G,
    log: Arc<DryRunLog>,
    /// Shown as `git -C <dir>` in the report.
    dir: Option<PathBuf>,
}

impl<G: GitCtx> DryRunGit<G> {
    pub fn new(inner: G, log: Arc<DryRunLog>, dir: Option<PathBuf>) -> Self {
        Self { inner, log, dir }
    }

    fn withhold(&self, args: &[OsString]) -> Error {
        self.log.withhold(Withheld::Command(WithheldCommand {
            program: "git".to_owned(),
            dir: self.dir.clone(),
            args: args.iter().map(|a| redact::url(&a.to_string_lossy()).into_owned()).collect(),
        }))
    }
}

impl<G: GitCtx> GitCtx for DryRunGit<G> {
    fn exec(&self, argv: &[OsString], io: GitIo) -> Result<GitOutput> {
        if git_reads_only(argv) { self.inner.exec(argv, io) } else { Err(self.withhold(argv)) }
    }

    fn git_dir(&self) -> Result<Option<PathBuf>> {
        self.inner.git_dir()
    }

    fn remotes(&self) -> Result<Vec<Remote>> {
        self.inner.remotes()
    }

    fn config_get(&self, key: &str) -> Result<Option<String>> {
        self.inner.config_get(key)
    }

    fn config_get_regexp(&self, pattern: &str) -> Result<Vec<(String, String)>> {
        self.inner.config_get_regexp(pattern)
    }

    fn config_set_local(&self, key: &str, value: &str) -> Result<()> {
        Err(self.withhold(&os(&["config", "--local", key, value])))
    }

    fn config_unset_local(&self, key: &str) -> Result<()> {
        Err(self.withhold(&os(&["config", "--local", "--unset", key])))
    }

    fn current_branch(&self) -> Result<Option<String>> {
        self.inner.current_branch()
    }

    fn remote_head(&self, remote: &str) -> Result<Option<String>> {
        self.inner.remote_head(remote)
    }
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

/// What a read-only form of one `git` subcommand may carry.
struct ReadForm {
    sub: &'static str,
    /// Options it may take. An entry ending in `=` matches any `--opt=value`; anything not
    /// listed makes the invocation a write, however harmless it might be.
    flags: &'static [&'static str],
    positionals: Positionals,
}

/// Which non-option words a read-only form may carry.
#[derive(Clone, Copy)]
enum Positionals {
    /// Revisions, ranges, paths, patterns: none of them writes.
    Any,
    /// At most this many (`symbolic-ref NAME` reads; `symbolic-ref NAME REF` writes).
    AtMost(usize),
    /// A remote and refspecs, none naming a local destination (`src:dst` writes `dst`).
    NoLocalDestination,
}

/// Every read-only form gea, or anything built on its `GitCtx`, is allowed to run during a dry
/// run. An allowlist of options per subcommand rather than a denylist of writing ones: git
/// grows options (`diff --output`, `fetch --unshallow`) faster than a denylist could follow,
/// and an unknown option costs a dry run its preview where a missed one would break its promise.
const READ_FORMS: &[ReadForm] = &[
    ReadForm {
        sub: "rev-parse",
        flags: &[
            "--git-dir",
            "--show-toplevel",
            "--is-inside-work-tree",
            "--verify",
            "--quiet",
            "-q",
            "--abbrev-ref",
            "--short",
            "--short=",
            "--symbolic-full-name",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "symbolic-ref",
        flags: &["--quiet", "-q", "--short"],
        positionals: Positionals::AtMost(1),
    },
    ReadForm {
        sub: "merge-base",
        flags: &["--is-ancestor", "--all", "--fork-point", "--octopus", "--independent"],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "status",
        flags: &[
            "--porcelain",
            "--porcelain=",
            "-s",
            "--short",
            "-b",
            "--branch",
            "-z",
            "--untracked-files=",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "log",
        flags: &[
            "--reverse",
            "--no-merges",
            "--first-parent",
            "--pretty=",
            "--format=",
            "--oneline",
            "--max-count=",
            "--abbrev-commit",
            "--no-decorate",
            "--no-color",
            "--date=",
            "-z",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "diff",
        flags: &[
            "--name-only",
            "--name-status",
            "--stat",
            "--numstat",
            "--shortstat",
            "--quiet",
            "--exit-code",
            "--no-color",
            "--no-ext-diff",
            "--patch",
            "-p",
            "--binary",
            "--cached",
            "--staged",
            "-z",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "show",
        flags: &[
            "--format=",
            "--pretty=",
            "--no-patch",
            "-s",
            "--stat",
            "--name-only",
            "--oneline",
            "--quiet",
            "--no-color",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "rev-list",
        flags: &[
            "--count",
            "--reverse",
            "--no-merges",
            "--first-parent",
            "--max-count=",
            "--left-right",
        ],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "for-each-ref",
        flags: &["--format=", "--sort=", "--count=", "--points-at=", "--contains=", "--merged="],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "ls-remote",
        flags: &["--heads", "--tags", "--refs", "--quiet", "-q", "--exit-code", "--symref"],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "show-ref",
        flags: &["--verify", "--quiet", "-q", "--heads", "--tags", "--hash", "-s"],
        positionals: Positionals::Any,
    },
    ReadForm { sub: "cat-file", flags: &["-t", "-s", "-e", "-p"], positionals: Positionals::Any },
    ReadForm {
        sub: "ls-files",
        flags: &["--cached", "-c", "--others", "-o", "--exclude-standard", "--error-unmatch", "-z"],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "describe",
        flags: &["--tags", "--always", "--abbrev=", "--exact-match", "--long"],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "name-rev",
        flags: &["--name-only", "--no-undefined"],
        positionals: Positionals::Any,
    },
    ReadForm {
        sub: "check-ref-format",
        flags: &["--branch", "--normalize", "--allow-onelevel"],
        positionals: Positionals::Any,
    },
    ReadForm { sub: "var", flags: &[], positionals: Positionals::Any },
    ReadForm {
        sub: "branch",
        flags: &[
            "--show-current",
            "--list",
            "-l",
            "-a",
            "--all",
            "-r",
            "--remotes",
            "-v",
            "-vv",
            "--format=",
            "--sort=",
        ],
        positionals: Positionals::AtMost(0),
    },
    // A fetch moves only remote-tracking refs, the way a GET moves only bytes — unless a refspec
    // names a local destination. `--prune`, `--tags`, `--depth`, `--unshallow` and the rest are
    // not listed, so each is a write.
    ReadForm {
        sub: "fetch",
        flags: &["--quiet", "-q", "--no-tags", "--progress"],
        positionals: Positionals::NoLocalDestination,
    },
];

/// Whether `argv` (the arguments after `git`) only reads.
///
/// An allowlist all the way down: a subcommand, an option, or a shape of positional this does
/// not know is a write. Wrongly withholding a read costs a dry run its preview; wrongly running
/// a write breaks the promise the flag makes.
pub fn git_reads_only(argv: &[OsString]) -> bool {
    let words: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let rest = skip_global_options(&words);
    let Some((sub, args)) = rest.split_first() else { return true };
    match sub.as_str() {
        "config" => config_reads_only(args),
        "remote" => remote_reads_only(args),
        "worktree" => {
            args.first().is_some_and(|a| a == "list")
                && args.iter().skip(1).all(|a| matches!(a.as_str(), "--porcelain" | "-v" | "-z"))
        }
        "tag" => {
            let listing = args.iter().any(|a| a == "-l" || a == "--list");
            args.iter().all(|a| {
                if a.starts_with('-') {
                    matches!(a.as_str(), "-l" | "--list")
                        || a.starts_with("--sort=")
                        || a.starts_with("--format=")
                } else {
                    listing
                }
            })
        }
        other => {
            READ_FORMS.iter().find(|f| f.sub == other).is_some_and(|form| form_allows(form, args))
        }
    }
}

fn form_allows(form: &ReadForm, args: &[String]) -> bool {
    let (flags, positionals): (Vec<&String>, Vec<&String>) =
        args.iter().partition(|a| a.starts_with('-') && a.len() > 1);
    let flag_ok = |a: &str| {
        form.flags.iter().any(|f| if f.ends_with('=') { a.starts_with(f) } else { a == *f })
    };
    if !flags.iter().all(|a| flag_ok(a)) {
        return false;
    }
    match form.positionals {
        Positionals::Any => true,
        Positionals::AtMost(n) => positionals.len() <= n,
        Positionals::NoLocalDestination => {
            positionals.iter().skip(1).all(|p| !(p.contains(':') && !p.contains("://")))
        }
    }
}

/// `git remote` reads only as `remote`, `remote -v`, or `remote get-url [--push|--all] NAME`.
/// `remote -v add …` is an `add`, whatever came before it.
fn remote_reads_only(args: &[String]) -> bool {
    match args.split_first() {
        None => true,
        Some((first, rest)) if first == "-v" || first == "--verbose" => rest.is_empty(),
        Some((first, rest)) if first == "get-url" => {
            rest.iter().all(|a| !a.starts_with('-') || a == "--push" || a == "--all")
        }
        Some(_) => false,
    }
}

/// `git config` reads only with a get or list action, and only read-only modifiers beside it.
fn config_reads_only(args: &[String]) -> bool {
    const GETS: &[&str] = &["--get", "--get-all", "--get-regexp", "--get-urlmatch", "--list", "-l"];
    const MODIFIERS: &[&str] = &[
        "--local",
        "--global",
        "--system",
        "--null",
        "-z",
        "--name-only",
        "--includes",
        "--show-origin",
        "--show-scope",
    ];
    let mut flags = args.iter().filter(|a| a.starts_with('-'));
    let has_get = args.iter().any(|a| GETS.contains(&a.as_str()));
    has_get
        && flags.all(|a| {
            GETS.contains(&a.as_str())
                || MODIFIERS.contains(&a.as_str())
                || a.starts_with("--type=")
        })
}

/// Drop `git`'s own options (`-C dir`, `-c k=v`, `--no-pager`, …) to reach the subcommand.
fn skip_global_options(words: &[String]) -> &[String] {
    let mut i = 0;
    while let Some(w) = words.get(i) {
        match w.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => i += 2,
            w if w.starts_with('-') => i += 1,
            _ => break,
        }
    }
    words.get(i..).unwrap_or(&[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::git::FakeGit;
    use crate::http::transport::{Canned, FakeTransport};
    use bytes::Bytes;
    use http::HeaderMap;

    fn req(method: Method, url: &str, body: OutBody) -> HttpRequest {
        HttpRequest { method, url: url.to_owned(), headers: HeaderMap::new(), body, timeout: None }
    }

    fn json(v: &str) -> OutBody {
        OutBody::Bytes { mime: "application/json".into(), data: Bytes::from(v.to_owned()) }
    }

    /// The promise the flag makes: a write never reaches the transport underneath, and a read
    /// does, unrecorded.
    #[tokio::test]
    async fn reads_pass_through_and_writes_are_recorded_but_never_sent() {
        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
        let log = DryRunLog::new();
        let t = DryRunTransport::new(fake.clone(), log.clone());

        t.execute(req(Method::GET, "https://h/api/v1/user", OutBody::Empty)).await.unwrap();
        assert!(log.is_empty(), "a read is not a withheld write");

        for m in [Method::POST, Method::PATCH, Method::PUT, Method::DELETE] {
            let e = t
                .execute(req(m.clone(), "https://h/api/v1/repos/o/r/issues", json("{}")))
                .await
                .unwrap_err();
            assert!(withheld(&e), "{m}: {e:?}");
        }
        assert_eq!(fake.call_count(), 1, "only the GET may reach the inner transport");
        assert_eq!(log.entries().len(), 4);
    }

    /// Bug this prevents: `gea admin user create --password … --dry-run` printing the password
    /// into a terminal scrollback or a CI log, which is the very place a dry run gets pasted.
    #[test]
    fn secrets_in_bodies_and_urls_are_masked() {
        let r = describe_request(&req(
            Method::POST,
            "https://h/api/v1/admin/users?token=s3cretvalue",
            json(
                r#"{"username":"bob","password":"hunter2","must_change_password":true,"nested":{"secret":"x"}}"#,
            ),
        ));
        assert!(!r.url.contains("s3cretvalue"), "{}", r.url);
        let WithheldBody::Json(v) = r.body else { panic!("a JSON body stays JSON") };
        assert_eq!(v["username"], "bob");
        assert_eq!(v["password"], redact::MASK);
        assert_eq!(v["must_change_password"], true, "a flag is not a secret");
        assert_eq!(v["nested"]["secret"], redact::MASK);

        let secret = describe_request(&req(
            Method::PUT,
            "https://h/api/v1/repos/o/r/actions/secrets/TOKEN",
            json(r#"{"data":"the-secret"}"#),
        ));
        let WithheldBody::Json(v) = secret.body else { panic!("JSON") };
        assert_eq!(v["data"], redact::MASK, "an Actions secret's data is the secret");

        let form = describe_body(
            &OutBody::Bytes {
                mime: "application/x-www-form-urlencoded".into(),
                data: Bytes::from_static(b"user_name=bob&password=hunter%202"),
            },
            false,
        );
        assert_eq!(
            form,
            WithheldBody::Form(vec![
                ("user_name".into(), "bob".into()),
                ("password".into(), redact::MASK.into())
            ])
        );
    }

    /// Bug this prevents: a form value carrying credentials in a URL (`clone_addr` with
    /// userinfo) printed in clear because only its key was checked. Every body encoding goes
    /// through one rule.
    #[test]
    fn a_url_in_a_form_value_is_redacted_in_every_encoding() {
        let urlencoded = describe_body(
            &OutBody::Bytes {
                mime: "application/x-www-form-urlencoded".into(),
                data: Bytes::from_static(
                    b"clone_addr=https%3A%2F%2Fbob%3Atok123secret%40h%2Fo%2Fr",
                ),
            },
            false,
        );
        let web = describe_web_body(&crate::web::client::WebBody::Form(vec![(
            "clone_addr".into(),
            "https://bob:tok123secret@h/o/r".into(),
        )]));
        for body in [urlencoded, web] {
            let WithheldBody::Form(pairs) = body else { panic!("a form") };
            assert!(!pairs[0].1.contains("tok123secret"), "{pairs:?}");
            assert!(pairs[0].1.contains("bob"), "the user name is kept: {pairs:?}");
        }
    }

    #[test]
    fn uploads_are_described_rather_than_dumped() {
        let body = describe_body(
            &OutBody::Multipart {
                parts: vec![Part::file("attachment", "/tmp/a.zip")],
                progress: Default::default(),
            },
            false,
        );
        let WithheldBody::Described(text) = body else { panic!("described") };
        assert!(text.contains("attachment = a.zip (/tmp/a.zip)"), "{text}");
    }

    #[test]
    fn git_reads_are_classified_by_an_allowlist() {
        let reads: &[&[&str]] = &[
            &["rev-parse", "--git-dir"],
            &["-C", "x", "log", "--reverse"],
            &["config", "--get", "remote.origin.url"],
            &["remote", "-v"],
            &["remote"],
            &["branch", "--show-current"],
            &["symbolic-ref", "refs/remotes/origin/HEAD"],
            &["fetch", "origin", "main"],
            &["fetch", "https://h/o/r.git", "main"],
            &["worktree", "list"],
            &["status", "--porcelain"],
            &["log", "--reverse", "--no-merges", "--pretty=format:%s", "main..HEAD"],
            &["merge-base", "--is-ancestor", "a", "b"],
            &["rev-parse", "--verify", "--quiet", "abc^{commit}"],
            &["config", "--get-regexp", "remote\\..*\\.url"],
            &["remote", "get-url", "origin"],
            &["fetch", "--quiet", "origin"],
            &["tag", "--list", "v*"],
            // How `GitCli` carries `--insecure-skip-tls-verify`'s trusted roots, should they ever
            // reach an argv: git's own options, skipped before the subcommand is classified.
            &["-c", "http.https://h/.sslVerify=false", "fetch", "origin"],
        ];
        let writes: &[&[&str]] = &[
            &["push", "origin", "main"],
            &["clone", "https://h/o/r.git", "r"],
            &["checkout", "-b", "x"],
            &["config", "--local", "gea.repo", "o/r"],
            &["remote", "add", "fork", "url"],
            &["branch", "-D", "x"],
            &["branch", "new-branch"],
            &["fetch", "origin", "pull/5/head:pr-5"],
            &["fetch", "--prune", "origin"],
            &["symbolic-ref", "HEAD", "refs/heads/x"],
            &["worktree", "add", "p"],
            &["reset", "--hard", "x"],
            &["merge", "--ff-only", "x"],
            &["submodule", "update"],
            &["frobnicate"],
            &["-c", "http.https://h/.sslVerify=false", "push", "origin", "main"],
            // Options that make a read-looking command write, each one a reason the classifier
            // is an allowlist of options rather than of subcommands.
            &["fetch", "-P", "origin"],
            &["fetch", "--prune-tags", "origin"],
            &["fetch", "--tags", "origin"],
            &["fetch", "--depth=1", "origin"],
            &["fetch", "--unshallow", "origin"],
            &["fetch", "--deepen=2", "origin"],
            &["fetch", "--shallow-since=2020-01-01", "origin"],
            &["fetch", "--force", "origin", "main"],
            &["diff", "--output=/tmp/x", "a", "b"],
            &["diff", "--output", "/tmp/x"],
            &["log", "--output=/tmp/x"],
            &["config", "--get", "x", "--unset"],
            &["config", "user.name", "x"],
            &["remote", "set-url", "origin", "u"],
            &["remote", "-v", "add", "fork", "u"],
            &["remote", "--verbose", "remove", "fork"],
            &["tag", "v1"],
            &["worktree", "list", "--frob"],
            &["symbolic-ref", "--delete", "HEAD"],
        ];
        for argv in reads {
            assert!(git_reads_only(&os(argv)), "{argv:?} reads");
        }
        for argv in writes {
            assert!(!git_reads_only(&os(argv)), "{argv:?} writes");
        }
    }

    #[test]
    fn a_withheld_git_command_is_recorded_and_not_run() {
        let log = DryRunLog::new();
        let git = DryRunGit::new(FakeGit::repo(), log.clone(), Some(PathBuf::from("/work/r")));
        let e =
            git.run(&["push", "https://bob:pw@h/o/r.git", "HEAD:refs/for/main/topic"]).unwrap_err();
        assert!(withheld(&e));
        assert!(git.inner.actions().is_empty(), "nothing reached git");
        let line = log.entries()[0].to_string();
        assert_eq!(
            line,
            "git -C /work/r push 'https://bob:<redacted>@h/o/r.git' HEAD:refs/for/main/topic"
        );
        assert!(withheld(&git.config_set_local("gea.repo", "o/r").unwrap_err()));
    }
}
