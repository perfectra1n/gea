//! The output facade: one way for a command to answer `--json`, `--jq`, `--template`, `--csv` and
//! `--output`, and to print its human view.
//!
//! A command goes through it in two steps, because they happen at two different times:
//!
//! 1. [`Emit::prepare`], **before the runtime exists**. It validates `--json` against the
//!    command's [`FieldTable`], answers a bare `--json` with the field list (and the command
//!    stops: [`Prepared::Listed`]), and compiles `--jq` and `--template`, so a typo in any of the
//!    three is a usage error before anything is sent. Field discovery needs no host, no token and
//!    no network.
//! 2. [`Emit::bind`], once the terminal is known, and then one of [`Emit::one`],
//!    [`Emit::one_text`], [`Emit::list`], [`Emit::detail`], [`Emit::json`], [`Emit::line`] or
//!    [`Emit::text`]. Each decides between the machine document and the human view, so a command
//!    never makes that decision itself and cannot print a table into a pipe that asked for JSON.
//!
//! The destination is a [`Sink`]: whatever `--output` named, or stdout. A test swaps in a buffer
//! with [`Emit::to`] and asserts on the bytes, with no process and no terminal. A file is drawn
//! for as a pipe is, whatever terminal the command runs on: `gea pr diff 5 --output fix.patch`
//! is read by `git apply`, not by a person, so it gets no colour, padding or banner.

use std::cell::RefCell;
use std::io::Write;
use std::path::PathBuf;
use std::rc::Rc;

use gitea_client::meta_types::FieldSpec as GenSpec;
use gitea_core::error::Result;
use serde::Serialize;
use serde_json::Value;

use super::machine::Triad;
use super::{banner, fields, note, truncation_banner, usage};
use crate::global::GlobalOpts;
use crate::output::{self, FieldSpec, Selection, Table, Term, project};

