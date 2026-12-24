//! The output system.
//!
//! ```text
//! Value ─> project (--json: keep requested top-level keys) ─> jq (jaq) ─> render
//!                                                                         ├─ --template
//!                                                                         ├─ JSON (pretty on TTY, compact piped)
//!                                                                         └─ Table / TSV
//! ```
//!
//! **Order matters, and it matches `gh`: projection happens before `--jq`.** So
//! `--json number,title --jq '.[].title'` filters first and then queries the *filtered*
//! document. Reversing them would make `--json` look like a no-op whenever `--jq` reshaped the
//! value, and a user's two flags would interact differently here than in `gh`.
//!
//! Module map:
//!
//! | module | responsibility |
//! | --- | --- |
//! | [`project`] | `--json` selection, projection, and field discovery |
//! | [`jq`] | the only place a `jaq` type is named |
//! | [`template`] | the hand-written Go-template subset |
//! | [`table`] | the one `Table`, shared by the human view and `tablerender` |
//! | [`tty`] | TTY / width / color / hyperlink detection |
//! | [`color`] | styling, and the ANSI-aware width primitives |
//! | [`pager`] | `GEA_PAGER` → `PAGER` → config |
//!
//! The **Table / TSV** branch is driven by the command layer rather than by [`Pipeline`]:
//! only the command knows which columns its resource has and what its `Showing N of M` banner
//! should say. It reaches the same [`table::Table`] type, so there is still one width
//! algorithm.

pub mod color;
pub mod csv;
pub mod jq;
pub mod pager;
pub mod project;
pub mod table;
pub mod template;
pub mod tty;

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use gitea_core::Error;
use gitea_core::error::usage;
use gitea_core::http::redact::Typed;
use serde_json::Value;

pub use color::{display_width, strip_ansi, truncate_visible};
pub use jq::Filter;
pub use project::{FieldKind, FieldSpec, Selection};
pub use table::Table;
pub use template::Template;
pub use tty::{Env, MapEnv, Term};

/// What a command produced.
///
/// Mirrors the runtime's response shapes: the spec declares `text/plain`, `text/html`,
/// `application/zip`, `application/octet-stream`, `application/gzip`, and `application/ld+json`
/// alongside JSON, plus 204-no-content endpoints.
pub enum Payload {
    Json(Value),
    /// `text/plain` and `text/html` responses (raw file contents, a rendered markdown blob).
    /// Written through verbatim: adding a trailing newline would corrupt a file fetched with
    /// `gea api repos/o/r/raw/README`.
    Text(String),
    /// A streamed non-JSON body: release assets, action artifacts, archives.
    ///
    /// A `Read` rather than an async stream so that rendering stays synchronous and testable.
    /// The command layer bridges the runtime's async `ByteStream` (with
    /// `tokio_util::io::SyncIoBridge`, or by buffering when the body is known to be small).
    Bytes {
        mime: String,
        body: Box<dyn Read + Send>,
    },
    /// A 204, or a command whose only output is its exit code.
    Empty,
}

impl std::fmt::Debug for Payload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(v) => f.debug_tuple("Json").field(v).finish(),
            Self::Text(t) => f.debug_tuple("Text").field(t).finish(),
            Self::Bytes { mime, .. } => {
                f.debug_struct("Bytes").field("mime", mime).finish_non_exhaustive()
            }
            Self::Empty => f.write_str("Empty"),
        }
    }
}

/// How a machine-readable document is written once `--json`'s field selection has been applied.
///
/// `--json` and `--csv` select fields from the same table and differ only here, which is why CSV
/// is an encoding of the one pipeline rather than a second output path: a command that supports
/// `--json` supports `--csv` without knowing it exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Encoding {
    #[default]
    Json,
    Csv,
}

/// Where a payload goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dest {
    Stdout,
    /// `--output <file>`.
    File(PathBuf),
}

impl Dest {
    /// The terminal what is written here is drawn for, by a command running on `console`:
    /// `console` itself for stdout, and a pipe for a file. A file is read by a program
    /// (`git apply`, `cut`, `jq`) as a pipe is, so it gets no colour, padding, banner or
    /// pretty-printing, whatever terminal wrote it. A path that is a terminal (`/dev/tty`, a
    /// `/dev/pts/N`) is one, though, and is drawn for, and filtered, as a terminal.
    pub fn drawn_for(&self, console: &Term) -> Term {
        match self {
            Self::Stdout => *console,
            // The dry-run report owns this file's text, which goes where stdout's would
            // (stderr): drawn for that stream, the console.
            Self::File(path) if crate::session::report_owns_output(path) => *console,
            Self::File(path) if tty::path_is_terminal(path) => Term { tty: true, ..*console },
            Self::File(_) => Term::piped(),
        }
    }
}

/// Whether what is written to `dest` really reaches a terminal: the stream stdout's text goes
/// to in this run ([`Stream::current`]), stderr for an `--output` the dry-run report owns, or
/// otherwise the file `--output` names. Ignores `GEA_FORCE_TTY`: it decides where a secret may
/// go, not how to draw.
pub fn reaches_a_terminal(dest: &Dest) -> bool {
    reaches(
        dest,
        crate::session::report_owns_output,
        tty::stream_is_terminal,
        tty::path_is_terminal,
    )
}

/// [`reaches_a_terminal`] with its three questions passed in.
fn reaches(
    dest: &Dest,
    report_owns: impl Fn(&Path) -> bool,
    stream_is_terminal: impl Fn(Stream) -> bool,
    path_is_terminal: impl Fn(&Path) -> bool,
) -> bool {
    match landing(dest, report_owns) {
        Landing::Stream(stream) => stream_is_terminal(stream),
        Landing::Path(path) => path_is_terminal(path),
    }
}

/// Whether what is written to `dest` lands in a regular file (`> out.txt`, or `--output`
/// naming one), by where [`open_dest_as`] routes it: an `--output` the dry-run report owns is
/// judged by stderr, where its text goes, not by the path.
pub fn lands_in_a_file(dest: &Dest) -> bool {
    match landing(dest, crate::session::report_owns_output) {
        Landing::Stream(stream) => tty::stream_is_a_file(stream),
        Landing::Path(path) => std::fs::metadata(path).is_ok_and(|m| m.is_file()),
    }
}

/// Where what is written to `dest` really lands.
#[derive(Debug, PartialEq, Eq)]
enum Landing<'a> {
    /// One of the process's own streams.
    Stream(Stream),
    /// `--output`'s file.
    Path(&'a Path),
}

/// Where [`open_dest_as`] routes `dest`: stdout's stream in this run ([`Stream::current`]),
/// stderr for an `--output` the dry-run report owns (`report_owns`), or the file itself. The
/// one routing every "is it a terminal" and "is it a file" question asks.
fn landing(dest: &Dest, report_owns: impl Fn(&Path) -> bool) -> Landing<'_> {
    match dest {
        Dest::Stdout => Landing::Stream(Stream::current()),
        Dest::File(path) if report_owns(path) => Landing::Stream(Stream::Stderr),
        Dest::File(path) => Landing::Path(path),
    }
}

/// The `--json` / `--jq` / `--template` transform chain.
///
/// Borrows its filter and template so one `Pipeline` can be reused across every page of a
/// `--paginate` run without recompiling either.
#[derive(Debug, Default, Clone, Copy)]
pub struct Pipeline<'a> {
    pub fields: Option<&'a [String]>,
    pub encoding: Encoding,
    pub jq: Option<&'a Filter>,
    pub template: Option<&'a Template>,
}

impl<'a> Pipeline<'a> {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn fields(mut self, fields: Option<&'a [String]>) -> Self {
        self.fields = fields;
        self
    }

    #[must_use]
    pub fn encoding(mut self, encoding: Encoding) -> Self {
        self.encoding = encoding;
        self
    }

    #[must_use]
    pub fn jq(mut self, filter: Option<&'a Filter>) -> Self {
        self.jq = filter;
        self
    }

    #[must_use]
    pub fn template(mut self, template: Option<&'a Template>) -> Self {
        self.template = template;
        self
    }

    /// True when the pipeline asks for machine-readable output, which is how the command layer
    /// decides to skip its human table (and its `Showing N of M` banner).
    pub fn is_explicit(&self) -> bool {
        self.fields.is_some() || self.jq.is_some() || self.template.is_some()
    }

    /// Project, then run `--jq`. Returns every result the filter produced.
    ///
    /// Without `--jq` this is a single-element vector, so callers do not need two code paths.
    pub fn transform(&self, value: Value) -> Result<Vec<Value>, Error> {
        let projected = match self.fields {
            Some(fields) => project::project(value, fields)?,
            None => value,
        };
        match self.jq {
            Some(filter) => filter.run(&projected),
            None => Ok(vec![projected]),
        }
    }

    /// Transform and render one JSON document.
    pub fn render(&self, value: Value, term: &Term, out: &mut impl Write) -> Result<(), Error> {
        self.write(value, term, Shape::Document, out)
    }

    /// Transform and render one record of an open-ended stream: like [`Pipeline::render`], but
    /// JSON is always one compact line (NDJSON, so `while read -r line` works on a terminal too),
    /// and CSV writes its header only when `header` says so.
    pub fn render_record(
        &self,
        value: Value,
        term: &Term,
        header: csv::Header,
        out: &mut impl Write,
    ) -> Result<(), Error> {
        self.write(value, term, Shape::Record(header), out)
    }

    fn write(
        &self,
        value: Value,
        term: &Term,
        shape: Shape,
        out: &mut impl Write,
    ) -> Result<(), Error> {
        let results = self.transform(value)?;
        if let Some(template) = self.template {
            for value in &results {
                // A template's own text is typed, and nothing else masks what stdout says.
                let text = without_typed(template.render(value, term)?);
                out.write_all(text.as_bytes())?;
                // A record is a line: a template that did not end its own gets one, or the next
                // record would run on from it. One that printed nothing for this record (an
                // `if` that did not hold) prints no empty line either.
                if matches!(shape, Shape::Record(_)) && !text.is_empty() && !text.ends_with('\n') {
                    out.write_all(b"\n")?;
                }
            }
            return Ok(());
        }
        if self.jq.is_some() {
            // jq's own output rules: strings raw, everything else compact JSON, one per line.
            // A filter's string literal is typed, as a template's text is: each string of what
            // it answers is masked, so JSON stays JSON.
            let mut results = results;
            results.iter_mut().for_each(without_typed_value);
            jq::write_results(&results, out)?;
            return Ok(());
        }
        if let (Encoding::Csv, Some(fields)) = (self.encoding, self.fields) {
            let header = match shape {
                Shape::Document => csv::Header::Write,
                Shape::Record(header) => header,
            };
            for value in &results {
                csv::write_rows(value, fields, header, out)?;
            }
            return Ok(());
        }
        for value in &results {
            match shape {
                Shape::Document => write_json(value, term, out)?,
                Shape::Record(_) => {
                    serde_json::to_writer(&mut *out, value).map_err(io::Error::other)?;
                    out.write_all(b"\n")?;
                }
            }
        }
        Ok(())
    }
}

/// What [`Pipeline`] is writing: a whole document, or one record of a stream.
#[derive(Debug, Clone, Copy)]
enum Shape {
    Document,
    Record(csv::Header),
}

/// Serialize a JSON document: **pretty on a TTY, compact when piped.**
///
/// A human reading a 40-field pull request needs the indentation; a program reading it wants
/// one line per document so `while read -r line` works, and pretty-printing costs bytes for no
/// benefit. `gh` makes the same split, and scripts rely on it.
pub fn write_json(value: &Value, term: &Term, out: &mut impl Write) -> io::Result<()> {
    if term.tty {
        serde_json::to_writer_pretty(&mut *out, value).map_err(io::Error::other)?;
    } else {
        serde_json::to_writer(&mut *out, value).map_err(io::Error::other)?;
    }
    out.write_all(b"\n")
}

/// Mime types that are safe to print to a terminal.
///
/// Everything else is treated as binary. The allowlist direction matters: a mime type we have
/// never seen should default to "do not dump this to the user's terminal", because the cost of
/// being wrong is a wedged terminal, not a missing byte.
fn is_text_mime(mime: &str) -> bool {
    let m = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    m.starts_with("text/")
        || m.ends_with("+json")
        || m.ends_with("+xml")
        || matches!(
            m.as_str(),
            "application/json" | "application/ld+json" | "application/xml" | "application/x-yaml"
        )
}

/// Refuse to write binary data to a terminal.
///
/// This is `curl`'s guard, and it exists because a few kilobytes of a zip file interpreted as
/// terminal input will change the character set, disable line wrapping, or leave the terminal
/// in a state that needs `reset`. The remedy is named in the message, because "binary output
/// can mess up your terminal" without a next step is just an obstacle.
pub fn guard_binary(mime: &str, term: &Term, dest: &Dest, force: bool) -> Result<(), Error> {
    if force || matches!(dest, Dest::File(_)) || !term.tty || is_text_mime(mime) {
        return Ok(());
    }
    Err(usage(format!(
        "refusing to write {mime} to the terminal; it would likely corrupt your session.\n\
         redirect it with `--output FILE`, pipe it somewhere, or pass --force to override"
    )))
}

/// Stream a `Bytes` payload to its destination, returning the byte count.
///
/// Streamed rather than buffered so a 2 GB release asset never lands in RAM.
pub fn write_bytes(
    mime: &str,
    body: &mut dyn Read,
    dest: &Dest,
    term: &Term,
    force: bool,
) -> Result<u64, Error> {
    guard_binary(mime, term, dest, force)?;
    match dest {
        Dest::File(path) => {
            let mut file = create_file(path)?;
            let n = io::copy(body, &mut file)?;
            file.flush()?;
            Ok(n)
        }
        Dest::Stdout => {
            let mut out = stdout();
            let n = io::copy(body, &mut out)?;
            out.flush()?;
            Ok(n)
        }
    }
}

/// The `--output <file>` destination for a text or JSON payload.
pub fn open_dest(dest: &Dest) -> io::Result<Box<dyn Write>> {
    open_dest_as(dest, Secrecy::Plain)
}

/// Whether what is written to a file is a credential.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Secrecy {
    /// Ordinary output: the file is created with the umask's permissions.
    #[default]
    Plain,
    /// A token, a session or another credential: a regular file is made readable by its owner
    /// alone (mode 0600 on Unix), new or existing, and emptied only by the first write, so it
    /// survives a command that fails first; one owned by someone else is refused. See
    /// `secret_dest` for pipes, terminals and the shell's own descriptors.
    ///
    /// The limit: an existing file is narrowed in place, so a process that opened it while it
    /// was still readable keeps its descriptor and can read what is written. Rename would close
    /// that, at the cost of the cases in-place writing gets right (a symlink kept, a file in a
    /// directory you cannot write, the shell's own redirection), so the advice instead is to
    /// write a credential to a new path when an existing reader matters (docs/output.md).
    Secret,
}

/// [`open_dest`] for output that may be a credential.
pub fn open_dest_as(dest: &Dest, secrecy: Secrecy) -> io::Result<Box<dyn Write>> {
    match dest {
        Dest::Stdout => Ok(stdout()),
        // `--output` under a JSON dry-run report is the report's: the command's own output goes
        // to stderr, as it does from stdout (see `crate::session::report_owns_stdout`).
        Dest::File(path) if crate::session::report_owns_output(path) => Ok(redirected_stdout()),
        Dest::File(path) => match secrecy {
            Secrecy::Plain => Ok(Box::new(create_file(path)?)),
            Secrecy::Secret => secret_dest(path),
        },
    }
}