/// What `--json` can select, for one command.
#[derive(Debug, Clone, Copy)]
pub enum FieldTable {
    /// The response shape of a generated operation, by its id (`"repoListHooks"`).
    ///
    /// Not always the operation the command calls: `gea admin repo list` calls `repoSearch` but
    /// emits the repositories inside `data`, so it names `repoGet`.
    Op(&'static str),
    /// A generated model's field table (`gitea_client::fields::FIELDS_PULL_REQUEST`), for output
    /// that is a resource but not the whole response of any one operation.
    Model(&'static [GenSpec]),
    /// A command-local document: one `gea` computes rather than fetches (`times list --total`,
    /// a project board). `docs/porcelain-conventions.md` forbids inventing field names for an API
    /// document; this is the case it allows, where the document is not the API's.
    Local(&'static [FieldSpec]),
    /// No selectable fields: `--json` is refused, naming why (`"`wiki view` prints the page's
    /// markdown, not a JSON document"`), while `--jq` and `--template` still apply to whatever
    /// document the command does produce.
    None(&'static str),
    /// The command prints prose or text and no document at all, so `--json`, `--jq` and
    /// `--template` are all refused, naming why, before anything is sent.
    Prose(&'static str),
    /// The command has never looked at the output flags: they are neither validated nor
    /// refused, and its output is always the human view. For a leaf whose only output is a
    /// stderr note (a delete answered with 204).
    Ignored,
}

impl FieldTable {
    /// The selectable fields, as a bare `--json` lists them; empty when there are none.
    pub fn specs(self) -> Vec<FieldSpec> {
        match self {
            Self::Op(op_id) => fields::for_op(op_id),
            Self::Model(table) => fields::for_table(table),
            Self::Local(table) => table.to_vec(),
            Self::None(_) | Self::Prose(_) | Self::Ignored => Vec::new(),
        }
    }

    /// The fields `--json` may name, or why it may name none.
    fn selectable(self, globals: &GlobalOpts) -> Result<Vec<FieldSpec>> {
        let flag = globals.fields_flag();
        match self {
            Self::Op(op_id) => {
                let specs = fields::for_op(op_id);
                if specs.is_empty() {
                    return Err(usage(format!(
                        "no selectable {flag} fields for `{op_id}`. Use --jq to filter the \
                         response."
                    )));
                }
                Ok(specs)
            }
            Self::Model(_) | Self::Local(_) | Self::Ignored => Ok(self.specs()),
            Self::None(why) | Self::Prose(why) => Err(usage(format!(
                "{why}, so there are no {flag} fields to select; drop {flag} to see it"
            ))),
        }
    }
}

/// What `--json` resolved to.
#[derive(Debug)]
enum Json {
    /// `--json` was absent, or named fields that validated. Carry them into the pipeline.
    Fields(Option<Vec<String>>),
    /// Bare `--json`: the field list has been printed and the command is finished.
    Listed,
}

/// Resolve `--json` against `table`: the validated field list, or the field listing printed.
fn select(globals: &GlobalOpts, table: FieldTable) -> Result<Json> {
    let Some(raw) = globals.json.as_deref() else { return Ok(Json::Fields(None)) };
    let specs = table.selectable(globals)?;
    match project::resolve(raw, &specs)? {
        Selection::Discover => {
            // stdout, not `--output`: the listing answers a question about the command, and it
            // is what `docs/output.md` (divergence 2) promises.
            let mut out = output::stdout();
            project::write_field_list(&specs, &Term::detect(), &mut out)?;
            out.flush()?;
            Ok(Json::Listed)
        }
        Selection::Fields(f) => Ok(Json::Fields(Some(f))),
    }
}

/// The result of answering the output flags before any request.
pub enum Prepared {
    /// Carry on: this is the command's output channel.
    Ready(Emit),
    /// Bare `--json` printed the field list. The command is finished and must return `Ok(())`
    /// without making a request.
    Listed,
}

/// Where a command's primary output goes.
#[derive(Debug, Clone)]
pub enum Sink {
    /// `--output`'s file, or stdout when it is `None`.
    Output(Option<PathBuf>),
    /// A buffer a test reads back.
    #[cfg(test)]
    Buffer(output::capture::Buffer),
    /// A reader that has gone away (`gea … | head -1`): every write fails with `BrokenPipe`.
    #[cfg(test)]
    ClosedPipe,
}

/// The writer behind [`Sink::ClosedPipe`].
#[cfg(test)]
struct ClosedPipe;

#[cfg(test)]
impl Write for ClosedPipe {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The destination.
enum Dest {
    /// `sink`, opened on the first write and held for the rest of the run: `--output`'s file is
    /// created (truncated) whenever it is opened, so reopening it per write would keep only the
    /// last write. Lazily, so a command that fails before printing leaves an existing file alone.
    /// `secrecy` decides how `--output`'s file is created.
    Lazy { sink: Sink, open: Option<Box<dyn Write>>, secrecy: output::Secrecy },
}

impl Dest {
    fn shared(sink: Sink) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self::Lazy { sink, open: None, secrecy: output::Secrecy::Plain }))
    }

    /// The terminal output written here is drawn for, on a command running on `console`: the
    /// pipe's plain form for `--output`'s file (see [`output::Dest::drawn_for`]), and `console`
    /// for stdout or a test's buffer.
    /// Whether what is written here really reaches a terminal
    /// ([`output::reaches_a_terminal`]), whatever `GEA_FORCE_TTY` says; a test's buffer is a
    /// terminal when `console` is one.
    fn reaches_a_terminal(&self, console: &Term) -> bool {
        let Self::Lazy { sink, .. } = self;
        match sink {
            Sink::Output(path) => {
                let _ = console; // a real destination is asked, not the console
                output::reaches_a_terminal(&output::dest_for(path.as_deref()))
            }
            #[cfg(test)]
            Sink::Buffer(_) | Sink::ClosedPipe => console.tty,
        }
    }

    /// Whether what is written here lands in a regular file (`> out.txt`, or `--output`
    /// naming one), which gets the exact bytes whatever terminal it is drawn for; a test's
    /// buffer is not one.
    fn is_a_file(&self) -> bool {
        let Self::Lazy { sink, .. } = self;
        match sink {
            Sink::Output(Some(path)) => std::fs::metadata(path).is_ok_and(|m| m.is_file()),
            Sink::Output(None) => output::tty::stream_is_a_file(output::Stream::current()),
            #[cfg(test)]
            Sink::Buffer(_) | Sink::ClosedPipe => false,
        }
    }

    fn drawn_for(&self, console: &Term) -> Term {
        let Self::Lazy { sink, .. } = self;
        match sink {
            Sink::Output(path) => output::dest_for(path.as_deref()).drawn_for(console),
            #[cfg(test)]
            Sink::Buffer(_) | Sink::ClosedPipe => *console,
        }
    }
}

/// One command's output channel: the compiled `--json`/`--jq`/`--template` triad, the terminal
/// description, and somewhere to write.
pub struct Emit {
    /// What the output is drawn for: [`Emit::console`], or a pipe when it goes to a file.
    term: Term,
    /// The terminal the command runs on, which the stderr notes are for.
    console: Term,
    /// Shared, not copied: a compiled filter and template are large, an `Emit` is moved around by
    /// value, and a document [`held`] for a plan's one array is printed through this triad.
    triad: Rc<Triad>,
    /// The flag that asked for machine output, as typed, for a refusal to name.
    machine_flag: &'static str,
    /// Shared with the documents [`held`] for a plan's one array, which are printed here after
    /// the last target.
    dest: Rc<RefCell<Dest>>,
    /// Whether [`Emit::record`] has written a record yet, so `--csv` writes its header once.
    streaming: bool,
    /// Whether [`Emit::bind`] (or [`Emit::to`]) has said what the output is drawn for. Writing
    /// before then would draw for a pipe whatever the terminal, skipping the filter a terminal
    /// gets: a debug build refuses it.
    bound: bool,
}

impl Emit {
    /// Answer the output flags for a command whose `--json` selects from `table`.
    ///
    /// Call this **first**, before the runtime exists. A bare `--json` prints the field list and
    /// returns [`Prepared::Listed`]; an unknown field, a bad `--jq` and a bad `--template` are
    /// usage errors here rather than after a request (or a mutation). The result writes to
    /// `--output` or stdout; [`Emit::bind`] gives it the terminal.
    pub fn prepare(globals: &GlobalOpts, table: FieldTable) -> Result<Prepared> {
        let triad = match table {
            FieldTable::Ignored => Triad::default(),
            FieldTable::Prose(why) if globals.json.is_none() && globals.wants_machine_output() => {
                return Err(usage(format!(
                    "{why}, so {} has nothing to work on; drop it",
                    globals.machine_flag()
                )));
            }
            FieldTable::Op(_)
            | FieldTable::Model(_)
            | FieldTable::Local(_)
            | FieldTable::None(_)
            | FieldTable::Prose(_) => match select(globals, table)? {
                Json::Listed => return Ok(Prepared::Listed),
                Json::Fields(fields) => Triad::compile(globals, fields)?,
            },
        };
        Ok(Prepared::Ready(Emit {
            // Until `bind`: the plainest form, so nothing styled reaches an unknown destination.
            term: Term::piped(),
            console: Term::piped(),
            triad: Rc::new(triad),
            machine_flag: globals.machine_flag(),
            dest: Dest::shared(Sink::Output(globals.output.clone())),
            streaming: false,
            bound: false,
        }))
    }

    /// The output channel of a command that never looks at the output flags
    /// ([`FieldTable::Ignored`]): its human output goes to `--output` or stdout, and nothing is
    /// listed or refused. For a leaf whose output is a confirmation or a generated text.
    ///
    /// Bound from the start to the process's terminal (with `--color` applied), so its output is
    /// drawn, and filtered, for where it goes; [`Emit::bind`] still overrides that.
    pub fn plain(globals: &GlobalOpts) -> Self {
        Emit {
            term: Term::piped(),
            console: Term::piped(),
            triad: Rc::default(),
            machine_flag: globals.machine_flag(),
            dest: Dest::shared(Sink::Output(globals.output.clone())),
            streaming: false,
            bound: false,
        }
        .bind(&crate::runtime::term_without_runtime(globals, None, None))
    }

    /// Attach the terminal the command runs on (`rt.term()`). The human view is drawn for it on
    /// stdout, and as for a pipe in `--output`'s file.
    #[must_use]
    pub fn bind(mut self, term: &Term) -> Self {
        self.console = *term;
        self.term = self.dest.borrow().drawn_for(term);
        self.bound = true;
        self
    }

    /// This command prints a credential (a token, a session): `--output`'s file is created
    /// readable by its owner alone (see [`output::Secrecy::Secret`]). Call it before the first
    /// write.
    #[must_use]
    pub fn secret(self) -> Self {
        {
            let Dest::Lazy { secrecy, .. } = &mut *self.dest.borrow_mut();
            *secrecy = output::Secrecy::Secret;
        }
        self
    }

    /// Open the destination now rather than on the first write: for a command whose answer is
    /// made on the server (a token minted, a session created), so a `--output` that cannot be
    /// written stops it before the server does anything, rather than after, with the answer
    /// gone. For a secret this opens (or creates) the file and makes it private, or refuses one
    /// someone else owns; it is emptied only once the answer is written.
    ///
    /// Not under a dry run: the request it guards is withheld, so the destination is left
    /// exactly as it is (not created, not narrowed, not recorded as written) for the report.
    pub fn open_now(&mut self) -> Result<()> {
        if crate::session::dry_run().is_some() {
            return Ok(());
        }
        open(&mut self.dest.borrow_mut()).map(|_| ())
    }

    /// Write somewhere other than `--output`/stdout: a test's `Sink::Buffer`.
    #[must_use]
    pub fn to(mut self, sink: Sink) -> Self {
        self.dest = Dest::shared(sink);
        self.term = self.dest.borrow().drawn_for(&self.console);
        self.bound = true;
        self
    }
}

impl Emit {
    /// The terminal the output is drawn for: the one the command runs on, or a pipe when the
    /// output goes to `--output`'s file. Draw anything this command prints with it, never with
    /// `rt.term()`, so a file gets what a pipe would.
    pub fn term(&self) -> &Term {
        &self.term
    }

    /// The terminal the command runs on, whatever `--output` names: for what goes to stderr or
    /// to the person at it (a note, a prompt), never for what is printed.
    pub fn console(&self) -> &Term {
        &self.console
    }

    /// True when the caller asked for machine-readable output, so the human view is skipped.
    ///
    /// All three flags, not just `--json`: a command that checked only `--json` would print the
    /// human table *and* the filtered document for `--jq`.
    pub fn machine(&self) -> bool {
        self.triad.is_explicit()
    }

    /// Whether machine output will show the top-level `field` (always, under a bare `--jq` or
    /// `--template`; never for the human view). Lets a command skip asking the server for a part
    /// of the answer it costs to compute and nobody will see.
    pub fn selects(&self, field: &str) -> bool {
        self.triad.selects(field)
    }

    /// A new [`Table`] carrying this command's terminal description.
    pub fn table(&self) -> Table {
        Table::new(&self.term)
    }

    /// Emit one document: through the pipeline if machine output was asked for, otherwise as the
    /// table `human` fills.
    pub fn one<T: Serialize + ?Sized>(
        &mut self,
        value: &T,
        human: impl FnOnce(&mut Table),
    ) -> Result<()> {
        if self.machine() {
            return self.json(value);
        }
        let mut table = self.table();
        human(&mut table);
        self.write_table(&table)
    }

    /// [`Emit::one`] for a human view that is already formatted text (a detail view, a status
    /// line), written as it is.
    pub fn one_text<T: Serialize + ?Sized>(
        &mut self,
        value: &T,
        human: impl FnOnce(&Term) -> String,
    ) -> Result<()> {
        if self.machine() {
            return self.json(value);
        }
        let text = human(&self.term);
        self.write_human(&text)
    }

    /// [`Emit::one`] for a view the command assembled itself as a [`Value`].
    pub fn value(&mut self, value: Value, human: impl FnOnce(&mut Table)) -> Result<()> {
        if self.machine() {
            return self.render_machine(value);
        }
        let mut table = self.table();
        human(&mut table);
        self.write_table(&table)
    }

    /// Emit a collection: the array under machine output, otherwise the table `human` fills
    /// with the banner `shown` asks for.
    ///
    /// An empty collection is **exit 0**: `[]` under `--json`, and for a human the note `shown`
    /// carries on stderr. `if gea mirror list; then` tests reachability, not emptiness.
    pub fn list<T: Serialize>(
        &mut self,
        items: &[T],
        shown: Shown<'_>,
        human: impl FnOnce(&mut Table),
    ) -> Result<()> {
        if self.machine() {
            return self.json(items);
        }
        self.human_list(items.len(), shown, human)
    }

    /// [`Emit::list`] for a collection the command holds as the API's own array.
    pub fn list_value(
        &mut self,
        value: Value,
        count: usize,
        shown: Shown<'_>,
        human: impl FnOnce(&mut Table),
    ) -> Result<()> {
        if self.machine() {
            return self.render_machine(value);
        }
        self.human_list(count, shown, human)
    }

    fn human_list(
        &mut self,
        count: usize,
        shown: Shown<'_>,
        human: impl FnOnce(&mut Table),
    ) -> Result<()> {
        if count == 0
            && let Empty::Note(message) = &shown.empty
        {
            return self.empty(message);
        }
        let mut table = self.table();
        human(&mut table);
        if let Some(text) = shown.banner(count, &self.term) {
            table.banner(text);
        }
        self.write_table(&table)?;
        if count == 0
            && let Empty::Table(message) = &shown.empty
        {
            note(&self.console, message);
        }
        Ok(())
    }

    /// Emit one object: the document under machine output, otherwise an aligned label/value
    /// block — a headerless [`Table`], so it pads on a terminal and is TSV in a pipe.
    ///
    /// Each value is a [`Cell`](output::table::Cell), so each says whether it is a name, prose
    /// or what gea drew; the labels are gea's own words.
    pub fn detail(&mut self, value: Value, rows: Vec<(String, output::table::Cell)>) -> Result<()> {
        self.value(value, |table| {
            for (label, v) in rows {
                table.row([output::table::Cell::name(label), v]);
            }
        })
    }

    /// [`Emit::detail`] for a view whose every value is a name (an id, a login, a URL): the
    /// call site's way of saying none of them is prose.
    pub fn detail_names(&mut self, value: Value, rows: Vec<(String, String)>) -> Result<()> {
        let rows = rows.into_iter().map(|(k, v)| (k, output::table::Cell::name(v))).collect();
        self.detail(value, rows)
    }

    /// The machine path on its own: for a document with no human view (`mirror add` reports
    /// its result on stderr), or a response that has no sensible table (an array of strings).
    pub fn json<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        let value = serde_json::to_value(value).map_err(|e| {
            // A generated model that will not serialise is a codegen bug, not user error, and
            // saying so beats a bare serde message.
            usage(format!("could not serialise the response for output: {e}"))
        })?;
        self.render_machine(value)
    }

    /// One item of an open-ended stream (a watch), written and flushed at once.
    ///
    /// Under machine output it is one compact JSON object per line (`--json` fields and `--jq` /
    /// `--template` applied per item), or one CSV row under `--csv` with the header before the
    /// first; otherwise the human line `human` returns, with a newline added. Nothing is
    /// buffered beyond the item, so a reader sees each one as it happens, and `--output`'s file
    /// receives every record of the run.
    pub fn record<T: Serialize + ?Sized>(
        &mut self,
        item: &T,
        human: impl FnOnce(&Term) -> String,
    ) -> Result<()> {
        if !self.machine() {
            let line = human(&self.term);
            return self.write_human(&format!("{line}\n"));
        }
        let value = super::to_value(item)?;
        let header = if std::mem::replace(&mut self.streaming, true) {
            output::csv::Header::Skip
        } else {
            output::csv::Header::Write
        };
        self.triad.render_record(value, &self.term, header, &mut open(&mut self.dest.borrow_mut())?)
    }

    /// One line of prose on stdout (a URL, `✓ created board …`), with a newline added.
    ///
    /// Refused under `--json`/`--jq`/`--template`: prose is not a document a filter can work on,
    /// and a filter that silently did nothing would read as success.
    pub fn line(&mut self, text: &str) -> Result<()> {
        if self.machine() {
            return Err(usage(format!(
                "this command prints a message, not a document, so {} has nothing to work on; \
                 drop it",
                self.machine_flag
            )));
        }
        self.write_human(&format!("{text}\n"))
    }

    /// Text that is not a JSON document (a page's markdown, a report), written **verbatim** into
    /// a pipe or a file, and [made inert](output::table::inert) on a terminal, where a leading
    /// byte-order mark is [dropped](output::table::without_bom).
    ///
    /// No newline is added: log text already ends with one, and a byte appended to a file
    /// someone redirected would corrupt a byte-for-byte comparison. Refused under machine
    /// output, like [`Emit::line`].
    pub fn text(&mut self, body: &str) -> Result<()> {
        self.render_text(|out| out.write_all(body.as_bytes()))
    }

    /// [`Emit::text`] for a renderer that writes into an [`std::io::Write`] (a man page, a
    /// completion script, a multi-section report) rather than returning a string.
    pub fn render_text(
        &mut self,
        render: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
    ) -> Result<()> {
        self.plain_text(true, render)
    }

    /// [`Emit::render_text`] for text the command has already made safe for the terminal in its
    /// own way, because it lets the user ask for the escape sequences in it
    /// (`--allow-escape-sequences` on a diff or a job log). Written as it is everywhere.
    pub fn render_screened(
        &mut self,
        render: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
    ) -> Result<()> {
        self.plain_text(false, render)
    }

    /// A credential (a token, an exported session): written exactly into a pipe or a file,
    /// which a program reads byte for byte, with nothing added; and on a terminal, which a
    /// person reads and which would act on an escape sequence in it, through the human-view
    /// filter and ended with a newline. Every credential printer goes through here, so they
    /// write the same bytes; whether it is a terminal is where the text really goes
    /// ([`Emit::term`], drawn for the destination).
    ///
    /// An empty credential is refused: it is the server's mistake, and writing nothing would
    /// leave `--output`'s file holding the previous one while the command reported success.
    pub fn credential(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Err(gitea_core::Error::new(gitea_core::ErrorKind::Decode {
                pointer: String::new(),
                expected: "a credential, but the server's answer held an empty one".to_owned(),
                body_excerpt: String::new(),
            }));
        }
        // Where the bytes really go decides, not a forced terminal: a pipe or a file always gets
        // the exact bytes.
        let terminal = self.term.tty && self.dest.borrow().reaches_a_terminal(&self.term);
        if terminal { self.text(&format!("{text}\n")) } else { self.screened(text) }
    }

    /// [`Emit::render_screened`] for a string.
    pub fn screened(&mut self, body: &str) -> Result<()> {
        self.render_screened(|out| out.write_all(body.as_bytes()))
    }

    fn plain_text(
        &mut self,
        guard: bool,
        render: impl FnOnce(&mut dyn Write) -> std::io::Result<()>,
    ) -> Result<()> {
        debug_assert!(self.bound, "an Emit wrote before it was bound to a terminal");
        if self.machine() {
            return Err(usage(format!(
                "this command returns plain text, so {} has nothing to work on; drop it",
                self.machine_flag
            )));
        }
        // The destination decides. A regular file gets the exact bytes, whatever terminal it is
        // drawn for (an archive saved with `> f` under `GEA_FORCE_TTY`). Otherwise a terminal,
        // forced (`| less -R`) or real, gets the text decoded and filtered, so nothing a server
        // planted acts on it; a plain pipe gets the exact bytes.
        if guard && self.term.tty && !self.dest.borrow().is_a_file() {
            let mut bytes = Vec::new();
            render(&mut bytes)?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            return self.write_human(output::table::without_bom(&text));
        }
        let mut dest = self.dest.borrow_mut();
        let out = open(&mut dest)?;
        render(out)?;
        out.flush()?;
        Ok(())
    }

    /// An empty answer (no topics, a page past the end, an empty script): `message` on stderr,
    /// terminal only, and nothing printed, as [`Emit::nothing`].
    pub fn empty(&mut self, message: &str) -> Result<()> {
        note(&self.console, message);
        self.nothing()
    }

    /// Print nothing, for a command whose answer is empty and that has said why on stderr.
    ///
    /// Still opens the destination: `--output`'s file must hold this run's empty answer, not
    /// what an earlier run left there for a script to read as this one's.
    pub fn nothing(&mut self) -> Result<()> {
        self.write_bytes(b"")
    }

    /// A one-line confirmation or hint, on stderr, terminal only.
    ///
    /// stderr because stdout is the machine channel: `gea topic add rust --json topics | jq`
    /// must not receive prose. Terminal only because a script does not read it.
    pub fn done(&self, message: &str) {
        note(&self.console, message);
    }

    /// The pipeline half: the document through the compiled triad to the destination, or, while
    /// a plan acts on several targets, [`held`] to be printed with the others as one array.
    fn render_machine(&mut self, value: Value) -> Result<()> {
        debug_assert!(self.bound, "an Emit wrote before it was bound to a terminal");
        let Some(value) = held::offer(value, self) else { return Ok(()) };
        self.triad.render(value, &self.term, &mut open(&mut self.dest.borrow_mut())?)
    }

    fn write_table(&mut self, table: &Table) -> Result<()> {
        self.write_human(&table.render_to_string())
    }

    /// A human view, [made inert](output::table::inert): whatever server text a renderer let
    /// through raw cannot retitle the window, move the cursor or reach the clipboard (on the
    /// terminal, or on the `less -R` a pipe leads to). An SGR or OSC 8 in it can still style the
    /// text: those are stopped where the text is rendered, by `Table::row` and the defang
    /// helpers, not here.
    fn write_human(&mut self, text: &str) -> Result<()> {
        self.write_bytes(output::table::inert(text).as_bytes())
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        debug_assert!(self.bound, "an Emit wrote before it was bound to a terminal");
        let mut dest = self.dest.borrow_mut();
        let out = open(&mut dest)?;
        out.write_all(bytes)?;
        out.flush()?;
        Ok(())
    }
}

/// The writer for `dest`, opened on the first call and reused after: `--output`'s file is
/// created or truncated whenever it is opened (see [`output::open_dest`]), so it is opened once
/// per run and several writes keep all.
fn open(dest: &mut Dest) -> Result<&mut dyn Write> {
    match dest {
        Dest::Lazy { open: Some(out), .. } => Ok(out.as_mut()),
        Dest::Lazy { sink, open: open @ None, secrecy } => {
            let writer: Box<dyn Write> = match sink {
                Sink::Output(path) => {
                    output::open_dest_as(&output::dest_for(path.as_deref()), *secrecy)?
                }
                #[cfg(test)]
                Sink::Buffer(buf) => Box::new(buf.clone()),
                #[cfg(test)]
                Sink::ClosedPipe => Box::new(ClosedPipe),
            };
            Ok(open.insert(writer).as_mut())
        }
    }
}

/// The documents a command acting on several targets prints as **one** array.
///
/// Each target's step prints through [`Emit`] exactly as it does for a single target, so no
/// group words its output twice; while a [`Plan`](super::targets::Plan) runs over several
/// targets, the machine path holds each document here instead, and the plan prints them, in
/// order, as one array through the same `--json`/`--jq`/`--template`/`--csv` pipeline once the
/// last target is done. A script reads one JSON document, as it does from a list, rather than
/// one per target. With one target nothing is held: the document is printed as it always was.
pub(super) mod held {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gitea_core::error::Result;
    use serde_json::Value;

    use super::{Dest, Emit, Triad, open};
    use crate::output::Term;

    /// The documents held for one destination, with the triad and terminal to print them by.
    struct Batch {
        term: Term,
        triad: Rc<Triad>,
        dest: Rc<RefCell<Dest>>,
        docs: Vec<Value>,
    }

    thread_local! {
        /// `Some` while a plan over several targets runs: what it has held so far.
        static HELD: RefCell<Option<Vec<Batch>>> = const { RefCell::new(None) };
    }

    /// Holding, from [`hold`] until [`Holding::print`]; dropped unprinted, what was held is
    /// discarded rather than left for a later command.
    #[must_use = "the held documents are printed by `print`"]
    pub(in crate::cmd::support) struct Holding {
        /// False for a plan inside another's: the outer one prints.
        owner: bool,
    }

    /// Start holding the documents [`Emit`] would print.
    pub(in crate::cmd::support) fn hold() -> Holding {
        let owner = HELD.with(|h| {
            let mut h = h.borrow_mut();
            let fresh = h.is_none();
            if fresh {
                *h = Some(Vec::new());
            }
            fresh
        });
        Holding { owner }
    }

    impl Holding {
        /// Print what was held, one array per destination, and stop holding. Nothing at all
        /// when no target printed a document (every one failed, or the command prints none).
        pub(in crate::cmd::support) fn print(self) -> Result<()> {
            if !self.owner {
                return Ok(());
            }
            let batches = HELD.with(|h| h.borrow_mut().take()).unwrap_or_default();
            for Batch { term, triad, dest, docs } in batches {
                triad.render(Value::Array(docs), &term, &mut open(&mut dest.borrow_mut())?)?;
            }
            Ok(())
        }
    }