/// Standard output, as a command's primary output reaches it: the one way anything a command
/// prints gets to stdout (a source scan in this module's tests keeps it that way).
///
/// A dry run of a write with `--json` or `--jq` promises that stdout carries the JSON report and
/// nothing else, so `gea … --dry-run --json | jq` always parses (see
/// [`crate::session::report_owns_stdout`]). The report is written by `crate::exit` after the
/// command, to [`process_stdout`]; whatever the command prints on the way here (a table, a "nothing
/// to do" line) goes to stderr instead, where a person still sees it.
///
/// Under test, a thread that installed a `capture::Buffer` gets that instead, which is how a
/// whole command run in-process has what it printed asserted on.
pub fn stdout() -> Box<dyn Write> {
    #[cfg(test)]
    if let Some(buf) = capture::installed() {
        return Box::new(buf);
    }
    match Stream::current() {
        Stream::Stdout => Box::new(io::stdout()),
        Stream::Stderr => redirected_stdout(),
    }
}

/// The process stream a command's output reaches through [`stdout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// The process's stdout: the usual case.
    Stdout,
    /// stderr, because the dry run's JSON report owns stdout.
    Stderr,
}

impl Stream {
    /// Where [`stdout`] writes in this invocation.
    pub fn current() -> Self {
        if crate::session::report_owns_stdout() { Self::Stderr } else { Self::Stdout }
    }
}

static TYPED: std::sync::OnceLock<Typed> = std::sync::OnceLock::new();

/// From now on, mask the credentials in `values` (the command line, and the addresses in the
/// environment) in everything this process writes to standard error, in every spelling a message
/// gives them. Each message masks what it quotes; this has what no message can tell, the value as
/// it was typed. The first call wins.
///
/// # Errors
///
/// [`MaskingUnavailable`] when what was typed could not be made ready to look for: gea then
/// refuses to run, as it could not keep a password out of what it prints. Nothing is hidden.
pub fn hide_typed<S: AsRef<str>>(
    values: impl IntoIterator<Item = S>,
) -> Result<(), MaskingUnavailable> {
    install(Typed::of(values))
}

fn install(typed: Typed) -> Result<(), MaskingUnavailable> {
    if typed.is_broken() {
        return Err(MaskingUnavailable);
    }
    if !typed.is_empty() {
        let _ = TYPED.set(typed);
    }
    Ok(())
}

/// What was typed could not be made ready to look for in what gea prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaskingUnavailable;

impl std::fmt::Display for MaskingUnavailable {
    /// Names no value: the one thing it is about is what it cannot keep out of a message.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "error: gea could not prepare to mask the passwords on its command line and in its \
             environment, so it ran nothing; take the credentials out of the addresses typed, \
             and give them with --token or a saved login",
        )
    }
}

/// `text` without the whole credentials [`hide_typed`] was given, and not without a piece of
/// one: for standard output, where `doctor` quotes a refusal and a template or a jq filter its own
/// text, and where a word is the output a program asked for, not a password.
pub fn without_typed(text: String) -> String {
    with_typed(|typed| match typed.filter(|typed| typed.masks_whole()) {
        Some(typed) => typed.masked_whole(&text).into_owned(),
        None => text,
    })
}

/// What [`hide_typed`] was given, or on a test's thread what it set (`TYPED_IN_TEST`).
fn with_typed<R>(f: impl FnOnce(Option<&Typed>) -> R) -> R {
    #[cfg(test)]
    {
        TYPED_IN_TEST.with(|t| match t.borrow().as_ref() {
            Some(typed) => f(Some(typed)),
            None => f(TYPED.get()),
        })
    }
    #[cfg(not(test))]
    f(TYPED.get())
}

/// [`without_typed`] for a JSON document: each string in it, key or value, so the document stays
/// one.
pub fn without_typed_value(value: &mut Value) {
    with_typed(|typed| {
        if let Some(typed) = typed.filter(|typed| typed.masks_whole()) {
            typed_value(typed, value);
        }
    });
}

fn typed_value(typed: &Typed, value: &mut Value) {
    match value {
        Value::String(s) => {
            if let std::borrow::Cow::Owned(masked) = typed.masked_whole(s) {
                *s = masked;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| typed_value(typed, item)),
        Value::Object(map) => {
            map.values_mut().for_each(|item| typed_value(typed, item));
            typed_keys(typed, map);
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// The keys of `map` masked, in their order. A mask that another key already is, or that an
/// earlier key was masked to, is numbered (`<redacted>#2`): no entry is lost, and no key that is
/// a credential is left as it is. Nothing is rebuilt when no key changes.
fn typed_keys(typed: &Typed, map: &mut serde_json::Map<String, Value>) {
    let renamed: Vec<(String, String)> = map
        .keys()
        .filter_map(|key| match typed.masked_whole(key) {
            std::borrow::Cow::Owned(masked) => Some((key.clone(), masked)),
            std::borrow::Cow::Borrowed(_) => None,
        })
        .collect();
    if renamed.is_empty() {
        return;
    }
    let mut taken: std::collections::BTreeSet<String> =
        map.keys().filter(|key| !renamed.iter().any(|(from, _)| from == *key)).cloned().collect();
    let mut names = std::collections::BTreeMap::new();
    for (from, to) in renamed {
        let mut name = to.clone();
        let mut n = 2;
        while taken.contains(&name) {
            name = format!("{to}#{n}");
            n += 1;
        }
        taken.insert(name.clone());
        names.insert(from, name);
    }
    *map = std::mem::take(map)
        .into_iter()
        .map(|(key, item)| match names.remove(&key) {
            Some(name) => (name, item),
            None => (key, item),
        })
        .collect();
}

/// `text` as [`stderr`] would say it, pieces of a password included: for what is drawn on the
/// terminal past it, a prompt's question and help.
pub fn as_stderr_says(text: &str) -> String {
    with_typed(|typed| match typed {
        Some(typed) => typed.masked(text).into_owned(),
        None => text.to_owned(),
    })
}

#[cfg(test)]
thread_local! {
    /// What the masking of stdout and of prompts masks on this test's thread, in place of
    /// [`hide_typed`]'s, which a test cannot set for itself alone.
    pub static TYPED_IN_TEST: std::cell::RefCell<Option<Typed>> = const { std::cell::RefCell::new(None) };
}

/// Standard error: the one way anything reaches it (a source scan, `tests/source_stderr.rs`,
/// keeps it that way), with what was typed masked ([`hide_typed`]).
///
/// The whole message is held until the writer is flushed or dropped, and then passed on in one
/// write, so a block of lines is never interleaved with another thread's ([`Masking::message`]);
/// past 1 MiB it is passed on in parts. So nothing reaches the terminal before that: a caller
/// that waits on something after writing (a prompt, a browser, a server) flushes or drops the
/// writer first, as every caller does.
pub fn stderr() -> Box<dyn Write> {
    Box::new(Masking::message(TYPED.get(), Box::new(raw_stderr())))
}

/// Where a command's own output goes when it is moved to standard error (a dry run's JSON report
/// owns stdout, or `--output` names the report's file): masked as everything on stderr is, pieces
/// of a password included, streamed by lines rather than held, and a binary one passed through as
/// it is ([`Masking::output`]).
pub fn redirected_stdout() -> Box<dyn Write> {
    match TYPED.get() {
        Some(typed) => Box::new(Masking::output(typed, Box::new(raw_stderr()))),
        None => Box::new(raw_stderr()),
    }
}

/// The process's standard error, as nothing masks it: for [`stderr`] alone.
fn raw_stderr() -> io::Stderr {
    io::stderr()
}

/// [`stderr`] for text styled with ANSI escapes, which are dropped where stderr is no terminal
/// that shows them, as anstream decides for the process's stderr.
///
/// On Windows colours are written only when `main` put stderr's console in its VT mode
/// ([`stderr_shows_escapes`]): the writer is no console of its own, so anstream cannot translate
/// the escapes for one, and passes them on.
pub fn styled_stderr() -> anstream::AutoStream<Box<dyn Write>> {
    let choice = anstream::AutoStream::choice(&io::stderr());
    #[cfg(windows)]
    let choice =
        console_choice(choice, STDERR_SHOWS_ESCAPES.load(std::sync::atomic::Ordering::Relaxed));
    anstream::AutoStream::new(stderr(), choice)
}

/// The colours to write to a Windows console that shows ANSI escapes or not (`vt`): what
/// anstream chose, but no colours for its terminal when the console cannot show them. Colours
/// asked for whatever the terminal (`CLICOLOR_FORCE`, `AlwaysAnsi`) are written as asked.
#[cfg_attr(not(windows), allow(dead_code))]
fn console_choice(choice: anstream::ColorChoice, vt: bool) -> anstream::ColorChoice {
    match choice {
        anstream::ColorChoice::Always if !vt => anstream::ColorChoice::Never,
        choice => choice,
    }
}

/// Whether the console stderr writes to shows ANSI escapes: on Windows, whether `main` could put
/// that console (stderr's own handle, whatever stdout is) in its VT mode
/// ([`stderr_shows_escapes`]). Elsewhere a terminal always does.
#[cfg(windows)]
static STDERR_SHOWS_ESCAPES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Record whether stderr's console shows ANSI escapes, for [`styled_stderr`]: `main` says so
/// once it has asked the console for its VT mode.
pub fn stderr_shows_escapes(shows: bool) {
    #[cfg(windows)]
    STDERR_SHOWS_ESCAPES.store(shows, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(windows))]
    let _ = shows;
}

/// The process's standard output for text styled with ANSI escapes (clap's `--help`), dropped
/// where stdout shows none, as anstream decides.
pub fn styled_process_stdout() -> anstream::AutoStream<io::StdoutLock<'static>> {
    anstream::AutoStream::new(process_stdout(), anstream::AutoStream::choice(&io::stdout()))
}

/// Whether [`stderr`] masks anything, and so has to be handed all of what is said.
pub fn hides_typed() -> bool {
    TYPED.get().is_some()
}

/// Write a panic through [`stderr`] as the standard hook would, so a password typed on the
/// command line is masked in it too: installed by `main` once [`hide_typed`] has something to
/// hide.
pub fn report_panic(info: &std::panic::PanicHookInfo<'_>) {
    static NOTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let thread = std::thread::current();
    // Read as the standard hook reads it: an empty value is set, and asks for the short form.
    let value = std::env::var_os("RUST_BACKTRACE");
    let style = Backtraces::from_env(value.as_ref().map(|v| v.to_string_lossy()).as_deref());
    let backtrace = match style {
        Backtraces::Off => None,
        Backtraces::Short | Backtraces::Full => Some(std::backtrace::Backtrace::force_capture()),
    };
    let first = !NOTED.swap(true, std::sync::atomic::Ordering::Relaxed);
    let message = panic_text(
        thread.name(),
        info.location(),
        info.payload(),
        style,
        backtrace.as_ref(),
        first,
    );
    let _ = stderr().write_all(message.as_bytes());
}

/// How much of a backtrace a panic prints, as the standard hook reads `RUST_BACKTRACE`: unset or
/// `0` none, `full` all of it, anything else the short form. (`RUST_LIB_BACKTRACE` is
/// `Backtrace::capture`'s, which the standard hook does not read.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backtraces {
    Off,
    Short,
    Full,
}

impl Backtraces {
    fn from_env(value: Option<&str>) -> Self {
        match value {
            None | Some("0") => Self::Off,
            Some("full") => Self::Full,
            Some(_) => Self::Short,
        }
    }
}

/// What the standard panic hook says: the thread, where, the message, and the backtrace in the
/// style asked for, or, on the first panic only, the note saying how to ask for one.
fn panic_text(
    thread: Option<&str>,
    location: Option<&std::panic::Location<'_>>,
    payload: &(dyn std::any::Any + Send),
    style: Backtraces,
    backtrace: Option<&std::backtrace::Backtrace>,
    first: bool,
) -> String {
    let said = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("Box<dyn Any>");
    let at = location.map_or_else(String::new, |l| format!(" at {l}"));
    let mut text = format!("\nthread '{}' panicked{at}:\n{said}\n", thread.unwrap_or("<unnamed>"));
    match (style, backtrace) {
        (Backtraces::Full, Some(backtrace)) => text.push_str(&format!("{backtrace:#}\n")),
        (Backtraces::Short, Some(backtrace)) => {
            text.push_str(&format!("{backtrace}\n"));
            text.push_str(
                "note: Some details are omitted, run with `RUST_BACKTRACE=full` for a verbose \
                 backtrace.\n",
            );
        }
        _ if first => text.push_str(
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
        ),
        _ => {}
    }
    text
}

/// What [`stderr`] and [`redirected_stdout`] hand their writes to: it holds them and passes them
/// on to `to` without the credentials of `typed`.
///
/// - A message ([`Masking::message`]) is held until it is flushed or dropped and passed on in
///   one write, so a block of lines is never interleaved with another thread's, masked as
///   standard error masks it, pieces of a password included.
/// - A command's output moved to stderr ([`Masking::output`]) is passed on a line at a time,
///   masked as stderr masks; output with a NUL byte in it is binary, and from its first NUL on
///   passed through unchanged, what came before it masked first.
///
/// Past `hold` bytes held, either passes on all it can without cutting a credential or a piece
/// of one in two: it keeps back as much as the longest needle less one, and
/// cuts before any match that would straddle the cut ([`Typed::cut`]). Nothing is held whole.
struct Masking<'a> {
    typed: Option<&'a Typed>,
    /// Masked as standard error masks, or as standard output does.
    stderr: bool,
    /// Passes whole lines on as they come.
    lines: bool,
    hold: usize,
    held: Vec<u8>,
    binary: bool,
    to: Box<dyn Write>,
}

impl<'a> Masking<'a> {
    /// What a message may hold before it is passed on in parts.
    const MESSAGE_HOLD: usize = 1 << 20;
    /// What a command's output may hold in one line before it is passed on in parts.
    const OUTPUT_HOLD: usize = 64 * 1024;

    fn message(typed: Option<&'a Typed>, to: Box<dyn Write>) -> Self {
        Self {
            typed,
            stderr: true,
            lines: false,
            hold: Self::MESSAGE_HOLD,
            held: Vec::new(),
            binary: false,
            to,
        }
    }

    fn output(typed: &'a Typed, to: Box<dyn Write>) -> Self {
        Self {
            typed: Some(typed),
            // It is on stderr, and masked as everything there is.
            stderr: true,
            lines: true,
            hold: Self::OUTPUT_HOLD,
            held: Vec::new(),
            binary: false,
            to,
        }
    }

    #[cfg(test)]
    fn holding(mut self, hold: usize) -> Self {
        self.hold = hold;
        self
    }

    /// The first `upto` bytes held, masked as bytes: what is not UTF-8 passes unchanged.
    fn pass(&mut self, upto: usize) -> io::Result<()> {
        if upto == 0 {
            return Ok(());
        }
        let result = match self.typed {
            Some(typed) => self.to.write_all(&typed.masked_in(&self.held[..upto], self.stderr)),
            None => self.to.write_all(&self.held[..upto]),
        };
        self.held.drain(..upto);
        result
    }

    /// All that may be passed on of what is held without cutting a match in two.
    fn pass_safely(&mut self) -> io::Result<()> {
        let cut = match self.typed {
            Some(typed) => {
                let keep = typed.longest(self.stderr).saturating_sub(1);
                typed.cut(&self.held, self.held.len().saturating_sub(keep), self.stderr)
            }
            None => self.held.len(),
        };
        self.pass(cut)
    }
}