    impl Drop for Holding {
        fn drop(&mut self) {
            if self.owner {
                HELD.with(|h| h.borrow_mut().take());
            }
        }
    }

    /// `value`, back to be printed now, or `None` once it is held.
    pub(super) fn offer(value: Value, emit: &Emit) -> Option<Value> {
        HELD.with(|h| {
            let mut h = h.borrow_mut();
            let Some(batches) = h.as_mut() else { return Some(value) };
            match batches.iter_mut().find(|b| Rc::ptr_eq(&b.dest, &emit.dest)) {
                Some(batch) => batch.docs.push(value),
                None => batches.push(Batch {
                    term: emit.term,
                    triad: Rc::clone(&emit.triad),
                    dest: Rc::clone(&emit.dest),
                    docs: vec![value],
                }),
            }
            None
        })
    }
}

/// How a list states its size on a terminal, and what an empty one prints.
#[derive(Debug, Clone)]
pub struct Shown<'a> {
    noun: &'a str,
    total: Option<u64>,
    banner: Banner,
    empty: Empty,
}

/// Which `Showing …` banner a list carries; see [`super::page::truncation_banner`] for why
/// there are two.
#[derive(Debug, Clone, Copy)]
enum Banner {
    /// `Showing N noun` (or `N of M`) whenever the list is shown on a terminal.
    Count,
    /// `Showing N of M noun` only when the list is incomplete.
    Truncated,
}

/// What an empty list prints for a human.
#[derive(Debug, Clone)]
enum Empty {
    /// Nothing on stdout; this note on stderr.
    Note(String),
    /// The table anyway (its header, on a terminal), then this note on stderr.
    Table(String),
}

impl<'a> Shown<'a> {
    /// `Showing N noun` on a terminal, and for an empty list nothing on stdout and `no noun` on
    /// stderr.
    pub fn counted(noun: &'a str) -> Self {
        Self { noun, total: None, banner: Banner::Count, empty: Empty::Note(format!("no {noun}")) }
    }

    /// `Showing N of M noun` only when the list is incomplete, and for an empty list the table
    /// header followed by `no noun found`.
    pub fn truncated(noun: &'a str) -> Self {
        Self {
            noun,
            total: None,
            banner: Banner::Truncated,
            empty: Empty::Table(format!("no {noun} found")),
        }
    }

    /// The collection's whole size, when the server said (`x-total-count`, `total_count`).
    #[must_use]
    pub fn total(mut self, total: Option<u64>) -> Self {
        self.total = total;
        self
    }

    /// An empty `--page N` past the end says `page N is empty`, not that nothing matches; any
    /// other empty list keeps what it says. For a list drained through `window` itself rather
    /// than [`super::page::fetch`], which does this already.
    #[must_use]
    pub fn paged(self, window: super::Window) -> Self {
        match window.skips() {
            true => {
                let note = window.empty_note(self.total, String::new());
                self.when_empty(note)
            }
            false => self,
        }
    }

    /// What an empty list says instead: nothing on stdout, and `message` on stderr. A message
    /// that names the next step (`gea mirror add <address>`) beats `no mirrors`.
    #[must_use]
    pub fn when_empty(mut self, message: impl Into<String>) -> Self {
        self.empty = Empty::Note(message.into());
        self
    }