impl Write for Masking<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.binary {
            self.to.write_all(buf)?;
            return Ok(buf.len());
        }
        if self.lines
            && let Some(nul) = buf.iter().position(|&b| b == 0)
        {
            // Binary from its first NUL on: what was held, and what came before the NUL, is
            // text, and masked first.
            self.held.extend_from_slice(&buf[..nul]);
            self.pass(self.held.len())?;
            self.binary = true;
            self.to.write_all(&buf[nul..])?;
            return Ok(buf.len());
        }
        let before = self.held.len();
        self.held.extend_from_slice(buf);
        if self.lines
            && let Some(last) = buf.iter().rposition(|&b| b == b'\n')
        {
            let line_end = before + last + 1;
            let cut = match self.typed {
                // A credential may hold a newline: keep back what could be the start of one,
                // and cut before any that would straddle the end of the lines.
                Some(typed) if typed.spans_lines(self.stderr) => {
                    let keep = typed.longest(self.stderr).saturating_sub(1);
                    let upto = line_end.min(self.held.len().saturating_sub(keep));
                    typed.cut(&self.held, upto, self.stderr)
                }
                Some(typed) => typed.cut(&self.held, line_end, self.stderr),
                None => line_end,
            };
            self.pass(cut)?;
        }
        if self.held.len() > self.hold {
            self.pass_safely()?;
        }
        Ok(buf.len())
    }

    /// A message is passed on whole. A command's output only as far as no credential is cut:
    /// what could be the start of one is kept back until the next write, or the end.
    fn flush(&mut self) -> io::Result<()> {
        match self.lines {
            true => self.pass_safely()?,
            false => self.pass(self.held.len())?,
        }
        self.to.flush()
    }
}

impl Drop for Masking<'_> {
    /// Everything held is passed on at the end.
    fn drop(&mut self) {
        let _ = self.pass(self.held.len());
        let _ = self.to.flush();
    }
}

/// The process's own standard output, bypassing [`stdout`]: for the dry-run report, which comes
/// after the command and owns stdout in its JSON mode, and for the final flush in
/// [`crate::exit`]. A command's output never goes here directly.
pub fn process_stdout() -> io::StdoutLock<'static> {
    io::stdout().lock()
}

/// A shared byte buffer standing in for standard output, so tests can read what a command wrote.
#[cfg(test)]
pub mod capture {
    use std::cell::RefCell;
    use std::io::{self, Write};
    use std::rc::Rc;

    /// The bytes written so far. Clones share them.
    #[derive(Debug, Clone, Default)]
    pub struct Buffer(Rc<RefCell<Vec<u8>>>);

    impl Buffer {
        /// What was written, as text.
        pub fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.borrow()).into_owned()
        }

        /// What was written, byte for byte: for output that is not text (a patch in Latin-1).
        pub fn bytes(&self) -> Vec<u8> {
            self.0.borrow().clone()
        }
    }

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    thread_local! {
        static STDOUT: RefCell<Option<Buffer>> = const { RefCell::new(None) };
    }

    /// Send this thread's [`super::stdout`] into a fresh buffer until [`release`].
    pub fn install() -> Buffer {
        let buf = Buffer::default();
        STDOUT.with(|s| *s.borrow_mut() = Some(buf.clone()));
        buf
    }

    /// Give this thread its real standard output back.
    pub fn release() {
        STDOUT.with(|s| *s.borrow_mut() = None);
    }

    pub(super) fn installed() -> Option<Buffer> {
        STDOUT.with(|s| s.borrow().clone())
    }
}

/// A destination file, created or truncated — every time, whatever was opened before. The
/// opening is noted for the session, which remembers it only if it is `--output`'s file (see
/// [`crate::session::note_opened`]).
///
/// Opened without waiting (a serial line with no carrier cannot hold the open), and judged by
/// what was opened rather than by a look at the path beforehand; the descriptor then waits
/// again for the writes. A FIFO with no reader yet is opened again, waiting for one, as a
/// shell redirect does (`gea issue list --output p & cat p`), and the descriptor that open
/// gives must still be a FIFO. Only a credential's FIFO fails at once when nobody reads it.
fn create_file(path: &Path) -> io::Result<std::fs::File> {
    create_file_settled(path, blocking)
}

/// [`create_file`], with the step that makes the descriptor wait again a parameter: the seam a
/// test fails it through. A failure there removes a file the open made.
fn create_file_settled(
    path: &Path,
    block: impl FnOnce(&std::fs::File) -> io::Result<()>,
) -> io::Result<std::fs::File> {
    // Whether this run made the file is what the open says: an exclusive create first, then
    // the file already there, then, for a dangling symlink, its target created through it.
    // Not truncated on open: an existing file is emptied only once its descriptor is settled,
    // so a failure before then leaves what it held.
    let fresh = || {
        let mut options = opening();
        without_waiting(options.write(true).create_new(true));
        options
    };
    let (file, made) = match fresh().open(path) {
        Ok(file) => (file, Some(path.to_path_buf())),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let mut existing = opening();
            match without_waiting(existing.write(true)).open(path) {
                Ok(file) => (file, None),
                // A dangling symlink: its target is what this run makes, unless it appeared
                // meanwhile, when it is opened as it is.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    open_plain_target(&link_target(path)?)?
                }
                Err(e) if nobody_reads(&e, path) => {
                    let mut waiting = opening();
                    let file = waiting.write(true).open(path)?;
                    if !is_fifo(&file)? {
                        return Err(io::Error::other(format!(
                            "{} changed from a FIFO to something else while it was opened",
                            path.display()
                        )));
                    }
                    crate::session::note_opened(path);
                    return Ok(file);
                }
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    let (file, _) = settled((file, made), block)?;
    if file.metadata()?.is_file() {
        file.set_len(0)?;
    }
    crate::session::note_opened(path);
    Ok(file)
}

/// A dangling link's `target` for plain output: created exclusively, and recorded as made;
/// or, if it appeared since the link was found dangling, opened as it is and not counted as
/// made. (A credential's open refuses instead: [`create_through`].)
fn open_plain_target(target: &Path) -> io::Result<(std::fs::File, Option<PathBuf>)> {
    let mut options = opening();
    without_waiting(options.write(true).create_new(true));
    match options.open(target) {
        Ok(file) => Ok((file, Some(target.to_path_buf()))),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let mut existing = opening();
            Ok((without_waiting(existing.write(true)).open(target)?, None))
        }
        Err(e) => Err(e),
    }
}

/// Whether `file`'s descriptor is a FIFO.
fn is_fifo(file: &std::fs::File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        Ok(file.metadata()?.file_type().is_fifo())
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(false)
    }
}

/// The error for a FIFO at `path` that nobody is reading.
fn no_reader(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        format!("{} is a FIFO nobody is reading; start its reader first", path.display()),
    )
}

/// Where a [`Secrecy::Secret`] goes. Opened before anything is asked of the server, and
/// judged by what was opened (the descriptor, not the path, so a symlink is followed as any
/// program follows it and nothing can be swapped in between):
///
/// - a descriptor the shell already opened (`/dev/stdout`, `/dev/fd/N`, `/proc/self/fd/N`,
///   which is what `>(cmd)` passes): written to as the shell opened it, appended to, never
///   emptied or narrowed, since the shell owns that file (`--output /dev/stdout >> log`);
/// - anything else is opened for writing, created 0600 if it is new, never truncated on open:
///   - not a regular file (`/dev/null`, a terminal, a pipe): written to directly;
///   - a regular file this user owns: narrowed to 0600 now, and emptied only by the first real
///     write, after the server answered, so a refused request leaves the old credential;
///   - a regular file someone else owns: refused, since it cannot be made private.
fn secret_dest(path: &Path) -> io::Result<Box<dyn Write>> {
    let out: Box<dyn Write> = if inherited(path) {
        Box::new(opening().append(true).open(path)?)
    } else {
        // Whether this opening made the file: one it made and never wrote is removed again,
        // and so is one an error below leaves behind.
        let (file, made) = open_secret_file(path)?;
        let gone = made.clone();
        removing_on_error(gone.as_deref(), move || -> io::Result<Box<dyn Write>> {
            let meta = file.metadata()?;
            let kind = Kind::of(&meta);
            let origin = if made.is_some() { Origin::Made } else { Origin::Found };
            match verdict(kind, origin, owner(&meta), effective_uid(), || narrow(&file)) {
                Verdict::Write => {}
                Verdict::WriteAndWarn(e) => {
                    let _ = writeln!(
                        stderr(),
                        "warning: {} could not be made readable by you alone ({e}); its \
                         filesystem may not keep Unix permissions. Writing the credential anyway.",
                        table::defang_line(&path.display().to_string())
                    );
                }
                Verdict::Refuse => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "refusing to write a credential to {}: it belongs to someone else. \
                             Choose a file of your own.",
                            path.display()
                        ),
                    ));
                }
            }
            if kind != Kind::Regular {
                return Ok(Box::new(file));
            }
            Ok(Box::new(InPlace { file, emptied: false, made }))
        })?
    };
    crate::session::note_opened(path);
    Ok(out)
}

/// What kind of file a credential is bound for, as far as who may own it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A regular file: held to its owner, and narrowed to them.
    Regular,
    /// A character device (a terminal, `/dev/null`): the system's or the user's own to write
    /// to, never another user's terminal.
    Device,
    /// Anything else that opens (a FIFO): held to its owner, written as it is.
    Other,
}

impl Kind {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if meta.file_type().is_char_device() {
                return Self::Device;
            }
        }
        if meta.is_file() { Self::Regular } else { Self::Other }
    }
}

/// Whether the file a credential is bound for was made by this run's open or was there before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Made,
    Found,
}

/// What becomes of a file a credential is bound for.
#[derive(Debug)]
enum Verdict {
    /// Written (a regular file now readable by its owner alone).
    Write,
    /// The user's regular file, but its mode could not be narrowed (a filesystem without Unix
    /// modes).
    WriteAndWarn(io::Error),
    /// Someone else's: never written, whatever `chmod` would do.
    Refuse,
}

/// The verdict on a file of `kind` owned by `file_uid` for a process whose effective uid is
/// `euid`. Every kind but a device that was there before (`origin`) is held to its owner, read
/// from the owner rather than from whether `narrow` works; `narrow` runs only on the user's own
/// regular file, or one this run made.
fn verdict(
    kind: Kind,
    origin: Origin,
    file_uid: u32,
    euid: u32,
    narrow: impl FnOnce() -> io::Result<()>,
) -> Verdict {
    // A character device the system owns (`/dev/null`, `/dev/tty`) or the user's own terminal;
    // never another user's (`/dev/pts/N` belongs to whoever is logged in on it).
    if kind == Kind::Device {
        return if file_uid == euid || file_uid == 0 { Verdict::Write } else { Verdict::Refuse };
    }
    // A file this run made is the user's, whatever owner the filesystem reports for it (CIFS,
    // vfat with `uid=`, NFS with root squash report another).
    if origin == Origin::Found && file_uid != euid {
        return Verdict::Refuse;
    }
    if kind != Kind::Regular {
        return Verdict::Write;
    }
    match narrow() {
        Ok(()) => Verdict::Write,
        Err(e) => Verdict::WriteAndWarn(e),
    }
}

/// `f`'s result, with the file at `made` (one this run created) removed when it fails.
fn removing_on_error<T>(made: Option<&Path>, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let result = f();
    if result.is_err()
        && let Some(path) = made
    {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// The uid that owns `meta`'s file.
#[cfg(unix)]
fn owner(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    meta.uid()
}

/// The process's effective uid: the one its files are owned by.
#[cfg(unix)]
fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Elsewhere there is no uid to compare, so every file counts as the user's.
#[cfg(not(unix))]
fn owner(_meta: &std::fs::Metadata) -> u32 {
    0
}

#[cfg(not(unix))]
fn effective_uid() -> u32 {
    0
}

/// Whether `path` names a descriptor this process inherited from the shell.
fn inherited(path: &Path) -> bool {
    path.starts_with("/dev/fd")
        || path.starts_with("/proc/self/fd")
        || ["/dev/stdout", "/dev/stderr"].iter().any(|p| path == Path::new(p))
}

/// `path` opened for writing, never truncated, and the file this open created, if it did: an
/// exclusive create first (only its owner can read the new file), then the file already there,
/// then, for a symlink to a file not there yet, its target created through it. The
/// answer is what the open did, not a look beforehand that another process could overtake.
///
/// Opened without waiting, so a FIFO nobody reads fails here rather than hanging the command
/// before it has asked the server for anything; the descriptor then blocks again, as a write
/// should.
fn open_secret_file(path: &Path) -> io::Result<(std::fs::File, Option<PathBuf>)> {
    let new = || {
        let mut options = opening();
        without_waiting(private(options.write(true)));
        options
    };
    let opened = match new().create_new(true).open(path) {
        Ok(file) => (file, Some(path.to_path_buf())),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            match without_waiting(opening().write(true)).open(path) {
                Ok(file) => (file, None),
                // A symlink to a file not there yet (a dotfiles link): the exclusive create does
                // not follow it, so its target is created, exclusively, by its own path.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let (file, target) = create_through(path)?;
                    (file, Some(target))
                }
                Err(e) if nobody_reads(&e, path) => return Err(no_reader(path)),
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    settled(opened, blocking)
}

/// `opened` once `block` has made its descriptor wait again, or the error, with the file this
/// run made removed: nothing it created is left behind by a failure after the open.
fn settled(
    opened: (std::fs::File, Option<PathBuf>),
    block: impl FnOnce(&std::fs::File) -> io::Result<()>,
) -> io::Result<(std::fs::File, Option<PathBuf>)> {
    if let Err(e) = block(&opened.0) {
        if let Some(made) = &opened.1 {
            let _ = std::fs::remove_file(made);
        }
        return Err(e);
    }
    Ok(opened)
}

/// The file a symlink at `link` names, created exclusively (0600, without waiting) by its
/// resolved path, and that path. A target that appeared since the link was found dangling is
/// not this run's, so it is an error rather than a file gea would remove as its own.
fn create_through(link: &Path) -> io::Result<(std::fs::File, PathBuf)> {
    let (target, mut options) = (link_target(link)?, opening());
    without_waiting(private(options.write(true).create_new(true)));
    Ok((options.open(&target)?, target))
}

/// The name a symlink at `link` (followed through a chain of links) names, under its real
/// directory: the path a file created through the link really has.
fn link_target(link: &Path) -> io::Result<PathBuf> {
    let mut target = link.to_path_buf();
    // Follow a chain of links (a dotfiles link to another), as the kernel would, to the name
    // that does not exist yet.
    for _ in 0..40 {
        match std::fs::read_link(&target) {
            Ok(next) => {
                // A relative target is relative to the directory the link really is in, so
                // `..` climbs from there, not from how the link's path is spelled.
                target = match target.parent() {
                    Some(dir) if next.is_relative() => real_dir(dir)?.join(next),
                    _ => next,
                }
            }
            Err(_) => break,
        }
    }
    // The name that does not exist yet, under its real directory: the path recorded as made
    // is the file that was created, however the links spelled it.
    if let (Some(dir), Some(name)) = (target.parent(), target.file_name()) {
        target = real_dir(dir)?.join(name);
    }
    Ok(target)
}

/// Where `dir` really is: canonicalized, the empty parent of a bare name (`token`) being the
/// working directory.
fn real_dir(dir: &Path) -> io::Result<PathBuf> {
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    std::fs::canonicalize(dir)
}

/// Options for opening an output file: with `O_NOCTTY`, so a terminal named by `--output`
/// (`/dev/pts/N`) never becomes the process's controlling terminal by being opened.
#[cfg(unix)]
fn opening() -> std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new(); // the one open: every other goes through here
    options.custom_flags(libc::O_NOCTTY);
    options
}

#[cfg(not(unix))]
fn opening() -> std::fs::OpenOptions {
    std::fs::OpenOptions::new() // the one open: every other goes through here
}

/// `options` (from [`opening`]) opening without waiting for a FIFO's reader. The custom flags
/// are replaced, not added to, so `O_NOCTTY` is set again with `O_NONBLOCK`.
#[cfg(unix)]
fn without_waiting(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
}

#[cfg(not(unix))]
fn without_waiting(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    options
}

/// Writes to `file` wait again, once it is open.
#[cfg(unix)]
fn blocking(file: &std::fs::File) -> io::Result<()> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    let flags = fcntl_getfl(file)?;
    fcntl_setfl(file, flags - OFlags::NONBLOCK)?;
    Ok(())
}

#[cfg(not(unix))]
fn blocking(_file: &std::fs::File) -> io::Result<()> {
    Ok(())
}

/// Whether `e` is a non-waiting open of a FIFO that has no reader: `ENXIO`, and `path` is a
/// FIFO. A socket or a device gives `ENXIO` too, and is not blamed on a reader.
fn nobody_reads(e: &io::Error, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        e.raw_os_error() == Some(libc::ENXIO)
            && std::fs::metadata(path).is_ok_and(|m| m.file_type().is_fifo())
    }
    #[cfg(not(unix))]
    {
        let _ = (e, path);
        false
    }
}

/// `options` creating a file only its owner can read.
#[cfg(unix)]
fn private(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600)
}

/// Elsewhere the file's permissions are its directory's: there is no mode bit to set.
#[cfg(not(unix))]
fn private(options: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    options
}

/// Make `file` readable by its owner alone. It fails on a filesystem without Unix modes.
#[cfg(unix)]
fn narrow(file: &std::fs::File) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn narrow(_file: &std::fs::File) -> io::Result<()> {
    Ok(())
}

/// A credential's regular file, emptied by its first real write and not before: a command that
/// fails before it prints leaves the old content, and a file this command made, then never
/// wrote, is removed when it is dropped, so a refused request leaves nothing behind.
struct InPlace {
    file: std::fs::File,
    emptied: bool,
    /// The path, when this command created the file: removed on drop unless written.
    made: Option<PathBuf>,
}

impl Drop for InPlace {
    fn drop(&mut self) {
        if let Some(path) = self.made.take().filter(|_| !self.emptied) {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Write for InPlace {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.emptied {
            self.file.set_len(0)?;
            self.emptied = true;
        }
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// `--output`'s file for the dry-run report, which comes after the command: appended to when the
/// command already wrote there, so neither overwrites the other, and created otherwise.
pub fn open_report_file(path: &Path) -> io::Result<std::fs::File> {
    if crate::session::output_written() {
        opening().create(true).append(true).open(path)
    } else {
        opening().write(true).create(true).truncate(true).open(path)
    }
}

/// Path helper for the common "did the user ask for a file?" check.
pub fn dest_for(output: Option<&Path>) -> Dest {
    match output {
        Some(p) => Dest::File(p.to_path_buf()),
        None => Dest::Stdout,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitea_core::error::ErrorKind;
    use serde_json::json;

    const FIELDS: &[FieldSpec] = &[
        FieldSpec { name: "number", kind: FieldKind::Int, doc: "index" },
        FieldSpec { name: "title", kind: FieldKind::Str, doc: "title" },
        FieldSpec { name: "state", kind: FieldKind::Str, doc: "state" },
    ];

    fn prs() -> Value {
        json!([
            {"number": 1, "title": "add a thing", "state": "open", "body": "long body"},
            {"number": 22, "title": "fix a thing", "state": "closed", "body": "another"}
        ])
    }

    fn render(p: &Pipeline, term: &Term) -> String {
        let mut buf = Vec::new();
        p.render(prs(), term, &mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    /// Bug this prevents: running `--jq` before projection. With the wrong order,
    /// `--json number --jq '.[0]'` would return the full object because the filter saw the
    /// unprojected document, and `gea` would disagree with `gh` on a flag combination users
    /// actually type.
    #[test]
    fn projection_happens_before_jq() {
        let filter = Filter::compile(".[0]").unwrap();
        let fields = vec!["number".to_string()];
        let p = Pipeline::new().fields(Some(&fields)).jq(Some(&filter));
        assert_eq!(render(&p, &Term::piped()), "{\"number\":1}\n");
    }

    /// Bug this prevents: pretty-printing into a pipe (or compacting on a terminal), either of
    /// which breaks a habit `gh` established.
    #[test]
    fn json_is_pretty_on_a_tty_and_compact_when_piped() {
        let fields = vec!["number".to_string(), "title".to_string()];
        let p = Pipeline::new().fields(Some(&fields));
        let piped = render(&p, &Term::piped());
        assert_eq!(piped.lines().count(), 1, "{piped}");
        let tty = render(&p, &Term::tty(80));
        assert!(tty.lines().count() > 1, "{tty}");
        // Same data, so the compact form must be recoverable from the pretty one.
        let a: Value = serde_json::from_str(&piped).unwrap();
        let b: Value = serde_json::from_str(&tty).unwrap();
        assert_eq!(a, b);
    }

    /// The full triad on one document, both output modes. This is the golden that would catch a
    /// stage being reordered, skipped, or double-applied.
    #[test]
    fn pipeline_goldens() {
        let filter = Filter::compile(".[] | .title").unwrap();
        let template = Template::parse("{{range .}}{{tablerow .number .state}}{{end}}").unwrap();
        let fields = vec!["number".to_string(), "state".to_string()];
        let mut report = String::new();
        for (label, p) in [
            ("bare", Pipeline::new()),
            ("--json", Pipeline::new().fields(Some(&fields))),
            ("--jq", Pipeline::new().jq(Some(&filter))),
            ("--template", Pipeline::new().template(Some(&template))),
            (
                "--json + --template",
                Pipeline::new().fields(Some(&fields)).template(Some(&template)),
            ),
        ] {
            report.push_str(&format!("== {label} / tty\n{}", render(&p, &Term::tty(80))));
            report.push_str(&format!("== {label} / piped\n{}", render(&p, &Term::piped())));
        }
        insta::assert_snapshot!(report);
    }

    /// Bug this prevents: `is_explicit` returning false when only `--template` was given, so
    /// the command layer prints its human table *and* the template output.
    #[test]
    fn is_explicit_covers_all_three_flags() {
        let filter = Filter::compile(".").unwrap();
        let template = Template::parse("x").unwrap();
        let fields = vec!["number".to_string()];
        assert!(!Pipeline::new().is_explicit());
        assert!(Pipeline::new().fields(Some(&fields)).is_explicit());
        assert!(Pipeline::new().jq(Some(&filter)).is_explicit());
        assert!(Pipeline::new().template(Some(&template)).is_explicit());
    }

    /// Bug this prevents: dumping a zip file to the user's terminal and wedging it. Also
    /// prevents the over-correction: refusing when the user *did* redirect, piped, or forced.
    #[test]
    fn binary_to_a_tty_is_refused_unless_forced() {
        let tty = Term::tty(80);
        let zip = "application/zip";
        assert!(guard_binary(zip, &tty, &Dest::Stdout, false).is_err());
        assert!(guard_binary(zip, &tty, &Dest::Stdout, true).is_ok());
        assert!(guard_binary(zip, &tty, &Dest::File("/tmp/x".into()), false).is_ok());
        assert!(guard_binary(zip, &Term::piped(), &Dest::Stdout, false).is_ok());
        // Text is always fine.
        for mime in [
            "text/plain",
            "text/plain; charset=utf-8",
            "text/html",
            "application/json",
            "application/ld+json",
        ] {
            assert!(guard_binary(mime, &tty, &Dest::Stdout, false).is_ok(), "{mime}");
        }
        // An unknown mime defaults to binary, because a wedged terminal is worse.
        assert!(guard_binary("application/x-gitea-blob", &tty, &Dest::Stdout, false).is_err());
    }

    /// Bug this prevents: the refusal message being a dead end. Every local error owes the user
    /// a next step, and this one has three.
    #[test]
    fn the_refusal_names_a_remedy() {
        let err =
            guard_binary("application/zip", &Term::tty(80), &Dest::Stdout, false).unwrap_err();
        let ErrorKind::Usage(message) = &*err.kind else { panic!() };
        assert!(message.contains("--output"), "{message}");
        assert!(message.contains("--force"), "{message}");
    }

    /// Bug this prevents: `write_bytes` buffering the body, so a large artifact is read into
    /// memory before being written.
    #[test]
    fn bytes_stream_to_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.zip");
        let mut body: &[u8] = b"PK\x03\x04binary";
        let n = write_bytes(
            "application/zip",
            &mut body,
            &Dest::File(path.clone()),
            &Term::tty(80),
            false,
        )
        .unwrap();
        assert_eq!(n, 10);
        assert_eq!(std::fs::read(&path).unwrap(), b"PK\x03\x04binary");
    }

    /// The bare-`--json` path, end to end, in both modes — this is the divergence from `gh`
    /// (stdout, exit 0) and the reason it exists.
    #[test]
    fn bare_json_discovery_end_to_end() {
        assert_eq!(project::resolve("", FIELDS).unwrap(), Selection::Discover);
        let mut piped = Vec::new();
        project::write_field_list(FIELDS, &Term::piped(), &mut piped).unwrap();
        assert_eq!(String::from_utf8(piped).unwrap(), "number\ntitle\nstate\n");

        let mut tty = Vec::new();
        project::write_field_list(FIELDS, &Term::tty(80), &mut tty).unwrap();
        let tty = String::from_utf8(tty).unwrap();
        assert!(tty.contains("number  int     index"), "{tty}");

        // `--json a,b` on the same table selects rather than discovers.
        assert_eq!(
            project::resolve("number,title", FIELDS).unwrap(),
            Selection::Fields(vec!["number".into(), "title".into()])
        );
    }

    /// Bug this prevents: a command printing with `println!` or a handle of its own from
    /// `io::stdout()`. Such a write ignores `--output`, lands in the middle of a dry run's JSON
    /// report (which owns stdout), and is invisible to a test that captures what a command
    /// printed. Everything a command prints goes through [`stdout`], directly or through the
    /// output facade (`cmd::support::emit`) built on it; only this module names the process's
    /// stdout.
    #[test]
    fn nothing_outside_the_output_module_writes_to_stdout_itself() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
                // Whole files that are test modules (`mod tests;` behind `#[cfg(test)]`).
                let test_file = rel.ends_with("/tests.rs") || rel.contains("_tests/");
                if !rel.ends_with(".rs") || test_file || rel.starts_with("output/") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let lines: Vec<&str> = text.lines().collect();
                for (n, line) in lines.iter().enumerate() {
                    // A test module may print what it likes, and it comes last; shipping code
                    // is held to the rule. (A `#[cfg(test)]` on an item is not a test module.)
                    let next = lines.get(n + 1).map_or("", |l| l.trim());
                    if line.trim() == "#[cfg(test)]"
                        && next.starts_with("mod ")
                        && next.ends_with('{')
                    {
                        break;
                    }
                    let code = line.split("//").next().unwrap_or("");
                    if code.contains("io::stdout") || prints(code) {
                        offenders.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "print through crate::output::stdout or the output facade:\n{}",
            offenders.join("\n")
        );
    }

    /// Bug this prevents: what was typed masked in a message however it is spelled, and left
    /// alone in one that does not hold it.
    #[test]
    fn stderr_masks_a_typed_password_split_across_writes() {
        let typed = Typed::of(["https://u:s3cr3t z9tail@h.example/o/r"]);
        let (mut reader, writer) = std::io::pipe().unwrap();
        let mut hiding = Masking::message(Some(&typed), Box::new(writer));
        write!(hiding, "no repository u%3As3cr").unwrap();
        write!(hiding, "3t%20z9tail%40h.example\nnothing here\npartial s3cr3t").unwrap();
        drop(hiding);
        let mut said = String::new();
        reader.read_to_string(&mut said).unwrap();
        assert!(!said.contains("s3cr3t") && !said.contains("z9tail"), "{said}");
        assert!(said.contains("\nnothing here\npartial "), "{said}");
    }

    /// Bug this prevents: a line on stderr that is not UTF-8 (a file name, git's output) changed
    /// by masking it, every byte that is not text replaced.
    #[test]
    fn stderr_passes_bytes_that_are_not_text_unchanged() {
        let typed = Typed::of(["https://u:s3cr3t z9tail@h.example/o/r"]);
        let (mut reader, writer) = std::io::pipe().unwrap();
        let mut hiding = Masking::message(Some(&typed), Box::new(writer));
        hiding.write_all(b"\xff name \xfe\ns3cr3t z9tail \xff\n").unwrap();
        drop(hiding);
        let mut said = Vec::new();
        reader.read_to_end(&mut said).unwrap();
        assert_eq!(said, b"\xff name \xfe\n<redacted> \xff\n".to_vec());
    }

    /// Bug this prevents: `--jq` output that a program reads broken by masking it as text, a
    /// password with a `"` in it replaced across the JSON's own quotes.
    #[test]
    fn a_typed_password_in_json_is_masked_and_the_json_stays_json() {
        let typed = Typed::of(["https://u:s3\"cr3t,z9tail@h.example/o/r"]);
        let mut value = serde_json::json!({
            "s3\"cr3t,z9tail": ["see https://u:s3\"cr3t,z9tail@h", 1, null, {"k": "z9tail alone"}]
        });
        typed_value(&typed, &mut value);
        let text = serde_json::to_string(&value).unwrap();
        assert!(!text.contains("s3\\\"cr3t"), "{text}");
        let back: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(back["<redacted>"][0], "see https://u:<redacted>@h");
        // A piece is a word of the document, not a password.
        assert_eq!(back["<redacted>"][3]["k"], "z9tail alone");
    }

    /// **Security.** Bug this prevents: a key that is a password left as it is because masking
    /// it would make it another key, and two keys made one, so an entry was lost. Masks that
    /// would collide are numbered.
    #[test]
    fn masking_keys_never_makes_two_entries_one_nor_leaves_one_unmasked() {
        let typed = Typed::of(["https://u:s3cr3t z9tail@h.example/o/r"]);
        let mut value = serde_json::json!({
            "s3cr3t z9tail": 1,
            "s3cr3t%20z9tail": 2,
            "a": {"s3cr3t z9tail": 3, "<redacted>": 4},
            "b": {"s3cr3t z9tail": 5, "c": 6},
        });
        typed_value(&typed, &mut value);
        let text = value.to_string();
        assert!(!text.contains("s3cr3t"), "{text}");
        assert_eq!(value["<redacted>"], 1, "{text}");
        assert_eq!(value["<redacted>#2"], 2, "{text}");
        assert_eq!(value["a"]["<redacted>"], 4, "{text}");
        assert_eq!(value["a"]["<redacted>#2"], 3, "{text}");
        let keys: Vec<&String> = value["b"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["<redacted>", "c"], "{text}");
    }

    /// A writer that counts the writes it is handed.
    #[derive(Clone, Default)]
    struct Counting(std::rc::Rc<std::cell::RefCell<(usize, Vec<u8>)>>);

    impl Write for Counting {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut said = self.0.borrow_mut();
            said.0 += 1;
            said.1.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Bug this prevents: a block of several lines (the compatibility notes, an error and its
    /// advice) written a line at a time, so another thread's line could land inside it. What a
    /// writer is handed goes out in one write, masked whole, when it is flushed or dropped.
    #[test]
    fn stderr_writes_a_block_once() {
        let typed = Typed::of(["https://u:s3cr3t z9tail@h.example/o/r"]);
        for typed in [None, Some(&typed)] {
            let counted = Counting::default();
            let mut hiding = Masking::message(typed, Box::new(counted.clone()));
            for line in ["note: one\n", "      two s3cr3t z9tail\n", "      three\n"] {
                hiding.write_all(line.as_bytes()).unwrap();
            }
            drop(hiding);
            let said = counted.0.borrow();
            assert_eq!(said.0, 1, "{:?}", String::from_utf8_lossy(&said.1));
            let masked = !String::from_utf8_lossy(&said.1).contains("s3cr3t");
            assert_eq!(masked, typed.is_some());
        }
    }

    /// Bug this prevents: a command's output moved to stderr under a dry run's JSON report held
    /// whole in memory until the end, a download included, masked otherwise than everything else
    /// on stderr is (a piece of a password left in it), and a binary file changed by it.
    #[test]
    fn redirected_output_streams_masks_as_stderr_does_and_passes_binary() {
        let typed = Typed::of(["https://u:s3cr3t,z9tail@h.example/o/r"]);
        let counted = Counting::default();
        let mut out = Masking::output(&typed, Box::new(counted.clone()));
        let long = "x".repeat(200 * 1024);
        out.write_all(long.as_bytes()).unwrap();
        assert!(counted.0.borrow().1.len() >= 100 * 1024, "nothing passed before the end");
        out.write_all(b" s3cr3t,z9tail and z9tail\n").unwrap();
        drop(out);
        let said = String::from_utf8(counted.0.borrow().1.clone()).unwrap();
        assert!(said.ends_with(" <redacted> and <redacted>\n"), "{}", &said[said.len() - 40..]);
        assert_eq!(said.len(), long.len() + " <redacted> and <redacted>\n".len());

        let counted = Counting::default();
        let mut out = Masking::output(&typed, Box::new(counted.clone()));
        let binary = b"PK\x03\x04\x00 s3cr3t,z9tail \xff\n".to_vec();
        out.write_all(&binary).unwrap();
        drop(out);
        assert_eq!(counted.0.borrow().1, binary);
    }

    /// **Security.** Bug this prevents: a message longer than its writer holds cut where a
    /// password, or a piece of one, stood, so neither half was masked.
    #[test]
    fn a_long_message_is_never_cut_inside_a_password_or_a_piece() {
        let typed = Typed::of(["https://u:s3cr3tpass,z9tailpiece@h.example/o/r"]);
        for pad in 0..40 {
            let counted = Counting::default();
            let mut out = Masking::message(Some(&typed), Box::new(counted.clone())).holding(256);
            let mut text = "y".repeat(256 - pad);
            text.push_str(" s3cr3tpass,z9tailpiece z9tailpiece ");
            text.push_str(&"y".repeat(600));
            for chunk in text.as_bytes().chunks(7) {
                out.write_all(chunk).unwrap();
            }
            drop(out);
            let said = String::from_utf8(counted.0.borrow().1.clone()).unwrap();
            assert!(
                !said.contains("s3cr3tpass") && !said.contains("z9tailpiece"),
                "pad {pad}: {said}"
            );
            assert!(counted.0.borrow().0 > 1, "it was passed on in parts");
        }
    }

    /// **Security.** Bug this prevents: a command's output that turned binary printing the text
    /// held before it unmasked.
    #[test]
    fn output_that_turns_binary_masks_what_it_held_first() {
        let typed = Typed::of(["https://u:s3cr3t,z9tail@h.example/o/r"]);
        let counted = Counting::default();
        let mut out = Masking::output(&typed, Box::new(counted.clone()));
        out.write_all(b"line one\npartial s3cr3t,z9tail").unwrap();
        out.write_all(b"\x00PK s3cr3t,z9tail").unwrap();
        drop(out);
        assert_eq!(
            counted.0.borrow().1,
            b"line one\npartial <redacted>\x00PK s3cr3t,z9tail".to_vec()
        );
    }

    /// **Security.** Bug this prevents: the text in the write that turned output binary, before
    /// its NUL, passed through unmasked with the rest.
    #[test]
    fn output_turning_binary_masks_the_text_before_the_nul() {
        let typed = Typed::of(["https://u:s3cr3t,z9tail@h.example/o/r"]);
        let counted = Counting::default();
        let mut out = Masking::output(&typed, Box::new(counted.clone()));
        out.write_all(b"head s3cr3t,z9tail\x00PK s3cr3t,z9tail").unwrap();
        drop(out);
        assert_eq!(counted.0.borrow().1, b"head <redacted>\x00PK s3cr3t,z9tail".to_vec());
    }

    /// Bug this prevents: a long line made of nothing but matches (`------`, a piece of a
    /// password) held whole, every cut moving back before another match to the start.
    #[test]
    fn a_line_of_matches_is_still_passed_on_in_parts() {
        let typed = Typed::of(["https://u:------,abcdefgh@h.example/o/r"]);
        let counted = Counting::default();
        let mut out = Masking::message(Some(&typed), Box::new(counted.clone())).holding(64 * 1024);
        let chunk = vec![b'-'; 64 * 1024];
        for _ in 0..32 {
            out.write_all(&chunk).unwrap();
            assert!(out.held.len() < 3 * 64 * 1024, "{}", out.held.len());
        }
        assert!(counted.0.borrow().0 > 1);
    }

    /// **Security.** Bug this prevents: a password with a newline in it passed on a line at a
    /// time, so neither line held it whole and neither was masked.
    #[test]
    fn output_never_passes_a_line_that_ends_inside_a_password() {
        let typed = Typed::of(["https://u:s3cr3t\nz9tail@h.example/o/r"]);
        let counted = Counting::default();
        let mut out = Masking::output(&typed, Box::new(counted.clone()));
        out.write_all(b"a s3cr3t\n").unwrap();
        out.write_all(b"z9tail b\nnext\n").unwrap();
        drop(out);
        let said = String::from_utf8(counted.0.borrow().1.clone()).unwrap();
        assert_eq!(said, "a <redacted> b\nnext\n");
    }

    /// **Security.** Bug this prevents: masking that could not be made ready leaving gea to run
    /// and print what it could not mask. It refuses, saying so without naming what was typed.
    #[test]
    fn masking_that_cannot_be_made_ready_refuses_to_run() {
        let broken = Typed::unbuildable(["https://u:s3cr3tpass@h.example/o/r"]);
        let refused = install(broken).unwrap_err();
        assert!(!refused.to_string().contains("s3cr3t"), "{refused}");
        assert!(TYPED.get().is_none());
    }

    /// Bug this prevents: colours asked for whatever the terminal (`CLICOLOR_FORCE`) dropped on
    /// a Windows console with no VT mode, rather than only the colours anstream chose for it.
    #[test]
    fn only_colours_for_a_console_are_dropped_where_it_cannot_show_them() {
        use anstream::ColorChoice as C;
        assert_eq!(console_choice(C::Always, false), C::Never);
        assert_eq!(console_choice(C::AlwaysAnsi, false), C::AlwaysAnsi);
        assert_eq!(console_choice(C::Always, true), C::Always);
        assert_eq!(console_choice(C::Never, true), C::Never);
    }

    /// **Security.** Bug this prevents: a flush of a command's output passing on what it held up
    /// to its end, so a password that the next write finished was printed in two halves.
    #[test]
    fn a_flush_of_output_keeps_back_what_could_start_a_password() {
        let typed = Typed::of(["https://u:s3cr3tpasswd,z9@h.example/o/r"]);
        let counted = Counting::default();
        let mut out = Masking::output(&typed, Box::new(counted.clone()));
        out.write_all(b"a s3cr3tpa").unwrap();
        out.flush().unwrap();
        out.write_all(b"sswd,z9 b\n").unwrap();
        drop(out);
        let said = String::from_utf8(counted.0.borrow().1.clone()).unwrap();
        assert_eq!(said, "a <redacted> b\n");
    }

    /// Bug this prevents: a long line cut where a password stood, so neither half was masked.
    #[test]
    fn redirected_output_never_cuts_a_password_in_two() {
        let typed = Typed::of(["https://u:s3cr3t,z9tail@h.example/o/r"]);
        for pad in 0..40 {
            let counted = Counting::default();
            let mut out = Masking::output(&typed, Box::new(counted.clone()));
            let mut text = "y".repeat(Masking::OUTPUT_HOLD - pad);
            text.push_str(" s3cr3t,z9tail ");
            text.push_str(&"y".repeat(Masking::OUTPUT_HOLD));
            for chunk in text.as_bytes().chunks(4093) {
                out.write_all(chunk).unwrap();
            }
            drop(out);
            let said = String::from_utf8(counted.0.borrow().1.clone()).unwrap();
            assert!(!said.contains("s3cr3t") && said.contains("<redacted>"), "pad {pad}");
        }
    }

    /// Bug this prevents: a panic printed past [`stderr`], by the standard hook, with a password
    /// in its message. The hook `main` installs says what the standard one says.
    #[test]
    fn a_panic_reads_as_the_standard_hook_has_it() {
        let payload: Box<dyn std::any::Any + Send> = Box::new("boom");
        let off =
            |first| panic_text(Some("main"), None, payload.as_ref(), Backtraces::Off, None, first);
        assert!(off(true).starts_with("\nthread 'main' panicked:\nboom\n"), "{}", off(true));
        assert!(off(true).contains("RUST_BACKTRACE=1"));
        // The note is the first panic's alone, as the standard hook has it.
        assert_eq!(off(false), "\nthread 'main' panicked:\nboom\n");
        let backtrace = std::backtrace::Backtrace::force_capture();
        let short =
            panic_text(None, None, payload.as_ref(), Backtraces::Short, Some(&backtrace), true);
        assert!(
            short.contains("'<unnamed>' panicked:\nboom") && short.contains("RUST_BACKTRACE=full"),
            "{short}"
        );
        let full =
            panic_text(None, None, payload.as_ref(), Backtraces::Full, Some(&backtrace), true);
        assert!(!full.contains("note:"), "{full}");
        assert_eq!(Backtraces::from_env(None), Backtraces::Off);
        assert_eq!(Backtraces::from_env(Some("0")), Backtraces::Off);
        assert_eq!(Backtraces::from_env(Some("1")), Backtraces::Short);
        assert_eq!(Backtraces::from_env(Some("full")), Backtraces::Full);
        let owned: Box<dyn std::any::Any + Send> = Box::new(String::from("owned"));
        let said = panic_text(None, None, owned.as_ref(), Backtraces::Off, None, false);
        assert!(said.contains("'<unnamed>' panicked:\nowned"));
    }

    /// Bug this prevents: a command writing its answer through [`stdout`] itself, which is
    /// stdout whatever `--output` says. `gea web … --output page.json` printed the response and
    /// left the file unwritten, and so did `gea raw search`, `gea auth export --web` and the
    /// web sign-in's confirmation. A command's output goes through the output facade
    /// (`cmd::support::emit`), whose sink is `--output`'s file or stdout; only the places listed
    /// here, each of which `--output` cannot apply to, call [`stdout`] themselves.
    #[test]
    fn only_the_output_facade_reaches_stdout_past_output() {
        // (file, why `--output` does not apply to what it writes)
        const EXEMPT: &[(&str, &str)] = &[
            (
                "cmd/support/emit.rs",
                "the facade itself, and the bare --json field listing documented as stdout",
            ),
            ("raw.rs", "the bare --json field listing, documented as stdout like the facade's"),
            ("cmd/completion/engine.rs", "the shell's completion protocol, which takes no flags"),
            ("cmd/auth/git_credential.rs", "git's credential-helper protocol, which git reads"),
        ];
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
                let test_file = rel.ends_with("/tests.rs") || rel.contains("_tests/");
                if !rel.ends_with(".rs")
                    || test_file
                    || rel.starts_with("output/")
                    || EXEMPT.iter().any(|(f, _)| *f == rel)
                {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let lines: Vec<&str> = text.lines().collect();
                for (n, line) in lines.iter().enumerate() {
                    let next = lines.get(n + 1).map_or("", |l| l.trim());
                    if line.trim() == "#[cfg(test)]"
                        && next.starts_with("mod ")
                        && next.ends_with('{')
                    {
                        break;
                    }
                    let code = line.split("//").next().unwrap_or("");
                    if code.contains("output::stdout()") {
                        offenders.push(format!("{rel}:{}: {}", n + 1, line.trim()));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "write a command's output through cmd::support::Emit, so --output reaches it:\n{}",
            offenders.join("\n")
        );
    }

    /// **Security.** Bug this prevents: a credential written with `--output` into a file every
    /// local user can read. A new file is created 0600, and an existing one of the user's (left
    /// 0644 by an earlier run, or by `touch`) is narrowed to 0600 before the credential goes in.
    #[cfg(unix)]
    #[test]
    fn a_secret_lands_in_a_file_only_its_owner_can_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let fresh = dir.path().join("fresh");
        let old = dir.path().join("old");
        std::fs::write(&old, "an earlier run's output, longer than the token\n").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();
        for path in [&fresh, &old] {
            let mut out = open_dest_as(&Dest::File(path.clone()), Secrecy::Secret).unwrap();
            out.write_all(b"s3cret\n").unwrap();
            out.flush().unwrap();
            drop(out);
            assert_eq!(mode(path), 0o600, "{}", path.display());
            assert_eq!(std::fs::read_to_string(path).unwrap(), "s3cret\n");
        }
    }

    /// **Security.** Bug this prevents: ownership read from whether `chmod` worked. A file of
    /// the user's on a filesystem without Unix modes (vfat, CIFS, some FUSE) was refused as
    /// someone else's; and a foreign file whose `chmod` happened to work would be written. The
    /// owner is compared with the effective uid: someone else's file is refused whatever
    /// `chmod` does, and the user's own is written, with a warning when it cannot be narrowed.
    #[cfg(unix)]
    #[test]
    fn ownership_is_read_from_the_owner_not_from_chmod() {
        let failed = || Err(io::Error::from(io::ErrorKind::PermissionDenied));
        let regular = Kind::Regular;
        assert!(matches!(verdict(regular, Origin::Found, 1000, 1000, || Ok(())), Verdict::Write));
        assert!(matches!(
            verdict(regular, Origin::Found, 1000, 1000, failed),
            Verdict::WriteAndWarn(_)
        ));
        assert!(matches!(verdict(regular, Origin::Found, 0, 1000, || Ok(())), Verdict::Refuse));
        assert!(matches!(verdict(regular, Origin::Found, 0, 1000, failed), Verdict::Refuse));
        // The effective uid is the owner of a file this process makes.
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let mine = dir.path().join("mine");
        std::fs::write(&mine, "").unwrap();
        assert_eq!(effective_uid(), std::fs::metadata(&mine).unwrap().uid());
    }

    /// **Security.** Bug this prevents: `--output /dev/pts/7`, another user's terminal,
    /// receiving the credential, because every character device was accepted whoever owned
    /// it. A device the system owns (`/dev/null`, `/dev/tty`) or the user's own terminal is
    /// written; one another user owns is refused.
    #[test]
    fn another_users_terminal_is_refused() {
        let never = || -> io::Result<()> { panic!("a device is not narrowed") };
        assert!(matches!(verdict(Kind::Device, Origin::Found, 1001, 1000, never), Verdict::Refuse));
        assert!(matches!(verdict(Kind::Device, Origin::Found, 0, 1000, never), Verdict::Write));
        assert!(matches!(verdict(Kind::Device, Origin::Found, 1000, 1000, never), Verdict::Write));
    }

    /// Bug this prevents: `--output` on CIFS, a vfat mount with `uid=` or NFS with root
    /// squash, where a file reports an owner other than whoever made it: gea made the file,
    /// read the owner as someone else's, removed it and refused. A file this run created is
    /// the user's by construction; only one that was there before is held to its owner.
    #[test]
    fn a_file_this_run_made_is_not_held_to_its_reported_owner() {
        let failed = || Err(io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(matches!(verdict(Kind::Regular, Origin::Made, 0, 1000, || Ok(())), Verdict::Write));
        assert!(matches!(
            verdict(Kind::Regular, Origin::Made, 0, 1000, failed),
            Verdict::WriteAndWarn(_)
        ));
        assert!(matches!(
            verdict(Kind::Regular, Origin::Found, 0, 1000, || Ok(())),
            Verdict::Refuse
        ));
    }

    /// **Security.** Bug this prevents: a credential written into a FIFO or a socket someone
    /// else owns, because only a regular file's owner was checked; whoever made it reads the
    /// token. Every kind of file is held to its owner but a character device (a terminal,
    /// `/dev/null`), which belongs to the system and is the user's to write to. Only a regular
    /// file is narrowed.
    #[test]
    fn every_kind_of_file_but_a_device_is_held_to_its_owner() {
        let never = || -> io::Result<()> { panic!("only a regular file is narrowed") };
        assert!(matches!(verdict(Kind::Other, Origin::Found, 0, 1000, never), Verdict::Refuse));
        assert!(matches!(verdict(Kind::Other, Origin::Found, 1000, 1000, never), Verdict::Write));
        assert!(matches!(verdict(Kind::Device, Origin::Found, 0, 1000, never), Verdict::Write));
    }

    /// Bug this prevents: `--output fifo` with nobody reading it hanging the command in `open`,
    /// before it has even asked the server. The open does not wait: it fails, saying so.
    #[cfg(unix)]
    #[test]
    fn a_fifo_nobody_reads_fails_instead_of_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if !made.is_ok_and(|s| s.success()) {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(open_dest_as(&Dest::File(fifo), Secrecy::Secret).map(drop));
        });
        let opened = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("no hang");
        let e = opened.expect_err("nobody reads it");
        assert!(e.to_string().contains("nobody is reading"), "{e}");
    }

    /// Bug this prevents: `--output ~/.config/tool/token`, a dotfiles symlink to a file not
    /// written yet, refused with "No such file" because the exclusive create does not follow a
    /// link and the fallback did not create. The target is created through the link, readable
    /// by its owner alone, and the owner and kind checks apply to what was opened.
    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_missing_file_creates_the_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("dotfiles-token");
        let link = dir.path().join("token");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut out = open_dest_as(&Dest::File(link.clone()), Secrecy::Secret).expect("opens");
        out.write_all(b"s3cret\n").unwrap();
        drop(out);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "s3cret\n");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        // Made and never written, the target is removed again; the link stays.
        let other = dir.path().join("other");
        let link2 = dir.path().join("token2");
        std::os::unix::fs::symlink(&other, &link2).unwrap();
        drop(open_dest_as(&Dest::File(link2.clone()), Secrecy::Secret).unwrap());
        assert!(!other.exists());
        assert!(std::fs::symlink_metadata(&link2).is_ok());
    }

    /// Bug this prevents: `--output /dev/pts/N` (a terminal the process has none of) made the
    /// process's controlling terminal by the open that writes to it, so a hangup there reaches
    /// gea. Every open of an output file here goes through [`opening`], which sets `O_NOCTTY`.
    #[test]
    fn every_output_open_sets_o_noctty() {
        let src = include_str!("mod.rs");
        let shipping = &src[..src.find("#[cfg(test)]\nmod tests {").unwrap()];
        let bare: Vec<&str> = shipping
            .lines()
            .filter(|l| {
                (l.contains("OpenOptions::new()") || l.contains("File::create("))
                    && !l.contains("// the one open")
            })
            .collect();
        assert!(bare.is_empty(), "open through `opening()`:\n{}", bare.join("\n"));
    }

    /// Bug this prevents: a symlink's target that another process made between gea's two opens
    /// recorded as gea's own, so a failure then deleted a file gea never created. The target is
    /// created exclusively, by its resolved path, and one already there is not gea's.
    #[cfg(unix)]
    #[test]
    fn a_link_target_is_created_exclusively() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("token");
        std::os::unix::fs::symlink("target", &link).unwrap();
        let (_, made) = create_through(&link).unwrap();
        assert_eq!(made, dir.path().join("target"));
        // Appeared in between: not created, and not touched.
        std::fs::write(dir.path().join("target"), "theirs").unwrap();
        let e = create_through(&link).map(drop).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(dir.path().join("target")).unwrap(), "theirs");
    }

    /// Bug this prevents: a dotfiles link whose target climbs out of a symlinked directory
    /// (`~/.config/tool -> dotfiles/tool`, `token -> ../shared/token`) resolved as text, so
    /// `..` went up from the link's spelling rather than from where the directory really is,
    /// and the credential was created somewhere else. The parent is resolved first.
    #[cfg(unix)]
    #[test]
    fn a_link_target_climbs_from_the_real_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("dotfiles/tool")).unwrap();
        std::fs::create_dir_all(root.join("dotfiles/shared")).unwrap();
        std::fs::create_dir_all(root.join("home/.config")).unwrap();
        std::os::unix::fs::symlink(root.join("dotfiles/tool"), root.join("home/.config/tool"))
            .unwrap();
        // A link in the real directory, then a second one in the chain, relative to the first.
        std::os::unix::fs::symlink("hop", root.join("dotfiles/tool/token")).unwrap();
        std::os::unix::fs::symlink("../shared/token", root.join("dotfiles/tool/hop")).unwrap();
        let link = root.join("home/.config/tool/token");
        let (_, made) = create_through(&link).unwrap();
        assert_eq!(made, root.join("dotfiles/shared/token").canonicalize().unwrap());
        assert!(root.join("dotfiles/shared/token").exists());
    }

    /// Bug this prevents: `--output token`, a bare name that is a dangling relative symlink,
    /// failing with "No such file", because the link's parent is the empty path and that does
    /// not resolve. An empty parent is the working directory. Run in a child process whose
    /// working directory is a scratch one, so this process's own is left alone.
    #[cfg(unix)]
    #[test]
    fn a_bare_link_name_resolves_from_the_working_directory() {
        const CHILD: &str = "GEA_TEST_BARE_LINK_DIR";
        if let Ok(dir) = std::env::var(CHILD) {
            // The child: its working directory is `dir`, and `token -> target` is in it.
            let (_, made) = create_through(Path::new("token")).unwrap();
            let made = made.canonicalize().unwrap();
            assert_eq!(made, Path::new(&dir).join("target").canonicalize().unwrap());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("target", dir.path().join("token")).unwrap();
        let status = gea_testenv::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "output::tests::a_bare_link_name_resolves_from_the_working_directory",
            ])
            .arg("--nocapture")
            .env(CHILD, dir.path())
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(status.success(), "the child failed");
        assert!(dir.path().join("target").exists());
    }

    /// Bug this prevents: `--output` naming a socket (which `open` refuses with the same
    /// "no such device" a FIFO without a reader gives) blamed on a FIFO nobody reads. Only a
    /// FIFO is called one; anything else gets the system's own error.
    #[cfg(unix)]
    #[test]
    fn a_socket_is_not_called_a_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let e = open_dest_as(&Dest::File(socket), Secrecy::Secret).map(drop).unwrap_err();
        assert!(!e.to_string().contains("FIFO"), "{e}");
    }