    fn banner(&self, count: usize, term: &Term) -> Option<String> {
        match self.banner {
            Banner::Count => term.tty.then(|| banner(count, self.total, self.noun)),
            Banner::Truncated => truncation_banner(
                count,
                self.total.and_then(|t| usize::try_from(t).ok()),
                self.noun,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::output::table::Cell;
    use gitea_core::error::ErrorKind;
    use serde_json::json;

    use super::*;
    use crate::output::FieldKind;

    const LOCAL: &[FieldSpec] = &[
        FieldSpec { name: "host", kind: FieldKind::Str, doc: "the host" },
        FieldSpec { name: "user", kind: FieldKind::Str, doc: "who" },
    ];

    fn globals(json: Option<&str>) -> GlobalOpts {
        GlobalOpts { json: json.map(str::to_owned), ..GlobalOpts::default() }
    }

    /// An `Emit` for `table` over a fresh buffer, as a command would have it after `bind`.
    fn ready(g: &GlobalOpts, table: FieldTable, term: &Term) -> (Emit, output::capture::Buffer) {
        let Prepared::Ready(emit) = Emit::prepare(g, table).expect("output flags resolve") else {
            panic!("bare --json is not under test here")
        };
        let buf = output::capture::Buffer::default();
        (emit.bind(term).to(Sink::Buffer(buf.clone())), buf)
    }

    fn orgs(term: &Term, g: &GlobalOpts) -> String {
        let (mut e, buf) = ready(g, FieldTable::Op("orgGetAll"), term);
        let value = json!([{"username": "acme", "visibility": "public"}]);
        e.list_value(value, 1, Shown::truncated("organizations").total(Some(4)), |t| {
            t.headers(["NAME", "VISIBILITY"]);
            t.row([Cell::name("acme"), Cell::name("public")]);
        })
        .unwrap();
        buf.text()
    }

    fn records(g: &GlobalOpts, term: &Term) -> String {
        let (mut e, buf) = ready(g, FieldTable::Local(LOCAL), term);
        for (host, user) in [("a.example", "ada"), ("b.example", "bob")] {
            e.record(&json!({"host": host, "user": user}), |_| format!("{user}@{host}")).unwrap();
        }
        buf.text()
    }

    /// A watch's consumer reads line by line, so even on a terminal a record is one line, never
    /// the pretty-printed document `--json` gives a whole result.
    #[test]
    fn record_writes_one_compact_line_per_item_under_json() {
        let out = records(&globals(Some("user")), &Term::tty(80));
        assert_eq!(out, "{\"user\":\"ada\"}\n{\"user\":\"bob\"}\n");
    }

    #[test]
    fn record_writes_the_csv_header_once() {
        let g = GlobalOpts {
            json: Some("user,host".into()),
            encoding: output::Encoding::Csv,
            ..GlobalOpts::default()
        };
        assert_eq!(records(&g, &Term::piped()), "user,host\nada,a.example\nbob,b.example\n");
    }

    #[test]
    fn record_applies_jq_per_item() {
        let g = GlobalOpts { jq: Some(".user".into()), ..GlobalOpts::default() };
        assert_eq!(records(&g, &Term::piped()), "ada\nbob\n");
    }

    #[test]
    fn record_ends_each_template_result_with_a_newline() {
        let g = GlobalOpts { template: Some("{{.user}}".into()), ..GlobalOpts::default() };
        assert_eq!(records(&g, &Term::piped()), "ada\nbob\n");
        let g = GlobalOpts { template: Some("{{.user}}\n".into()), ..GlobalOpts::default() };
        assert_eq!(records(&g, &Term::piped()), "ada\nbob\n", "no second newline");
        // A template that prints nothing for a record prints no blank line for it.
        let g = GlobalOpts {
            template: Some("{{if .host}}{{.user}}{{end}}".into()),
            ..GlobalOpts::default()
        };
        let (mut e, buf) = ready(&g, FieldTable::Local(LOCAL), &Term::piped());
        e.record(&json!({"host": "a.example", "user": "ada"}), |_| String::new()).unwrap();
        e.record(&json!({"host": "", "user": "nobody"}), |_| String::new()).unwrap();
        e.record(&json!({"host": "b.example", "user": "bob"}), |_| String::new()).unwrap();
        assert_eq!(buf.text(), "ada\nbob\n");
    }

    #[test]
    fn record_human_lines_are_flushed_in_order() {
        assert_eq!(records(&globals(None), &Term::piped()), "ada@a.example\nbob@b.example\n");
    }

    /// Bug this prevents: `--json nosuchfield` reaching the network and failing at the server,
    /// or bare `--json` on a typed operation being treated as a usage error.
    #[test]
    fn bare_json_lists_named_fields_validate_and_a_missing_table_is_refused() {
        let captured = output::capture::install();
        let listed = Emit::prepare(&globals(Some("")), FieldTable::Op("repoListHooks"));
        output::capture::release();
        assert!(matches!(listed, Ok(Prepared::Listed)));
        assert!(captured.text().lines().any(|l| l == "events"), "{}", captured.text());

        let named = globals(Some("id,active"));
        let Ok(Json::Fields(Some(f))) = select(&named, FieldTable::Op("repoListHooks")) else {
            panic!("named fields should resolve")
        };
        assert_eq!(f, vec!["id".to_owned(), "active".to_owned()]);

        let wrong = Emit::prepare(&globals(Some("activ")), FieldTable::Op("repoListHooks"));
        let Err(e) = wrong else { panic!("an unknown field must be refused") };
        assert!(matches!(&*e.kind, ErrorKind::UnknownJsonField { .. }), "{e:?}");

        // An operation with no typed response must say so and point at `--jq`.
        let Err(e) = Emit::prepare(&globals(Some("")), FieldTable::Op("adminUnadoptedList")) else {
            panic!("no table, no listing")
        };
        assert!(e.to_string().contains("--jq"), "{e}");
    }

    /// Bug this prevents: an op id in one of the command modules being a typo (or renamed by a
    /// spec bump), which would silently turn `--json` into "no selectable fields" for that
    /// command only — an error nobody sees until a user tries the flag.
    #[test]
    fn every_op_id_the_list_groups_name_has_a_field_table() {
        for op_id in [
            "ActionsDispatchWorkflow",
            "GetWorkflowRun",
            "getArtifact",
            "getRepoRunner",
            "getRepoVariable",
            "getRepoVariablesList",
            "getWorkflowJob",
            "issueSearchIssues",
            "notifyGetList",
            "orgGet",
            "orgGetAll",
            "orgGetTeam",
            "orgListMembers",
            "orgListTeamMembers",
            "orgListTeamRepos",
            "orgListTeams",
            "repoGet",
            "repoListActionsSecrets",
            "userCreateToken",
            "userCurrentListGPGKeys",
            "userCurrentListKeys",
            "userCurrentListStarred",
            "userGet",
            "userGetTokens",
        ] {
            assert!(!fields::for_op(op_id).is_empty(), "no field table for {op_id:?}");
        }
    }

    /// Every kind of table validates against its own names.
    #[test]
    fn model_and_local_tables_validate_against_their_own_names() {
        let model = FieldTable::Model(gitea_client::fields::FIELDS_PULL_REQUEST);
        assert!(Emit::prepare(&globals(Some("number,head")), model).is_ok());
        assert_eq!(
            Emit::prepare(&globals(Some("headRefName")), model).err().map(|e| e.exit_code()),
            Some(2)
        );
        assert!(Emit::prepare(&globals(Some("host")), FieldTable::Local(LOCAL)).is_ok());
        assert_eq!(
            Emit::prepare(&globals(Some("hots")), FieldTable::Local(LOCAL))
                .err()
                .map(|e| e.exit_code()),
            Some(2)
        );
    }

    /// Bug this prevents: bare `--json` on a command with no JSON document printing an empty
    /// listing, which reads as "this resource has no fields" rather than "wrong flag".
    #[test]
    fn a_command_with_no_document_says_why_and_still_takes_jq_when_it_has_one() {
        let none = FieldTable::None("`wiki view` prints the page's markdown");
        let Err(e) = Emit::prepare(&globals(Some("")), none) else { panic!("refused") };
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("markdown"), "{e}");
        let jq = GlobalOpts { jq: Some(".".into()), ..GlobalOpts::default() };
        assert!(Emit::prepare(&jq, none).is_ok());

        // Prose refuses all three, before anything is sent.
        let prose = FieldTable::Prose("`project create` prints a confirmation");
        let Err(e) = Emit::prepare(&jq, prose) else { panic!("refused") };
        assert!(e.to_string().contains("--jq"), "{e}");
        assert!(Emit::prepare(&globals(Some("id")), prose).is_err());
        assert!(Emit::prepare(&GlobalOpts::default(), prose).is_ok());
    }

    /// A leaf that never looked at the output flags keeps not looking: no listing, no refusal,
    /// and the human view.
    #[test]
    fn an_ignored_table_neither_lists_nor_refuses() {
        let (e, _) = ready(&globals(Some("")), FieldTable::Ignored, &Term::piped());
        assert!(!e.machine());
        let bad_jq = GlobalOpts { jq: Some(".[".into()), ..GlobalOpts::default() };
        assert!(Emit::prepare(&bad_jq, FieldTable::Ignored).is_ok());
    }

    /// A typo in `--jq` is a usage error before any request, not after a mutation.
    #[test]
    fn a_bad_filter_fails_at_prepare() {
        let g = GlobalOpts { jq: Some(".[".into()), ..GlobalOpts::default() };
        assert_eq!(
            Emit::prepare(&g, FieldTable::Op("orgGetAll")).err().map(|e| e.exit_code()),
            Some(2)
        );
    }

    /// The truncation banner is a terminal-only, "there is more than this" hint. In a pipe it
    /// would be a bogus first record for `cut -f1`.
    #[test]
    fn the_truncation_banner_appears_only_on_a_terminal_and_only_when_truncated() {
        let out = orgs(&Term::tty(80), &GlobalOpts::default());
        assert!(out.starts_with("Showing 1 of 4 organizations\n"), "{out}");
        assert!(!orgs(&Term::piped(), &GlobalOpts::default()).contains("Showing"));
    }

    /// The counted banner states the size whenever a terminal sees the list.
    #[test]
    fn the_counted_banner_states_the_size_on_a_terminal() {
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::Ignored, &Term::tty(80));
        e.list(&[1, 2], Shown::counted("entries"), |t| {
            t.row([Cell::name("1")]);
            t.row([Cell::name("2")]);
        })
        .unwrap();
        assert!(buf.text().starts_with("Showing 2 entries\n"), "{}", buf.text());
    }

    /// **Security.** Bug this prevents: an `Emit::plain` that was never bound drawing for a
    /// pipe whatever the terminal, so `auth export --web --force` on a terminal skipped the
    /// filter a credential gets there. A plain Emit is bound to the process's terminal from the
    /// start, and one that writes before it is bound fails in a debug build.
    #[test]
    fn a_plain_emit_is_drawn_for_the_process_terminal() {
        crate::runtime::testing::draw_for(Term::tty(80));
        let e = Emit::plain(&GlobalOpts::default());
        assert!(e.term().tty, "an unbound Emit::plain drew for a pipe");
    }

    /// **Security.** Bug this prevents: a credential the server sent written raw to a terminal,
    /// where an escape sequence in it would act. A credential is written exactly into a pipe or
    /// a file, which a program reads, and filtered on a terminal, which a person reads.
    #[test]
    fn a_credential_is_exact_in_a_pipe_and_filtered_on_a_terminal() {
        let g = GlobalOpts::default();
        // The newline is the printer's, added on a terminal only: every credential printer
        // writes the same bytes into a pipe, the credential and nothing else.
        let token = "ab\x1b]0;x\x07cd";
        let (mut e, buf) = ready(&g, FieldTable::Ignored, &Term::piped());
        e.credential(token).unwrap();
        assert_eq!(buf.text(), token);
        let (mut e, buf) = ready(&g, FieldTable::Ignored, &Term::tty(80));
        e.credential(token).unwrap();
        assert_eq!(buf.text(), "ab^[]0;x^Gcd\n");
    }

    /// **Security.** Bug this prevents: `GEA_FORCE_TTY=1 gea auth token | cmd` writing the
    /// token filtered and with a newline into the pipe, because a credential's form followed
    /// the forced terminal rather than where the bytes really go. A pipe or a file always gets
    /// the exact bytes.
    #[test]
    fn a_forced_terminal_does_not_change_a_piped_credential() {
        crate::output::tty::testing::streams_are_terminals(false);
        let printed = crate::output::capture::install();
        let mut e = Emit::plain(&GlobalOpts::default()).bind(&Term::tty(80));
        assert!(e.term().tty, "the console is a (forced) terminal");
        let written = e.credential("ab\tcd");
        crate::output::capture::release();
        written.unwrap();
        assert_eq!(printed.text(), "ab\tcd");
    }

    /// Bug this prevents: plain text decided by whether it is valid UTF-8, which is wrong both
    /// ways: one invalid byte let a page's escapes through `GEA_FORCE_TTY=1 gea … | less -R`,
    /// and a valid-UTF-8 binary (a plain `.tar`) was still filtered into a file. The
    /// destination decides: a regular file gets the exact bytes; otherwise a terminal, forced
    /// or real, gets them decoded and filtered; a plain pipe gets the exact bytes.
    #[test]
    fn the_destination_decides_between_exact_bytes_and_filtered_text() {
        crate::output::tty::testing::streams_are_terminals(false);
        let run = |term: Term, to_a_file: bool, body: &'static [u8]| {
            crate::output::tty::testing::stdout_is_a_file(to_a_file);
            let printed = crate::output::capture::install();
            let mut e = Emit::plain(&GlobalOpts::default()).bind(&term);
            let written = e.render_text(|w| w.write_all(body));
            crate::output::capture::release();
            written.unwrap();
            printed.bytes()
        };
        // A forced terminal into a pipe (`| less -R`): an invalid byte does not stop the filter.
        let piped = run(Term::tty(80), false, b"page \xff \x1b]0;x\x07 text");
        assert_eq!(piped, "page \u{fffd} ^[]0;x^G text".as_bytes());
        // A forced terminal into a file: a tar's NULs and its valid-UTF-8 bytes arrive whole.
        let tar: &[u8] = b"ustar\x00\x00name\x1b[0m";
        assert_eq!(run(Term::tty(80), true, tar), tar);
        // A plain pipe: exact bytes.
        assert_eq!(run(Term::piped(), false, b"a\xff\x1b[0m"), b"a\xff\x1b[0m");
    }

    /// Bug this prevents: a server answering with an empty token and gea reporting success
    /// while `--output`'s file still held the previous credential (an empty write never
    /// emptied it) or a script got an empty string. An empty credential is the server's
    /// mistake, and an error.
    #[test]
    fn an_empty_credential_is_refused() {
        let g = GlobalOpts::default();
        let (mut e, buf) = ready(&g, FieldTable::Ignored, &Term::piped());
        let err = e.credential("").unwrap_err();
        let gitea_core::ErrorKind::Decode { expected, .. } = err.kind() else { panic!("{err:?}") };
        assert!(expected.contains("empty"), "{expected}");
        assert_eq!(buf.text(), "");
    }

    /// Bug this prevents: a tab in a detail view's value becoming `^I` in the TSV a script
    /// reads, because the value was defanged as one terminal line before the table saw it. A
    /// value goes in raw and the table decides: a space in a pipe, `^I` on a terminal.
    #[test]
    fn a_fact_with_a_tab_is_a_space_in_a_pipe() {
        let g = GlobalOpts::default();
        let (mut e, buf) = ready(&g, FieldTable::Ignored, &Term::piped());
        e.detail(json!({}), vec![super::super::render::fact_prose("note", "a\tb\x07")]).unwrap();
        assert_eq!(buf.text(), "note\ta b^G\n");
        let (mut e, buf) = ready(&g, FieldTable::Ignored, &Term::tty(80));
        e.detail(json!({}), vec![super::super::render::fact_prose("note", "a\tb")]).unwrap();
        assert!(buf.text().contains("a^Ib"), "{:?}", buf.text());
    }

    /// **Security.** Bug this prevents: a renderer that forgot to defang server text letting
    /// it reprogram the terminal. Every human view is made inert on its way out, a pipe
    /// included (it may lead to `less -R`); text written verbatim stays verbatim in a pipe; and
    /// text a command screened itself, for `--allow-escape-sequences`, is written as it is.
    #[test]
    fn human_output_is_made_inert_on_its_way_out() {
        let hostile = "a\x1b]0;owned\x07b\n";
        let inert = "a^[]0;owned^Gb\n";
        let g = GlobalOpts::default();
        let tty = Term { tty: true, width: 80, color: false, hyperlinks: false };
        let run = |term: &Term, write: &dyn Fn(&mut Emit) -> Result<()>| {
            let (mut e, buf) = ready(&g, FieldTable::Ignored, term);
            write(&mut e).unwrap();
            buf.text()
        };
        for term in [tty, Term::piped()] {
            assert_eq!(run(&term, &|e| e.one_text(&json!({}), |_| hostile.to_owned())), inert);
            assert_eq!(run(&term, &|e| e.line(hostile.trim_end())), inert);
            assert_eq!(run(&term, &|e| e.record(&json!({}), |_| hostile.trim_end().into())), inert);
            let table =
                run(&term, &|e| e.one(&json!({}), |t| _ = t.row([Cell::name(hostile.trim_end())])));
            super::super::testing::assert_inert(&table);
            assert_eq!(run(&term, &|e| e.screened(hostile)), hostile);
        }
        assert_eq!(run(&tty, &|e| e.text(hostile)), inert);
        assert_eq!(run(&Term::piped(), &|e| e.text(hostile)), hostile);
    }