    /// Bug this prevents: `--output /dev/ttyS0` (a serial line with no carrier) hanging the
    /// command in the open that writes to it, and the choice of how to open made from a look at
    /// the path that another process could change before the open. Every output file is opened
    /// without waiting, judged by its descriptor, and made to wait again for the writes.
    #[cfg(unix)]
    #[test]
    fn an_output_file_is_opened_without_waiting_and_judged_by_its_descriptor() {
        let file = create_file(Path::new("/dev/null")).unwrap();
        let flags = rustix::fs::fcntl_getfl(&file).unwrap();
        assert!(!flags.contains(rustix::fs::OFlags::NONBLOCK));
    }

    /// Bug this prevents: `mkfifo p; gea issue list --output p & cat p` failing because the
    /// writer started before its reader. Plain output to a FIFO waits for a reader, as a shell
    /// redirect does; only a credential's FIFO fails at once when nobody reads it.
    #[cfg(unix)]
    #[test]
    fn plain_output_to_a_fifo_waits_for_its_reader() {
        use std::io::Read as _;
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if !made.is_ok_and(|s| s.success()) {
            return;
        }
        let writer = {
            let fifo = fifo.clone();
            std::thread::spawn(move || -> io::Result<()> {
                let mut file = create_file(&fifo)?;
                file.write_all(b"listed\n")
            })
        };
        // The writer is first, then its reader comes. A writer that gave up rather than wait
        // has finished already: fail here, not by hanging in the reader's open.
        std::thread::sleep(std::time::Duration::from_millis(200));
        if writer.is_finished() {
            panic!("the writer did not wait for its reader: {:?}", writer.join().unwrap());
        }
        let mut got = String::new();
        std::fs::File::open(&fifo).unwrap().read_to_string(&mut got).unwrap();
        writer.join().unwrap().unwrap();
        assert_eq!(got, "listed\n");
    }

    /// Bug this prevents: `--output` naming a dangling symlink, whose target this run created,
    /// leaving that target behind when the open's last step failed, because whether the run made
    /// the file was judged by the link, which was there. What the open made is what an exclusive
    /// create says, and for a link it is the target.
    #[cfg(unix)]
    #[test]
    fn a_failed_plain_open_through_a_link_removes_the_target_it_made() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("out");
        std::os::unix::fs::symlink("target", &link).unwrap();
        let failing = |_: &std::fs::File| -> io::Result<()> { Err(io::Error::other("fcntl")) };
        assert!(create_file_settled(&link, failing).is_err());
        assert!(!dir.path().join("target").exists(), "the target this run made is removed");
        assert!(std::fs::symlink_metadata(&link).is_ok(), "the link stays");
    }

    /// Bug this prevents: plain output through a dangling symlink failing with "already
    /// exists" when the link's target appeared between the open that found it dangling and the
    /// exclusive create of the target. Plain output opens the target that is there, and does
    /// not count it as made (a credential's open stays strict and refuses).
    #[test]
    fn a_link_target_that_appeared_is_opened_not_made() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, "theirs").unwrap();
        let (file, made) = open_plain_target(&target).unwrap();
        drop(file);
        assert!(made.is_none());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "theirs");
        let fresh = dir.path().join("fresh");
        let (_, made) = open_plain_target(&fresh).unwrap();
        assert_eq!(made.as_deref(), Some(fresh.as_path()));
    }

    /// Bug this prevents: plain output's `--output` file left behind, empty, when making its
    /// descriptor wait again failed after the open created it. A file the open made is removed;
    /// one that was there is left.
    #[test]
    fn a_failed_plain_open_removes_the_file_it_made() {
        let dir = tempfile::tempdir().unwrap();
        let failing = |_: &std::fs::File| -> io::Result<()> { Err(io::Error::other("fcntl")) };
        let fresh = dir.path().join("fresh");
        assert!(create_file_settled(&fresh, failing).is_err());
        assert!(!fresh.exists());
        // One that was there keeps what it held: it is emptied only once the open succeeded.
        let had = dir.path().join("had");
        std::fs::write(&had, "an earlier run's output").unwrap();
        assert!(create_file_settled(&had, failing).is_err());
        assert_eq!(std::fs::read_to_string(&had).unwrap(), "an earlier run's output");
        let file = create_file_settled(&had, |_| Ok(())).unwrap();
        drop(file);
        assert_eq!(std::fs::read_to_string(&had).unwrap(), "", "emptied once opened");
    }

    /// Bug this prevents: a file gea created left behind, empty, when making its descriptor
    /// block again failed after the open.
    #[test]
    fn a_failure_after_the_open_removes_the_file_it_made() {
        let dir = tempfile::tempdir().unwrap();
        let made = dir.path().join("made");
        let file = std::fs::File::create(&made).unwrap();
        let failing = |_: &std::fs::File| -> io::Result<()> { Err(io::Error::other("fcntl")) };
        assert!(settled((file, Some(made.clone())), failing).is_err());
        assert!(!made.exists());
        let had = dir.path().join("had");
        let file = std::fs::File::create(&had).unwrap();
        assert!(settled((file, None), failing).is_err());
        assert!(had.exists());
    }

    /// **Security.** Bug this prevents: `gea auth export --web --dry-run --json --output f`
    /// (the report owns stdout, so `--output`'s text goes to stderr) printing a full-account
    /// session to a terminal stderr, because only `f` was asked whether it is a terminal. What
    /// is asked is the stream the text really reaches.
    #[test]
    fn a_terminal_is_judged_by_the_stream_the_text_reaches() {
        let path = PathBuf::from("/tmp/session.json");
        let file = Dest::File(path.clone());
        let tty_stderr = |s: Stream| s == Stream::Stderr;
        let not_a_tty = |_: &Path| false;
        // The report owns the file's text: it goes to stderr, a terminal.
        assert!(reaches(&file, |p| p == path.as_path(), tty_stderr, not_a_tty));
        // Not owned: the file itself is asked.
        assert!(!reaches(&file, |_| false, tty_stderr, not_a_tty));
        assert!(reaches(&file, |_| false, |_| false, |_| true));
        // Stdout: the stream it is in this run.
        assert!(!reaches(&Dest::Stdout, |_| false, tty_stderr, not_a_tty));
    }

    /// **Security.** Bug this prevents: a dry run whose JSON report owns `--output report.json`
    /// (so the command's text goes to stderr) judging by the path, so a leftover regular
    /// `report.json` made server text go to a terminal stderr unfiltered, as if into a file.
    /// Where the text lands is decided once, as `open_dest_as` routes it, and both "is it a
    /// terminal" and "is it a file" ask that.
    #[test]
    fn a_report_owned_output_is_judged_by_the_stream_it_goes_to() {
        let path = PathBuf::from("/tmp/report.json");
        let file = Dest::File(path.clone());
        assert_eq!(landing(&file, |p| p == path.as_path()), Landing::Stream(Stream::Stderr));
        assert_eq!(landing(&file, |_| false), Landing::Path(path.as_path()));
        assert_eq!(landing(&Dest::Stdout, |_| false), Landing::Stream(Stream::current()));
    }

    /// Bug this prevents: whether this run made the file decided by a look before the open, so
    /// a file another process created in between counted as this run's, and was removed when
    /// the command failed. The open itself says: an exclusive create first, then the existing
    /// file.
    #[test]
    fn whether_the_file_is_new_is_what_the_open_did() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh");
        let (_, made) = open_secret_file(&fresh).unwrap();
        assert!(made.as_deref() == Some(fresh.as_path()) && fresh.exists());
        let old = dir.path().join("old");
        std::fs::write(&old, "kept").unwrap();
        let (_, made) = open_secret_file(&old).unwrap();
        assert!(made.is_none());
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "kept");
    }

    /// Bug this prevents: a refused or failed `--output` leaving behind an empty file this run
    /// made. Every error after the file is created removes it again; a file that was there
    /// before is left alone.
    #[test]
    fn an_error_removes_a_file_this_run_made() {
        let dir = tempfile::tempdir().unwrap();
        let made = dir.path().join("made");
        let had = dir.path().join("had");
        std::fs::write(&made, "").unwrap();
        std::fs::write(&had, "kept").unwrap();
        let fail = || -> io::Result<()> { Err(io::Error::other("refused")) };
        assert!(removing_on_error(Some(&made), fail).is_err());
        assert!(!made.exists());
        assert!(removing_on_error(None, fail).is_err());
        assert_eq!(std::fs::read_to_string(&had).unwrap(), "kept");
        let made = dir.path().join("ok");
        std::fs::write(&made, "").unwrap();
        removing_on_error(Some(&made), || Ok(())).unwrap();
        assert!(made.exists());
    }

    /// Bug this prevents: `gea auth token --output /dev/null` (or a pipe, a terminal, a bash
    /// process substitution) failing, because a secret's file was chmodded and truncated
    /// whatever it was. Only a regular file is narrowed; anything else is written as it is.
    #[cfg(unix)]
    #[test]
    fn a_secret_can_go_to_a_device_or_a_pipe() {
        let null = PathBuf::from("/dev/null");
        let mut out = open_dest_as(&Dest::File(null), Secrecy::Secret).expect("/dev/null opens");
        out.write_all(b"s3cret\n").unwrap();

        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if !made.is_ok_and(|s| s.success()) {
            return; // no mkfifo here: /dev/null has made the point
        }
        // A reader already there, as a shell's `<(…)` or a waiting `cat` would be: the FIFO is
        // the user's own, so it is written.
        let mut reader = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&fifo)
        }
        .unwrap();
        let mut out = open_dest_as(&Dest::File(fifo), Secrecy::Secret).expect("a pipe opens");
        out.write_all(b"s3cret\n").unwrap();
        drop(out);
        let mut got = String::new();
        reader.read_to_string(&mut got).unwrap();
        assert_eq!(got, "s3cret\n");
    }

    /// **Security.** Bug this prevents: a human view, a confirmation or a note formatting a
    /// value the server sent (a title, a login, a URL) into what it prints without defanging it.
    /// The output filter catches every control but the SGR and OSC 8 sequences gea draws itself,
    /// so such a value can still hide text or fake a link; `notification view` and `wiki view`
    /// did. Every `format!`, `write!`, `writeln!` or `push_str` here that puts one of the fields
    /// below into its text must defang it (`defang_line`, `defang_block`, `defang_quoted`,
    /// `render::markdown`, `sanitize`; `{:?}` is not one: its quoting escapes the joiners and
    /// marks prose keeps, and is not gea's to choose for display), or say on
    /// its line, or the one above, `// raw on purpose: <why>` (a request body, a value that
    /// is defanged where it is printed).
    #[test]
    fn server_text_is_defanged_where_it_is_formatted() {
        const FIELDS: &[&str] = &[
            "title",
            "login",
            "user",
            "name",
            "full_name",
            "body",
            "html_url",
            "description",
            "message",
            "content",
            "display_title",
            "tag_name",
            "website",
            "subject",
            "filename",
            "email",
            "location",
        ];
        // `paint` and `cell` draw their text past the table's defanging, as `push_str` does.
        const SINKS: &[&str] =
            &["format!(", "writeln!(", "write!(", "push_str(", "paint(", "cell("];
        // `encode::seg` percent-encodes a path segment, so a value in it is not shown raw.
        const SAFE: &[&str] = &[
            "defang",
            "sanitize",
            "markdown(",
            "escape_unprintable",
            "prose_name",
            "encode::seg(",
        ];
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
                let test_file = rel.ends_with("/tests.rs") || rel.contains("_tests/");
                if !rel.ends_with(".rs") || test_file || rel.starts_with("output/") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let lines: Vec<&str> = text.lines().collect();
                // Shipping code only, comments blanked so a field named in prose is not code.
                let mut code_lines = Vec::new();
                for (n, line) in lines.iter().enumerate() {
                    let next = lines.get(n + 1).map_or("", |l| l.trim());
                    if line.trim() == "#[cfg(test)]"
                        && next.starts_with("mod ")
                        && next.ends_with('{')
                    {
                        break;
                    }
                    code_lines.push(strip_comment(line));
                }
                let code = code_lines.join("\n");
                for sink in SINKS {
                    for (at, _) in code.match_indices(sink) {
                        if code[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                            continue;
                        }
                        let call = call_text(&code[at..], sink.len());
                        let shown = shown_raw(call, sink.len());
                        // Locals bound earlier in the same function from a server field and not
                        // defanged where they were bound (`let name = author.name.clone();`): a
                        // sink showing one is showing the field.
                        let tainted =
                            tainted_locals(&code[fn_start(&code[..at])..at], FIELDS, SAFE);
                        // Judged argument by argument: one defanged value beside a raw one
                        // does not make the raw one safe.
                        let names_field = shown.iter().any(|arg| {
                            (FIELDS.iter().any(|f| names(arg, f))
                                || tainted.iter().any(|local| mentions(arg, local)))
                                && !SAFE.iter().any(|s| arg.contains(s))
                        }) || debug_quotes_a_named_local(call, FIELDS);
                        // A whole call defanged where it is used: `defang_line(&format!(..))`.
                        let wrapped = ["defang_line(&", "defang_prose_line(&", "defang_block(&"]
                            .iter()
                            .any(|f| code[..at].trim_end().ends_with(f));
                        if !names_field || wrapped {
                            continue;
                        }
                        let line = code[..at].matches('\n').count();
                        let marked = |n: usize| {
                            lines.get(n).is_some_and(|l| l.contains("// raw on purpose:"))
                        };
                        if marked(line) || (line > 0 && marked(line - 1)) {
                            continue;
                        }
                        offenders.push(format!("{rel}:{}: {}", line + 1, lines[line].trim()));
                    }
                }
            }
        }
        offenders.sort();
        offenders.dedup();
        assert!(
            offenders.is_empty(),
            "defang the server's text where it is formatted, or mark the line \
             `// raw on purpose: <why>`:\n{}",
            offenders.join("\n")
        );
    }

    /// Bug this prevents: an issue title, a description, a commit subject or a user's display
    /// name shown through the name filter, which escapes every zero-width joiner, so `👨‍👩‍👧`
    /// in a title came out as `👨\u{200d}👩\u{200d}👧`. Prose is shown with `defang_prose_line`
    /// (or `Cell::prose`, `fact_prose`), which keeps the joiners and marks prose needs. A repository's
    /// `full_name` is `owner/name`, a name, so it is held to the name filter. Mark a line that
    /// means it `// name on purpose: <why>`.
    #[test]
    fn prose_is_not_shown_through_the_name_filter() {
        // A person's location is prose too, as `user view` and `org view` show it.
        const PROSE: &[&str] = &[
            "title",
            "display_title",
            "body",
            "description",
            "message",
            "subject",
            "full_name",
            "location",
        ];
        const SINKS: &[&str] = PROSE_SINKS;
        // The receivers whose `full_name` is a repository's `owner/name`.
        const REPOS: &[&str] = &["repo", "r", "fork", "parent", "source", "updated"];
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![src.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
                let test_file = rel.ends_with("/tests.rs") || rel.contains("_tests/");
                if !rel.ends_with(".rs") || test_file || rel.starts_with("output/") {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let lines: Vec<&str> = text.lines().collect();
                let mut code_lines = Vec::new();
                for (n, line) in lines.iter().enumerate() {
                    let next = lines.get(n + 1).map_or("", |l| l.trim());
                    if line.trim() == "#[cfg(test)]"
                        && next.starts_with("mod ")
                        && next.ends_with('{')
                    {
                        break;
                    }
                    code_lines.push(strip_comment(line));
                }
                let code = code_lines.join("\n");
                for sink in SINKS {
                    for (at, _) in code.match_indices(sink) {
                        if code[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                            continue;
                        }
                        let call = call_text(&code[at..], sink.len());
                        if !reads_prose(call, PROSE, REPOS) {
                            continue;
                        }
                        let line = code[..at].matches('\n').count();
                        let marked = |n: usize| {
                            lines.get(n).is_some_and(|l| l.contains("// name on purpose:"))
                        };
                        if marked(line) || (line > 0 && marked(line - 1)) {
                            continue;
                        }
                        offenders.push(format!("{rel}:{}: {}", line + 1, lines[line].trim()));
                    }
                }
            }
        }
        offenders.sort();
        offenders.dedup();
        assert!(
            offenders.is_empty(),
            "show prose with defang_prose_line, Cell::prose or fact_prose, or mark the line \
             `// name on purpose: <why>`:\n{}",
            offenders.join("\n")
        );
    }

    /// What the prose scan treats as the name filter: a prose field passed to one is flagged.
    /// `defang_quoted(` is the name form; `defang_quoted_prose(` does not match it.
    const PROSE_SINKS: &[&str] =
        &["defang_line(", "defang_quoted(", "Cell::name(", "fact_name(", "name_row("];

    /// Bug this prevents: a title quoted in a message with `defang_quoted`, the name form, which
    /// escapes the joiners and marks a title keeps, passing the prose scan. The quoted name form
    /// is a sink; the quoted prose form is not one.
    #[test]
    fn the_prose_scan_counts_the_quoted_name_form() {
        let sinks_in = |code: &str| PROSE_SINKS.iter().filter(|s| code.contains(*s)).count();
        assert_eq!(sinks_in("defang_quoted(&m.title)"), 1);
        assert_eq!(sinks_in("defang_quoted_prose(&m.title)"), 0);
    }

    /// Whether `call` reads one of the `prose` fields (`x.title`), a local named after one
    /// (`title`, or `{title}` in a format string), a `full_name` of a receiver not in `repos`, a
    /// person's display name (an author's, a committer's), or a local named for a title.
    fn reads_prose(call: &str, prose: &[&str], repos: &[&str]) -> bool {
        // String literals blanked, so a label such as `"title"` is not a read, but their inline
        // captures (`{subject}`) kept.
        let mut bare = String::new();
        let mut captures = String::new();
        let (mut in_str, mut escaped) = (false, false);
        for c in call.chars() {
            match c {
                _ if escaped => escaped = false,
                '\\' if in_str => escaped = true,
                '"' => in_str = !in_str,
                _ if in_str => captures.push(c),
                _ => bare.push(c),
            }
        }
        // A person's display name: `.name` of an author, committer or tagger (or a `person`), or a
        // local holding one; and a local named for a title (`issue_title`).
        const PEOPLE: &[&str] = &["author", "committer", "tagger", "person"];
        let words: Vec<&str> = bare.split(|c: char| !(c.is_alphanumeric() || c == '_')).collect();
        // A people word used as a value itself (`&author`, `person(..)`), not to reach a field.
        let whole = |p: &str| {
            bare.match_indices(p).any(|(at, _)| {
                let before = bare[..at].chars().next_back();
                let after = bare[at + p.len()..].chars().next();
                !before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
                    && !after.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
            })
        };
        let person = PEOPLE.iter().any(|p| words.contains(p))
            && (names(&bare, "name") || PEOPLE.iter().any(|p| whole(p)));
        let titled = words.iter().any(|word| word.ends_with("_title"));
        if person || titled {
            return true;
        }
        prose.iter().any(|f| {
            let field = if *f == "full_name" {
                bare.match_indices(".full_name").any(|(at, _)| {
                    let head = &bare[..at];
                    let from = head
                        .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .map_or(0, |i| i + 1);
                    names(&bare[from..], "full_name") && !repos.contains(&&head[from..])
                })
            } else {
                names(&bare, f)
            };
            field
                || mentions(&bare, f)
                || captures.contains(&format!("{{{f}}}"))
                || captures.contains(&format!("{{{f}:"))
        })
    }

    #[test]
    fn the_prose_scan_reads_fields_locals_and_captures() {
        let prose = &["title", "subject", "full_name"];
        let repos = &["repo"];
        assert!(reads_prose("defang_line(&issue.title)", prose, repos));
        assert!(reads_prose("defang_line(title)", prose, repos));
        assert!(reads_prose(r#"defang_line(&format!("{short} {subject}"))"#, prose, repos));
        assert!(reads_prose("Cell::name(u.full_name.clone())", prose, repos));
        assert!(!reads_prose("Cell::name(repo.full_name.clone())", prose, repos));
        assert!(!reads_prose(r#"Cell::name("title")"#, prose, repos));
        assert!(!reads_prose("defang_line(&pr.title_len)", prose, repos));
        // A person's display name: a commit's author or committer, a wiki page's author.
        assert!(reads_prose("defang_line(&author.name)", prose, repos));
        assert!(reads_prose("defang_line(&person.name)", prose, repos));
        assert!(reads_prose("Cell::name(author.map(|a| a.name.clone()))", prose, repos));
        assert!(reads_prose("Cell::name(dash(&author))", prose, repos));
        assert!(!reads_prose("Cell::name(branch.name.clone())", prose, repos));
        // A local holding a title under another name.
        assert!(reads_prose("defang_line(issue_title)", prose, repos));
    }

    /// Whether `call` debug-quotes a local named after a server field (`{title:?}`, or `{:?}`
    /// or `{0:?}` given a bare `title` or `name`), or text already defanged, which debug quoting
    /// escapes twice. A parameter or a pattern binding has no field access to
    /// follow, but its name says what it holds, and debug quoting is not a defang for display.
    fn debug_quotes_a_named_local(call: &str, fields: &[&str]) -> bool {
        let Some(open) = call.find('(') else { return false };
        let args = split_args(&call[open + 1..call.len().saturating_sub(1)]);
        let Some(literal_at) = args.iter().position(|a| a.trim_start().starts_with('"')) else {
            return false;
        };
        let literal = args[literal_at];
        // Named arguments (`x = expr`) are looked up by name; the rest are positional.
        let binding = |a: &str| {
            let (name, value) = a.split_once('=')?;
            let name = name.trim();
            (!value.starts_with('=')
                && !name.is_empty()
                && name.chars().all(|c| c.is_alphanumeric() || c == '_'))
            .then_some((name.to_owned(), value.to_owned()))
        };
        let rest_args = &args[literal_at + 1..];
        let bound: Vec<(String, String)> = rest_args.iter().filter_map(|a| binding(a)).collect();
        let positional: Vec<&str> =
            rest_args.iter().copied().filter(|a| binding(a).is_none()).collect();
        let named = |word: &str| fields.contains(&word.trim().trim_start_matches('&'));
        let mut next = 0;
        let mut rest = literal;
        while let Some(at) = rest.find('{') {
            if rest[at + 1..].starts_with('{') {
                rest = &rest[at + 2..];
                continue;
            }
            let close = rest[at..].find('}').map_or(rest.len(), |c| at + c);
            let (name, spec) =
                rest[at + 1..close].split_once(':').unwrap_or((&rest[at + 1..close], ""));
            let arg = if name.is_empty() {
                next += 1;
                positional.get(next - 1).copied()
            } else if let Ok(i) = name.parse::<usize>() {
                // `{0:?}`: the positional argument it names.
                positional.get(i).copied()
            } else if let Some((_, value)) = bound.iter().find(|(n, _)| n == name) {
                // `{x:?}` with `x = …`: what it is bound to.
                Some(value.as_str())
            } else {
                Some(name)
            };
            // A local named after a server field, or text already defanged, which debug
            // quoting would escape a second time.
            if spec.ends_with('?') && arg.is_some_and(|a| named(a) || a.contains("defang")) {
                return true;
            }
            rest = &rest[(close + 1).min(rest.len())..];
        }
        false
    }

    #[test]
    fn debug_quoting_a_named_local_is_flagged() {
        let fields = &["title", "name"];
        assert!(debug_quotes_a_named_local(r#"format!("put it on {title:?}")"#, fields));
        assert!(debug_quotes_a_named_local(r#"format!("remote {:?} is", name)"#, fields));
        assert!(!debug_quotes_a_named_local(r#"format!("put it on {title}")"#, fields));
        assert!(!debug_quotes_a_named_local(r#"format!("{:?}", e.kind())"#, fields));
        // Debug quoting of text already defanged escapes it twice (`^[` becomes `"^["`, a `\`
        // doubled): `defang_quoted` is the one quoting.
        assert!(debug_quotes_a_named_local(r#"format!("called {:?}", defang_line(n))"#, fields));
        // A positional placeholder is read as its argument.
        assert!(debug_quotes_a_named_local(r#"format!("{0:?} and {0}", title)"#, fields));
        // So is a named argument (`x = …`), for what it is bound to.
        assert!(debug_quotes_a_named_local(r#"format!("{t:?}", t = defang_line(x))"#, fields));
        assert!(debug_quotes_a_named_local(r#"format!("{t:?}", t = title)"#, fields));
        assert!(!debug_quotes_a_named_local(r#"format!("{t}", t = title)"#, fields));
        assert!(!debug_quotes_a_named_local(r#"format!("{1:?} {0}", title, e.kind())"#, fields));
    }

    /// `line` without its `//` comment, ignoring a `//` inside a string literal.
    fn strip_comment(line: &str) -> String {
        let mut in_str = false;
        let mut escaped = false;
        let bytes = line.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            match b {
                _ if escaped => escaped = false,
                b'\\' if in_str => escaped = true,
                b'"' => in_str = !in_str,
                b'/' if !in_str && bytes.get(i + 1) == Some(&b'/') => return line[..i].to_owned(),
                _ => {}
            }
        }
        line.to_owned()
    }

    /// The call starting at `from` (whose opening parenthesis ends at `open`), up to its closing
    /// parenthesis, with parentheses inside string literals ignored.
    fn call_text(from: &str, open: usize) -> &str {
        let (mut depth, mut in_str, mut escaped) = (1, false, false);
        for (i, b) in from.bytes().enumerate().skip(open) {
            match b {
                _ if escaped => escaped = false,
                b'\\' if in_str => escaped = true,
                b'"' => in_str = !in_str,
                b'(' if !in_str => depth += 1,
                b')' if !in_str => {
                    depth -= 1;
                    if depth == 0 {
                        return &from[..=i];
                    }
                }
                _ => {}
            }
        }
        from
    }

    /// The arguments of `call` that it shows as they are: for `push_str`, its argument (unless
    /// that is itself a `format!`, which is scanned on its own); for a formatting macro, each
    /// positional argument a `{}`-style placeholder takes. `{:?}` escapes control characters, so
    /// an argument shown only that way is not raw; an inline `{name}` takes no argument.
    fn shown_raw(call: &str, open: usize) -> Vec<&str> {
        let args = split_args(&call[open..call.len().saturating_sub(1)]);
        if ["push_str(", "paint(", "cell("].iter().any(|s| call.starts_with(s)) {
            return args.into_iter().filter(|a| !a.contains("format!(")).collect();
        }
        // The first argument of `write!`/`writeln!` is the writer; the literal follows it.
        let Some(literal_at) = args.iter().position(|a| a.trim_start().starts_with('"')) else {
            return Vec::new();
        };
        let literal = args[literal_at].trim();
        let positional = &args[literal_at + 1..];
        let mut shown = Vec::new();
        let mut next = 0;
        let mut rest = literal;
        while let Some(open) = rest.find('{') {
            if rest[open + 1..].starts_with('{') {
                rest = &rest[open + 2..];
                continue;
            }
            let close = rest[open..].find('}').map_or(rest.len(), |c| open + c);
            let inner = &rest[open + 1..close];
            let (name, spec) = inner.split_once(':').unwrap_or((inner, ""));
            let arg = if name.is_empty() {
                next += 1;
                positional.get(next - 1).copied()
            } else if let Ok(i) = name.parse::<usize>() {
                positional.get(i).copied()
            } else {
                // An inline capture (`{name}`) shows the local of that name.
                Some(name)
            };
            // `{:?}` shows the value too: Rust's debug quoting escapes controls, but also every
            // joiner and mark prose keeps, and is not gea's to choose for display.
            let _ = spec;
            if let Some(arg) = arg {
                shown.push(arg);
            }
            rest = &rest[(close + 1).min(rest.len())..];
        }
        shown
    }

    /// `args` split at its top-level commas, with commas inside strings, brackets and closures'
    /// parentheses left alone.
    fn split_args(args: &str) -> Vec<&str> {
        let (mut depth, mut in_str, mut escaped, mut from) = (0i32, false, false, 0);
        let mut out = Vec::new();
        for (i, b) in args.bytes().enumerate() {
            match b {
                _ if escaped => escaped = false,
                b'\\' if in_str => escaped = true,
                b'"' => in_str = !in_str,
                b'(' | b'[' | b'{' if !in_str => depth += 1,
                b')' | b']' | b'}' if !in_str => depth -= 1,
                b',' if !in_str && depth == 0 => {
                    out.push(&args[from..i]);
                    from = i + 1;
                }
                _ => {}
            }
        }
        if !args[from..].trim().is_empty() {
            out.push(&args[from..]);
        }
        out
    }

    /// The names of the locals in `code` bound (`let x = ...;`) from an expression that reads one
    /// of `fields` without any of `safe` in it.
    fn tainted_locals(code: &str, fields: &[&str], safe: &[&str]) -> Vec<String> {
        let mut out = Vec::new();
        for (at, _) in code.match_indices("let ") {
            if code[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let rest = code[at + 4..].trim_start_matches("mut ");
            // A tuple rebound from defanged values (`let (a, b) = (defang_line(a), ..);`)
            // shadows whatever those names held.
            if let Some(names_bound) = rest.strip_prefix('(').and_then(|r| r.split_once(')')) {
                let rhs = &names_bound.1[..statement_end(names_bound.1)];
                if safe.iter().any(|s| rhs.contains(s)) {
                    for bound in names_bound.0.split(',') {
                        let bound = bound.trim().trim_start_matches("mut ");
                        out.retain(|t: &String| t != bound);
                    }
                }
                continue;
            }
            // A destructured struct (`let Issue { number, title: name, .. } = &x;`): each
            // server field it binds is a local holding that field.
            if let Some(fields_bound) = destructured(rest) {
                for (field, local) in fields_bound {
                    if fields.contains(&field) {
                        out.push(local.to_owned());
                    }
                }
                continue;
            }
            let name: String =
                rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            let after = rest[name.len()..].trim_start();
            if name.is_empty() || !(after.starts_with('=') || after.starts_with(':')) {
                continue;
            }
            let Some(eq) = after.find('=') else { continue };
            let rhs = &after[eq + 1..];
            let rhs = &rhs[..statement_end(rhs)];
            // A plain read only (`x.name.clone()`, `a.map(|u| u.login.clone()).unwrap_or_default()`):
            // a block, a `match` or a long computation makes something else of the field.
            // An awaited call is a whole response, whatever the request named.
            let plain = rhs.len() < 160
                && !rhs.contains('{')
                && !rhs.contains("format!(")
                && !rhs.contains(".await");
            if plain
                && fields.iter().any(|f| names(rhs, f))
                && !safe.iter().any(|s| rhs.contains(s))
            {
                out.push(name);
            } else {
                // Rebound from something else: it no longer holds the field.
                out.retain(|t| *t != name);
            }
        }
        out
    }

    /// The `(field, local)` pairs a struct pattern binds, when `pattern` (what follows `let `)
    /// starts with one: `Issue { number, title: name, .. }` gives `number`/`number` and
    /// `title`/`name`.
    fn destructured(pattern: &str) -> Option<Vec<(&str, &str)>> {
        let open = pattern.find('{')?;
        let path = pattern[..open].trim();
        let is_path = path.starts_with(|c: char| c.is_ascii_uppercase())
            || path
                .rsplit("::")
                .next()
                .is_some_and(|l| l.starts_with(|c: char| c.is_ascii_uppercase()));
        if path.is_empty()
            || !is_path
            || !path.chars().all(|c| c.is_alphanumeric() || c == '_' || c == ':')
        {
            return None;
        }
        let close = pattern[open..].find('}')? + open;
        let mut out = Vec::new();
        for entry in pattern[open + 1..close].split(',') {
            let entry = entry.trim().trim_start_matches("ref ").trim_start_matches("mut ");
            if entry.is_empty() || entry == ".." {
                continue;
            }
            let (field, local) =
                entry.split_once(':').map_or((entry, entry), |(f, l)| (f.trim(), l.trim()));
            out.push((field, local.trim_start_matches("ref ").trim_start_matches("mut ")));
        }
        Some(out)
    }

    /// Where the statement `text` starts ends: its first `;` outside brackets and strings.
    fn statement_end(text: &str) -> usize {
        let (mut depth, mut in_str, mut escaped) = (0i32, false, false);
        for (i, b) in text.bytes().enumerate() {
            match b {
                _ if escaped => escaped = false,
                b'\\' if in_str => escaped = true,
                b'"' => in_str = !in_str,
                b'(' | b'[' | b'{' if !in_str => depth += 1,
                b')' | b']' | b'}' if !in_str => depth -= 1,
                b';' if !in_str && depth <= 0 => return i,
                _ => {}
            }
        }
        text.len()
    }

    /// Where the function `code` ends inside starts: its last `fn ` keyword.
    fn fn_start(code: &str) -> usize {
        code.match_indices("fn ")
            .filter(|(at, _)| !code[..*at].ends_with(|c: char| c.is_alphanumeric() || c == '_'))
            .map(|(at, _)| at)
            .last()
            .unwrap_or(0)
    }

    /// Whether `arg` shows the local `name`: as a whole word (not `x.name`, not `name_len`), and
    /// as itself or through a method (`name.as_str()`), not through one of its fields
    /// (`page.commit_count` is another value).
    fn mentions(arg: &str, name: &str) -> bool {
        arg.match_indices(name).any(|(at, _)| {
            let before = arg[..at].chars().next_back();
            let rest = &arg[at + name.len()..];
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
                || rest.starts_with(|c: char| c.is_alphanumeric() || c == '_')
            {
                return false;
            }
            match rest.strip_prefix('.') {
                None => true,
                Some(member) => {
                    let id = member
                        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                        .unwrap_or(member.len());
                    member[id..].starts_with('(')
                }
            }
        })
    }

    /// Whether `call` reads the field `.name`, or its getter `.name()` (not a longer name, and
    /// not a method that takes arguments).
    fn names(call: &str, name: &str) -> bool {
        let needle = format!(".{name}");
        call.match_indices(&needle).any(|(at, _)| {
            // A field of a value (`x.name`, `f().name`, `v[0].name`), not a range (`..name`).
            let before = call[..at].chars().next_back();
            let rest = &call[at + needle.len()..];
            let after = rest.chars().next();
            let getter = rest.starts_with("()");
            before.is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | ')' | ']' | '?'))
                && (getter || !after.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '('))
        })
    }

    #[test]
    fn the_server_text_scan_reads_placeholders_and_fields() {
        let shown = |call: &'static str| shown_raw(call, call.find('(').unwrap() + 1);
        assert_eq!(shown(r#"format!("{} {x}", a.title)"#), [" a.title", "x"]);
        // `{:?}` shows the value too: debug quoting is not a defang for display.
        assert_eq!(shown(r#"format!("Deleted {:?}", a.title)"#), [" a.title"]);
        assert_eq!(shown(r#"format!("{{lit}} {} {:?}", n, a.title)"#), [" n", " a.title"]);
        assert_eq!(
            shown(r#"writeln!(out, "{1} {0:?}", a.title, b.login)"#),
            [" b.login", " a.title"]
        );
        assert_eq!(shown(r#"push_str(&x.body)"#), ["&x.body"]);
        assert!(shown(r#"push_str(&format!("{}", x.body))"#).is_empty());
        assert!(names("format!(\"{}\", pr.title)", "title"));
        assert!(!names("format!(\"{}\", pr.title_len)", "title"));
        // A getter reads the field as much as the field does.
        assert!(names("format!(\"{}\", board.title())", "title"));
        assert!(!names("format!(\"{}\", pr.title_of(x))", "title"));
        assert_eq!(call_text("format!(\"a ) b\", x) tail", 8), "format!(\"a ) b\", x)");
        assert_eq!(strip_comment(r#"let x = "a // b"; // note"#), r#"let x = "a // b"; "#);
        let code = "let who = c.user.map(|u| u.login.clone()); let ok = defang_line(&u.login);";
        assert_eq!(tainted_locals(code, &["login"], &["defang"]), ["who"]);
        let code = "let Issue { number, title: name, .. } = &outcome.issue;";
        assert_eq!(tainted_locals(code, &["title"], &["defang"]), ["name"]);
        let code = "let Issue { title, .. } = &i; let (title, n) = (defang_line(title), 1);";
        assert!(tainted_locals(code, &["title"], &["defang"]).is_empty(), "a defanged rebinding");
        assert!(!names("&body[..body.len()]", "body"), "a range is not a field");
        assert_eq!(
            shown(r##"format!("#{number} ({name}) {title:?}")"##),
            ["number", "name", "title"]
        );
        assert!(mentions("&who", "who") && mentions("who.as_str()", "who"));
        assert!(!mentions("who.len", "who") && !mentions("x.who", "who"));
        assert!(!mentions("whom", "who"));
    }

    /// Bug this prevents: `gea auth token --output /dev/stdout >> tokens.log` replacing the log,
    /// because `/dev/stdout` led to a regular file and that file was rewritten. A path under
    /// `/dev/fd`, `/dev/stdout` or `/proc/self/fd` is a descriptor the shell opened, so it is
    /// written to as the shell opened it: appended to, never emptied or narrowed.
    #[cfg(unix)]
    #[test]
    fn a_secret_to_an_inherited_descriptor_is_appended() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("tokens.log");
        std::fs::write(&log, "earlier\n").unwrap();
        let shell = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        let path = PathBuf::from(format!("/dev/fd/{}", shell.as_raw_fd()));
        let mut out = open_dest_as(&Dest::File(path), Secrecy::Secret).unwrap();
        out.write_all(b"s3cret\n").unwrap();
        out.flush().unwrap();
        drop(out);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "earlier\ns3cret\n");
    }

    /// Bug this prevents: `gea auth token --output /dev/stdout` (or `/dev/fd/N`, which is what
    /// bash's `>(cmd)` passes) replaced or refused because the path is a symlink. It is followed
    /// to what it names, and a pipe or a terminal there is written to directly.
    #[cfg(unix)]
    #[test]
    fn a_secret_follows_dev_fd_to_a_pipe() {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        let (mut reader, writer) = std::io::pipe().unwrap();
        let path = PathBuf::from(format!("/dev/fd/{}", writer.as_raw_fd()));
        let mut out = open_dest_as(&Dest::File(path), Secrecy::Secret).expect("/dev/fd/N opens");
        out.write_all(b"s3cret\n").unwrap();
        out.flush().unwrap();
        drop(out);
        drop(writer);
        let mut got = String::new();
        reader.read_to_string(&mut got).unwrap();
        assert_eq!(got, "s3cret\n");
        // `/dev/stdout` is a symlink to what this process's stdout is, never a file to replace.
        let stdout = PathBuf::from("/dev/stdout");
        if std::fs::metadata(&stdout).is_ok_and(|m| !m.is_file()) {
            assert!(open_dest_as(&Dest::File(stdout), Secrecy::Secret).is_ok());
        }
    }

    /// **Security.** Bug this prevents: `--output /dev/tty` (or a `/dev/pts/N`) treated as a
    /// file, so a human view was written to the screen unfiltered, escapes and all. A path that
    /// is a terminal is drawn for as the terminal it is, and so is filtered.
    #[cfg(unix)]
    #[test]
    fn an_output_path_that_is_a_terminal_is_drawn_for_as_one() {
        let ptmx = PathBuf::from("/dev/ptmx");
        if !tty::path_is_terminal(&ptmx) {
            return; // no pseudo-terminals here
        }
        assert!(Dest::File(ptmx).drawn_for(&Term::tty(80)).tty);
        assert!(Dest::File(ptmx_free()).drawn_for(&Term::tty(80)) == Term::piped());
    }

    /// A path that is not a terminal: a plain file.
    fn ptmx_free() -> PathBuf {
        std::env::temp_dir().join("gea-not-a-terminal")
    }

    /// Whether `code` invokes `print!` or `println!` (and not `eprint!`/`eprintln!`, which write
    /// to stderr).
    fn prints(code: &str) -> bool {
        ["print!", "println!"].iter().any(|mac| {
            code.match_indices(mac)
                .any(|(at, _)| !code[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_'))
        })
    }

    #[test]
    fn the_print_scan_tells_stdout_from_stderr() {
        assert!(prints("println!(\"{x}\");"));
        assert!(prints("    print!(\"{}\", body);"));
        assert!(prints("std::println!();"));
        assert!(!prints("eprintln!(\"debug\");"));
        assert!(!prints("eprint!(\"x\");"));
        assert!(!prints("my_println!(x)"));
    }
}