    /// Bug this prevents: a README saved with a byte-order mark printed on a terminal with a
    /// literal `\u{feff}` in front of its first heading, and a Hebrew body's RLM escaped. A
    /// leading BOM is dropped on a terminal only, a body's marks print, and into a pipe the
    /// body is its exact bytes.
    #[test]
    fn a_body_keeps_its_marks_and_loses_its_bom_only_on_a_terminal() {
        let readme = "\u{feff}# proj\n\u{5e9}\u{5dc}\u{5d5}\u{5dd}\u{200f} 1 2\n";
        let g = GlobalOpts::default();
        let tty = Term { tty: true, width: 80, color: false, hyperlinks: false };
        let run = |term: &Term| {
            let (mut e, buf) = ready(&g, FieldTable::Ignored, term);
            e.text(readme).unwrap();
            buf.text()
        };
        assert_eq!(run(&Term::piped()), readme);
        assert_eq!(run(&tty), &readme['\u{feff}'.len_utf8()..]);
    }

    /// Bug this prevents: printing the human table *and* the machine output, which is what
    /// happens when a command checks only `--json` and forgets `--jq`/`--template`.
    #[test]
    fn machine_output_replaces_the_table_for_all_three_flags() {
        assert!(!orgs(&Term::piped(), &globals(Some("username"))).contains("NAME"));
        let g = GlobalOpts { jq: Some(".[].username".to_owned()), ..GlobalOpts::default() };
        assert_eq!(orgs(&Term::piped(), &g), "acme\n");
        let g = GlobalOpts {
            template: Some("{{range .}}{{.username}}{{end}}".to_owned()),
            ..GlobalOpts::default()
        };
        assert_eq!(orgs(&Term::piped(), &g), "acme");
    }

    /// Bug this prevents: an empty result set being an error, or printing a header-only table
    /// into a pipe where it becomes a bogus record.
    #[test]
    fn an_empty_list_is_success_and_writes_nothing_or_an_empty_array() {
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::Ignored, &Term::piped());
        e.list::<Value>(&[], Shown::counted("webhooks").when_empty("none here"), |_| {
            unreachable!("an empty list has no rows")
        })
        .unwrap();
        assert!(buf.text().is_empty(), "{}", buf.text());

        let (mut e, buf) =
            ready(&globals(Some("id")), FieldTable::Op("repoListHooks"), &Term::piped());
        e.list::<Value>(&[], Shown::counted("webhooks"), |_| unreachable!()).unwrap();
        assert_eq!(buf.text(), "[]\n");

        // The truncated form still draws its table, whose header a terminal shows.
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::Ignored, &Term::tty(80));
        e.list::<Value>(&[], Shown::truncated("runs"), |t| {
            t.headers(["ID"]);
        })
        .unwrap();
        assert_eq!(buf.text().trim(), "ID");
    }

    /// A detail view is a headerless table, and the document under machine output.
    #[test]
    fn a_detail_view_is_label_value_rows_or_the_document() {
        let rows = || vec![("name".to_owned(), "acme".to_owned())];
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::Op("orgGet"), &Term::piped());
        e.detail_names(json!({"username": "acme"}), rows()).unwrap();
        assert_eq!(buf.text(), "name\tacme\n");
        let (mut e, buf) =
            ready(&globals(Some("username")), FieldTable::Op("orgGet"), &Term::piped());
        e.detail_names(json!({"username": "acme", "id": 1}), rows()).unwrap();
        assert_eq!(buf.text(), "{\"username\":\"acme\"}\n");
    }

    /// Prose and verbatim text: `line` adds the newline, `text` adds nothing, and both refuse a
    /// machine flag rather than silently ignoring it.
    #[test]
    fn prose_and_text_are_written_as_given_and_refuse_machine_flags() {
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::Ignored, &Term::piped());
        e.line("https://forge.test/o/r").unwrap();
        e.text("log line\nno newline").unwrap();
        assert_eq!(buf.text(), "https://forge.test/o/r\nlog line\nno newline");

        let jq = GlobalOpts { jq: Some(".".into()), ..GlobalOpts::default() };
        let (mut e, buf) = ready(&jq, FieldTable::None("logs are text"), &Term::piped());
        assert_eq!(e.text("x").err().map(|e| e.exit_code()), Some(2));
        assert!(e.line("x").err().is_some_and(|e| e.to_string().contains("--jq")));
        assert!(buf.text().is_empty());
    }

    /// A pre-formatted view is written as rendered for the bound terminal.
    #[test]
    fn a_text_view_is_rendered_for_the_bound_terminal() {
        let (mut e, buf) = ready(&GlobalOpts::default(), FieldTable::Local(LOCAL), &Term::tty(80));
        e.one_text(&json!({"host": "h"}), |term| format!("tty={}\n", term.tty)).unwrap();
        assert_eq!(buf.text(), "tty=true\n");
    }

    /// Bug this prevents: `gea pr diff 5 --output fix.patch` on a colour terminal writing escape
    /// codes `git apply` rejects, and `pr list --output prs.tsv` padded, coloured cells. The file
    /// is drawn for as a pipe; the notes on stderr still follow the terminal.
    #[test]
    fn a_file_is_drawn_for_as_a_pipe_while_notes_follow_the_terminal() {
        let colour = Term { color: true, hyperlinks: true, ..Term::tty(80) };
        let g = GlobalOpts { output: Some(PathBuf::from("never-opened")), ..GlobalOpts::default() };
        let Ok(Prepared::Ready(emit)) = Emit::prepare(&g, FieldTable::Ignored) else {
            panic!("prepared")
        };
        let emit = emit.bind(&colour);
        assert_eq!(*emit.term(), Term::piped());
        assert_eq!(*emit.console(), colour);

        let (on_stdout, _) = ready(&GlobalOpts::default(), FieldTable::Ignored, &colour);
        assert_eq!(*on_stdout.term(), colour);
    }

    /// Bug this prevents: an empty list leaving an old `--output` file in place, so a script reads
    /// yesterday's rows as today's. Both kinds of list replace it, with the same empty file.
    #[test]
    fn an_empty_list_replaces_an_old_output_file() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("out.tsv");
        let g = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        for shown in [Shown::counted("webhooks"), Shown::truncated("runs")] {
            std::fs::write(&path, "stale\trow\n").unwrap();
            let Ok(Prepared::Ready(emit)) = Emit::prepare(&g, FieldTable::Ignored) else {
                panic!("prepared")
            };
            let mut emit = emit.bind(&Term::tty(80));
            emit.list::<Value>(&[], shown.clone(), |t| {
                t.headers(["ID"]);
            })
            .unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "", "{shown:?}");
        }
    }

    /// `--output` receives the command's output, and a second write appends rather than
    /// truncating what the first wrote.
    #[test]
    fn output_names_the_file_and_later_writes_append() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("out.txt");
        let g = GlobalOpts { output: Some(path.clone()), ..GlobalOpts::default() };
        crate::session::begin(&g);
        let Ok(Prepared::Ready(emit)) = Emit::prepare(&g, FieldTable::Ignored) else {
            panic!("prepared")
        };
        let mut emit = emit.bind(&Term::piped());
        emit.line("one").unwrap();
        emit.line("two").unwrap();
        crate::session::begin(&GlobalOpts::default());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
    }
}
