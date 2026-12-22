//! Showing a diff on a terminal: escape sequences defanged, then coloured.
//!
//! Shared by `gea pr diff` and `gea commit diff` (and by every view that prints text a
//! contributor chose, such as a file name or a commit subject, through [`sanitize`]).
//!
//! # Why the sanitising is on by default
//!
//! A diff is *attacker-controlled text*. Anyone who can open a pull request or push a commit
//! chooses its contents, and a terminal interprets what is written to it: an ESC sequence in a
//! hunk can change the window title, switch the character set, hide subsequent output, redefine
//! what the cursor is doing, or in some terminals stuff characters into the input queue. `gh`
//! neutralises them for this reason and it is a security convention rather than a formatting
//! preference, so `gea` matches it: control characters are rendered as caret notation (`^[`), and
//! only `--allow-escape-sequences` turns that off.
//!
//! Tabs, newlines and carriage returns are left alone — a diff of a file containing tabs must still
//! be a diff of a file containing tabs, and those three cannot reprogram a terminal.
//!
//! Colour follows the **global** `--color` flag through [`Term::color`]; no leaf declares its own.
//!
//! # Filters and summaries
//!
//! [`DiffFilterArgs`] (`--path`, `--exclude`, `--name-only`, `--name-status`, `--stat`) is
//! flattened into every diff leaf. [`shown`] splits a unified diff into [`files`], keeps the ones
//! the [`PathFilter`] admits, and prints them, or a [`Summary`] of them, sanitised. One request
//! for the diff serves every shape, so a summary never disagrees with the diff it summarises.

use std::borrow::Cow;

use clap::Args as ClapArgs;

use crate::args::PathGlob;
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::color::{paint, style_by_name};

/// `--path`, `--exclude` and the summary switches, shared by `pr diff` and `commit diff`.
///
/// None of them applies to `--patch`: a patch's per-commit headers cannot be split by file.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct DiffFilterArgs {
    /// Only files matching: a file, a directory/, or a glob such as '*.rs' or 'src/**/mod.rs'.
    /// Repeatable
    #[arg(long = "path", value_name = "PATTERN", conflicts_with = "patch")]
    pub paths: Vec<PathGlob>,

    /// Leave out files matching PATTERN (written like --path). Repeatable
    #[arg(long, value_name = "PATTERN", conflicts_with = "patch")]
    pub exclude: Vec<PathGlob>,

    /// List the changed file names instead of the diff
    #[arg(long, group = "summary", conflicts_with = "patch")]
    pub name_only: bool,

    /// List the changed files with A, M, D, R or C instead of the diff
    #[arg(long, group = "summary", conflicts_with = "patch")]
    pub name_status: bool,

    /// Lines added and removed per file, and the total, instead of the diff
    #[arg(long, group = "summary", conflicts_with = "patch")]
    pub stat: bool,
}

impl DiffFilterArgs {
    /// Which shape of output the switches ask for.
    pub fn summary(&self) -> Summary {
        if self.name_only {
            Summary::NameOnly
        } else if self.name_status {
            Summary::NameStatus
        } else if self.stat {
            Summary::Stat
        } else {
            Summary::Diff
        }
    }

    /// The path filter the flags describe.
    pub fn filter(&self) -> PathFilter {
        PathFilter::new(&self.paths, &self.exclude)
    }
}

/// The diff to print, filtered and summarised as `how` asks, sanitised and (for a diff)
/// coloured. With no filter and no summary it is [`render`] of the whole text, byte for byte.
pub fn shown(diff: &str, how: &DiffFilterArgs, term: &Term, allow_escapes: bool) -> String {
    let filter = how.filter();
    let summary = how.summary();
    if filter.is_empty() && summary == Summary::Diff {
        return render(diff, term, allow_escapes);
    }
    let kept: Vec<FileDiff<'_>> = files(diff).into_iter().filter(|f| filter.keeps(f)).collect();
    match summary {
        Summary::Diff => {
            let text: String = kept.iter().map(|f| f.text).collect();
            render(&text, term, allow_escapes)
        }
        other => summarise(&kept, other, term, allow_escapes),
    }
}

/// How a file changed, as `git diff --name-status` spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
}

impl Change {
    /// The `--name-status` letter.
    pub fn letter(self) -> char {
        match self {
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Modified => 'M',
            Self::Renamed => 'R',
            Self::Copied => 'C',
        }
    }
}

/// One file's section of a unified diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiff<'a> {
    /// The path before the change (the same as `new_path` unless renamed or copied), unquoted.
    pub old_path: Cow<'a, str>,
    /// The path after the change (the old one, for a deleted file), unquoted.
    pub new_path: Cow<'a, str>,
    pub change: Change,
    /// A binary file: no line counts.
    pub binary: bool,
    /// The section, from its `diff --git` line up to the next one.
    pub text: &'a str,
    pub added: usize,
    pub removed: usize,
}

/// Split a unified `git diff` at each `diff --git a/X b/Y`, reading each section's paths, change
/// and line counts. Text before the first header (there is none in a plain diff) is dropped.
pub fn files(diff: &str) -> Vec<FileDiff<'_>> {
    let mut starts: Vec<usize> = Vec::new();
    let mut at = 0;
    for line in diff.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            starts.push(at);
        }
        at += line.len();
    }
    starts
        .iter()
        .enumerate()
        .map(|(i, &start)| {
            let end = starts.get(i + 1).copied().unwrap_or(diff.len());
            section(&diff[start..end])
        })
        .collect()
}

/// One section's paths, change and counts.
fn section(text: &str) -> FileDiff<'_> {
    let mut lines = text.split_inclusive('\n').map(|l| l.trim_end_matches(['\n', '\r']));
    let header = lines.next().unwrap_or_default();
    let (mut old_path, mut new_path) = header_paths(header.trim_start_matches("diff --git "));
    let mut file = FileDiff {
        old_path: old_path.clone(),
        new_path: new_path.clone(),
        change: Change::Modified,
        binary: false,
        text,
        added: 0,
        removed: 0,
    };
    let mut in_hunk = false;
    for line in lines {
        if in_hunk {
            if line.starts_with('+') {
                file.added += 1;
            } else if line.starts_with('-') {
                file.removed += 1;
            }
            continue;
        }
        if line.starts_with("@@") {
            in_hunk = true;
        } else if line.starts_with("new file mode") {
            file.change = Change::Added;
        } else if line.starts_with("deleted file mode") {
            file.change = Change::Deleted;
        } else if let Some(p) = line.strip_prefix("rename from ") {
            file.change = Change::Renamed;
            old_path = unquoted(p);
        } else if let Some(p) = line.strip_prefix("rename to ") {
            new_path = unquoted(p);
        } else if let Some(p) = line.strip_prefix("copy from ") {
            file.change = Change::Copied;
            old_path = unquoted(p);
        } else if let Some(p) = line.strip_prefix("copy to ") {
            new_path = unquoted(p);
        } else if let Some(p) = line.strip_prefix("--- ") {
            let p = marker(p);
            if p != "/dev/null" {
                old_path = strip_side(p, "a/");
            }
        } else if let Some(p) = line.strip_prefix("+++ ") {
            let p = marker(p);
            if p != "/dev/null" {
                new_path = strip_side(p, "b/");
            }
        } else if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            file.binary = true;
        }
    }
    match file.change {
        Change::Added => old_path = new_path.clone(),
        Change::Deleted => new_path = old_path.clone(),
        Change::Modified | Change::Renamed | Change::Copied => {}
    }
    file.old_path = old_path;
    file.new_path = new_path;
    file
}

/// `a/X b/Y` from a `diff --git` header. When both sides name the same path (every change but a
/// rename or copy, whose own lines override this) the split is unambiguous even with spaces in
/// the path; otherwise it is at the first ` b/`.
fn header_paths(rest: &str) -> (Cow<'_, str>, Cow<'_, str>) {
    let rest = rest.trim();
    // A quoted first path (`"a/caf\303\251" "b/caf\303\251"`, or one quoted and one not):
    // each token is read on its own, through git's own unquoting.
    if rest.starts_with('"')
        && let Some((first, second)) = quoted_token(rest)
    {
        return (strip_side(unquoted(first), "a/"), strip_side(unquoted(second.trim()), "b/"));
    }
    if let Some(both) = rest.strip_prefix("a/") {
        if let Some((old, new)) = both.rsplit_once(" \"b/") {
            // `a/plain "b/quoted"`: the second token is quoted.
            let new = unquote_path(&format!("\"b/{new}"));
            return (Cow::Borrowed(old), strip_side(Cow::Owned(new), "b/"));
        }
        // `P b/P`: the path is the first half.
        let half = both.len().saturating_sub(3) / 2;
        if both.is_char_boundary(half)
            && both.get(half..half + 3) == Some(" b/")
            && both[..half] == both[half + 3..]
        {
            return (Cow::Borrowed(&both[..half]), Cow::Borrowed(&both[half + 3..]));
        }
        if let Some((old, new)) = both.split_once(" b/") {
            return (Cow::Borrowed(old), Cow::Borrowed(new));
        }
    }
    (unquoted(rest), unquoted(rest))
}

/// The leading `"..."` token of `text` (escapes honoured) and what follows it.
fn quoted_token(text: &str) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (i, c) in text.char_indices().skip(1) {
        match c {
            '\\' if !escaped => escaped = true,
            '"' if !escaped => return Some((&text[..=i], &text[i + 1..])),
            _ => escaped = false,
        }
    }
    None
}

/// A `---`/`+++` path through [`marker_path`], borrowed when it needs nothing done.
fn marker(p: &str) -> Cow<'_, str> {
    if p.ends_with('\t') || p.starts_with('"') {
        Cow::Owned(marker_path(p))
    } else {
        Cow::Borrowed(p)
    }
}

/// A path as git wrote it, unquoted with [`unquote_path`] when quoted, borrowed otherwise.
fn unquoted(p: &str) -> Cow<'_, str> {
    if p.starts_with('"') { Cow::Owned(unquote_path(p)) } else { Cow::Borrowed(p) }
}

fn strip_side<'a>(p: Cow<'a, str>, side: &str) -> Cow<'a, str> {
    match p {
        Cow::Borrowed(b) => Cow::Borrowed(b.strip_prefix(side).unwrap_or(b)),
        Cow::Owned(o) => Cow::Owned(o.strip_prefix(side).map(str::to_owned).unwrap_or(o)),
    }
}

/// `--path` and `--exclude`: a file is kept when either of its paths matches a `--path` (or
/// there is none) and neither matches an `--exclude`. An exclusion wins.
#[derive(Debug, Clone, Default)]
pub struct PathFilter {
    include: Vec<PathGlob>,
    exclude: Vec<PathGlob>,
}

impl PathFilter {
    pub fn new(include: &[PathGlob], exclude: &[PathGlob]) -> Self {
        Self { include: include.to_vec(), exclude: exclude.to_vec() }
    }

    /// Whether the filter keeps everything.
    pub fn is_empty(&self) -> bool {
        self.include.is_empty() && self.exclude.is_empty()
    }

    pub fn keeps(&self, f: &FileDiff<'_>) -> bool {
        let hits = |globs: &[PathGlob]| {
            globs.iter().any(|g| g.matches(&f.old_path) || g.matches(&f.new_path))
        };
        (self.include.is_empty() || hits(&self.include)) && !hits(&self.exclude)
    }
}

/// What to print instead of the diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Summary {
    /// The diff itself.
    Diff,
    /// One path per line.
    NameOnly,
    /// `M<TAB>path`, and `R<TAB>old<TAB>new` for a rename or copy.
    NameStatus,
    /// `git diff --stat`: ` path | 12 +++---`, then the totals.
    Stat,
}

/// The widest a `--stat` bar grows; longer changes are scaled down to it.
const STAT_BAR: usize = 40;

/// `files` summarised as `how` asks, sanitised: each path as one line ([`sanitize_line`]), so a
/// path cannot forge a row or a column. ([`Summary::Diff`] is [`shown`]'s, and here gives the
/// files' text unrendered.)
pub fn summarise(files: &[FileDiff<'_>], how: Summary, term: &Term, allow_escapes: bool) -> String {
    let path = |p: &str| sanitize_line(p, allow_escapes);
    match how {
        Summary::Diff => {
            sanitize_for(&files.iter().map(|f| f.text).collect::<String>(), term, allow_escapes)
        }
        Summary::NameOnly => files.iter().map(|f| format!("{}\n", path(&f.new_path))).collect(),
        Summary::NameStatus => files.iter().map(|f| name_status(f, &path)).collect(),
        Summary::Stat => stat(files, term, allow_escapes),
    }
}

fn name_status(f: &FileDiff<'_>, path: &dyn Fn(&str) -> String) -> String {
    match f.change {
        Change::Renamed | Change::Copied => {
            format!("{}\t{}\t{}\n", f.change.letter(), path(&f.old_path), path(&f.new_path))
        }
        Change::Added | Change::Deleted | Change::Modified => {
            format!("{}\t{}\n", f.change.letter(), path(&f.new_path))
        }
    }
}

/// `git diff --stat`'s shape: one row per file, names padded to one column, counts right-aligned,
/// a bar of `+` and `-` scaled to at most [`STAT_BAR`], then ` N files changed, …`.
fn stat(files: &[FileDiff<'_>], term: &Term, allow_escapes: bool) -> String {
    // Nothing changed (or nothing left after the filters): git prints no totals line either.
    if files.is_empty() {
        return String::new();
    }
    let names: Vec<String> = files
        .iter()
        .map(|f| {
            let name = match f.change {
                Change::Renamed | Change::Copied => format!("{} => {}", f.old_path, f.new_path),
                Change::Added | Change::Deleted | Change::Modified => f.new_path.to_string(),
            };
            sanitize_line(&name, allow_escapes)
        })
        .collect();
    let name_width = names.iter().map(|n| unicode_width::UnicodeWidthStr::width(n.as_str())).max();
    let name_width = name_width.unwrap_or(0);
    let most = files.iter().map(|f| f.added + f.removed).max().unwrap_or(0);
    // Wide enough for the largest count, and for `Bin` when a binary file is listed.
    let bin = if files.iter().any(|f| f.binary) { "Bin".len() } else { 0 };
    let count_width = most.to_string().len().max(bin);
    let add = style_by_name("green").unwrap_or_default();
    let remove = style_by_name("red").unwrap_or_default();
    let mut out = String::new();
    for (f, name) in files.iter().zip(&names) {
        let pad = name_width - unicode_width::UnicodeWidthStr::width(name.as_str());
        out.push_str(&format!(" {name}{} | ", " ".repeat(pad)));
        if f.binary {
            out.push_str(&format!("{:>count_width$}\n", "Bin"));
            continue;
        }
        let total = f.added + f.removed;
        let (plus, minus) = scaled(f.added, f.removed, most);
        out.push_str(&format!("{total:>count_width$}"));
        if total > 0 {
            out.push(' ');
            out.push_str(&paint(term, add, &"+".repeat(plus)));
            out.push_str(&paint(term, remove, &"-".repeat(minus)));
        }
        out.push('\n');
    }
    out.push_str(&totals(files));
    out
}

/// A file's bar, scaled so the largest change in the set is [`STAT_BAR`] wide; a non-zero side
/// never rounds away to nothing.
fn scaled(added: usize, removed: usize, most: usize) -> (usize, usize) {
    if most <= STAT_BAR {
        return (added, removed);
    }
    let scale = |n: usize| if n == 0 { 0 } else { (n * STAT_BAR / most).max(1) };
    (scale(added), scale(removed))
}

/// ` 3 files changed, 10 insertions(+), 2 deletions(-)`, leaving out a zero side as git does,
/// and, as git does, naming both at zero when nothing was added or removed (a pure rename).
fn totals(files: &[FileDiff<'_>]) -> String {
    let plural =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let added: usize = files.iter().map(|f| f.added).sum();
    let removed: usize = files.iter().map(|f| f.removed).sum();
    let mut line = format!(" {}", plural(files.len(), "file changed", "files changed"));
    if added > 0 || removed == 0 {
        line.push_str(&format!(", {}", plural(added, "insertion(+)", "insertions(+)")));
    }
    if removed > 0 || added == 0 {
        line.push_str(&format!(", {}", plural(removed, "deletion(-)", "deletions(-)")));
    }
    line.push('\n');
    line
}

/// Sanitise, then colourise if colour is on.
///
/// In that order, deliberately: colourising first and sanitising afterwards would mangle the SGR
/// codes we had just added.
pub fn render(diff: &str, term: &Term, allow_escapes: bool) -> String {
    let safe = sanitize_for(diff, term, allow_escapes);
    if !term.color {
        return safe;
    }
    let add = style_by_name("green").unwrap_or_default();
    let remove = style_by_name("red").unwrap_or_default();
    let meta = style_by_name("cyan").unwrap_or_default();
    let mut out = String::with_capacity(safe.len() + safe.len() / 8);
    for line in safe.split_inclusive('\n') {
        // `+++`/`---` before `+`/`-`: a file header starts with the same character as an added
        // or removed line, and testing it second would colour every header as a hunk line.
        let meta_line = line.starts_with("+++")
            || line.starts_with("---")
            || line.starts_with("@@")
            || line.starts_with("diff ")
            || line.starts_with("index ");
        let style = if meta_line {
            Some(meta)
        } else if line.starts_with('+') {
            Some(add)
        } else if line.starts_with('-') {
            Some(remove)
        } else {
            None
        };
        match style {
            // Painting the line *without* its newline, so the reset lands before the break rather
            // than after it — a coloured newline leaves the background set for the next line in
            // some terminals.
            Some(s) => {
                let (text, tail) = line.split_at(line.trim_end_matches('\n').len());
                out.push_str(&paint(term, s, text));
                out.push_str(tail);
            }
            None => out.push_str(line),
        }
    }
    out
}

/// Which of the server's two renderings of a change is wanted: `--patch` or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    /// A unified diff, for reading.
    Diff,
    /// A `git format-patch` mail, for `git am`.
    Patch,
}

impl DiffKind {
    /// `Patch` when `--patch` was given.
    pub fn from_patch_flag(patch: bool) -> Self {
        if patch { Self::Patch } else { Self::Diff }
    }

    /// The `{diffType}` the `.diff`/`.patch` routes take.
    pub fn route(self) -> &'static str {
        match self {
            Self::Diff => "diff",
            Self::Patch => "patch",
        }
    }
}

/// Where a diff or patch leaf's output really goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dest {
    /// A terminal, really: `GEA_FORCE_TTY` asks for terminal layout and does not make a pipe one.
    Terminal,
    /// A pipe or a redirect.
    Pipe,
    /// The file `--output` named.
    File,
}

impl Dest {
    /// Where this run's output goes: `--output`'s file, else whatever stdout really is. An
    /// `--output` naming a terminal (`/dev/tty`, `/dev/stdout` in one) is a terminal: what a
    /// contributor chose reaches it defanged.
    pub fn of(globals: &GlobalOpts) -> Self {
        if let Some(path) = &globals.output {
            if crate::output::tty::path_is_terminal(path) { Self::Terminal } else { Self::File }
        } else if crate::output::tty::stdout_is_terminal() {
            Self::Terminal
        } else {
            Self::Pipe
        }
    }
}

/// What a diff or patch leaf prints, from the body exactly as the server sent it. `how` is the
/// leaf's `--path`, `--exclude` and summary flags, which apply to a diff ([`shown`]); clap
/// refuses them beside `--patch`.
///
/// * A patch saved with `--output`, or any patch under `--allow-escape-sequences`, is those
///   bytes, untouched: not decoded (a file in Latin-1 must keep its bytes), defanged or coloured.
///   It is input for `git am`, and one with U+FFFD for a byte, `^L` for a form feed, or colour
///   codes on its lines no longer applies. A file has no terminal to reprogram, and the flag is
///   the user saying the bytes are wanted.
/// * A patch in a pipe is defanged like a diff, because a pipe so often ends on a terminal
///   (`| cat`, `| less -r`) that what a contributor planted in it would reach one; but never
///   coloured, even when colour is forced, because what reads it may be `git am`.
/// * A diff saved with `--output` is defanged but never coloured, whatever the terminal the
///   command ran in would have shown: a file is not a terminal, and `git apply` reads it.
/// * Anything else is [`render`]'s view, which keeps colour in a pipe only when forced.
///
/// Everything but the verbatim patch is shown text, decoded lossily first: a byte that is not
/// UTF-8 is one replacement character on a screen or in a defanged file.
pub fn for_output<'a>(
    body: &'a [u8],
    how: &DiffFilterArgs,
    term: &Term,
    kind: DiffKind,
    dest: Dest,
    allow_escapes: bool,
) -> Cow<'a, [u8]> {
    let filtered = |term: &Term| {
        Cow::Owned(shown(&String::from_utf8_lossy(body), how, term, allow_escapes).into_bytes())
    };
    match (kind, dest) {
        (DiffKind::Patch, Dest::File) => Cow::Borrowed(body),
        (DiffKind::Patch, Dest::Pipe | Dest::Terminal) if allow_escapes => Cow::Borrowed(body),
        // Read by a program: defanged, but never coloured, whatever colour was forced, and
        // drawn as for a pipe, which keeps every carriage return.
        (DiffKind::Diff, Dest::File) | (DiffKind::Patch, Dest::Pipe) => {
            filtered(&Term { color: false, tty: false, ..*term })
        }
        (DiffKind::Diff, Dest::Pipe) => filtered(&Term { tty: false, ..*term }),
        // A terminal, drawn for as one: `term` is the console, which may be a pipe when the
        // terminal is `--output`'s (`--output /dev/tty | …`).
        (DiffKind::Patch | DiffKind::Diff, Dest::Terminal) => {
            filtered(&Term { tty: true, ..*term })
        }
    }
}

/// Replace control characters with caret notation, unless `allow` (the user passed
/// `--allow-escape-sequences`): [`crate::output::table::defang_block`], which says what survives.
pub fn sanitize(text: &str, allow: bool) -> String {
    if allow { text.to_owned() } else { crate::output::table::defang_block(text) }
}

/// [`sanitize`] for a diff drawn for `term`: on a terminal a lone `\r` is shown as `^M`, since
/// it would overwrite the line it ends; anything else (a pipe, a file) keeps it, because a lone
/// `\r` is content `git apply` must see ([`crate::output::table::defang_block_for_pipe`]).
pub fn sanitize_for(text: &str, term: &Term, allow: bool) -> String {
    match (allow, term.tty) {
        (true, _) => text.to_owned(),
        (false, true) => crate::output::table::defang_block(text),
        (false, false) => crate::output::table::defang_block_for_pipe(text),
    }
}

/// [`sanitize`] for a value printed as one line (a file name, a path): `\t`, `\n` and `\r` become
/// caret notation too ([`crate::output::table::defang_line`]), so a name cannot forge a line or a
/// column of its own.
pub fn sanitize_line(text: &str, allow: bool) -> String {
    if allow { text.to_owned() } else { crate::output::table::defang_line(text) }
}

/// The path of a `---`/`+++` line, as git writes it after the marker: exactly one trailing tab
/// taken off (git ends the line with one when the path has a space), then [`unquote_path`].
pub fn marker_path(raw: &str) -> String {
    unquote_path(raw.strip_suffix('\t').unwrap_or(raw))
}

/// A path as git writes it in a diff header, unquoted.
///
/// git wraps a path with unusual bytes in double quotes and C-escapes it (`core.quotePath`):
/// `"caf\303\251.txt"` is `café.txt`, and `\t`, `\n`, `\"`, `\\` are what they say. An unquoted
/// path is returned as it is. Bytes that do not form UTF-8 are replaced, never dropped.
pub fn unquote_path(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) else {
        return raw.to_owned();
    };
    let mut bytes = Vec::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next() {
            Some('n') => bytes.push(b'\n'),
            Some('t') => bytes.push(b'\t'),
            Some('r') => bytes.push(b'\r'),
            Some('a') => bytes.push(0x07),
            Some('b') => bytes.push(0x08),
            Some('f') => bytes.push(0x0c),
            Some('v') => bytes.push(0x0b),
            Some(d @ '0'..='7') => {
                let mut value = d.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    match chars.peek().and_then(|n| n.to_digit(8)) {
                        Some(next) => {
                            value = value * 8 + next;
                            chars.next();
                        }
                        None => break,
                    }
                }
                bytes.push(u8::try_from(value).unwrap_or(u8::MAX));
            }
            Some(other) => {
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
            None => bytes.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--stat` over nothing (every file filtered out) prints nothing, as `git diff --stat`
    /// does, not a `0 files changed` line.
    #[test]
    fn a_stat_of_no_files_is_empty() {
        assert_eq!(summarise(&[], Summary::Stat, &Term::piped(), false), "");
    }

    /// **The security test.** A pull request's diff is text an untrusted contributor chose, and a
    /// terminal executes escape sequences written to it — window title, character set, hidden
    /// output. `gh` neutralises them; so must we, by default and without being asked.
    #[test]
    fn escape_sequences_are_neutralised_by_default() {
        let hostile = "+\x1b]0;you have been owned\x07\n+\x1b[2Jcleared\n";
        let safe = sanitize(hostile, false);
        assert!(!safe.contains('\x1b'), "{safe:?}");
        assert!(!safe.contains('\x07'), "{safe:?}");
        assert!(safe.contains("^["), "the sequence is still legible: {safe:?}");
        // The text itself is untouched, so the reader can still see what was attempted.
        assert!(safe.contains("you have been owned"), "{safe:?}");
    }

    /// The opt-out has to actually opt out, or somebody piping to a tool that wants the raw bytes
    /// has no way through.
    #[test]
    fn allow_escape_sequences_passes_them_through() {
        let hostile = "+\x1b[31mred\x1b[0m\n";
        assert_eq!(sanitize(hostile, true), hostile);
    }

    /// Bug this prevents: sanitising tabs, which turns every indented line of a diff into `^I` and
    /// makes the output useless for the ordinary case in order to defend against the rare one.
    #[test]
    fn tabs_newlines_and_carriage_returns_survive() {
        let ordinary = "+\tindented\r\n-\tremoved\n";
        assert_eq!(sanitize(ordinary, false), ordinary);
    }

    #[test]
    fn del_and_c1_have_a_spelling_too() {
        assert_eq!(sanitize("a\x7fb", false), "a^?b");
        assert_eq!(sanitize("a\u{9b}b", false), "a\\u{9b}b");
    }

    /// Bug this prevents: `gea commit diff REF --patch --output x.patch` writing `^L` for a form
    /// feed and `^[` for an ESC byte, or U+FFFD for a Latin-1 byte, so `git am x.patch` rejected
    /// the hunk whose context no longer matched the file. A patch saved with `--output`, or any
    /// patch under `--allow-escape-sequences`, keeps its bytes; colour forced on (`CLICOLOR_FORCE=1`,
    /// `--color always`) must not reach it. A diff saved with `--output` is defanged and
    /// uncoloured.
    #[test]
    fn a_patch_keeps_its_bytes_only_in_a_file_or_when_asked() {
        let patch: &[u8] = b"+\x0cpage caf\xe9\n-gone\n";
        let coloured = Term { tty: true, width: 80, color: true, hyperlinks: false };
        assert_eq!(
            &*for_output(
                patch,
                &DiffFilterArgs::default(),
                &coloured,
                DiffKind::Patch,
                Dest::File,
                false
            ),
            patch
        );
        for dest in [Dest::Pipe, Dest::Terminal, Dest::File] {
            assert_eq!(
                &*for_output(
                    patch,
                    &DiffFilterArgs::default(),
                    &coloured,
                    DiffKind::Patch,
                    dest,
                    true
                ),
                patch,
                "asked for, {dest:?}"
            );
        }
        let text = |dest, kind| {
            String::from_utf8(
                for_output(patch, &DiffFilterArgs::default(), &coloured, kind, dest, false)
                    .into_owned(),
            )
            .expect("shown text is UTF-8")
        };
        let shown = text(Dest::Terminal, DiffKind::Patch);
        assert!(shown.contains("^L") && shown.contains("\x1b[") && shown.contains('\u{fffd}'));
        let piped = text(Dest::Pipe, DiffKind::Diff);
        assert!(piped.contains("^L"), "a diff stays defanged in a pipe: {piped:?}");
        let saved = text(Dest::File, DiffKind::Diff);
        assert!(saved.contains("^L") && !saved.contains('\x1b'), "{saved:?}");
    }

    /// **Security.** Bug this prevents: `gea pr diff 5 --patch | cat` (or `| less -r`) writing the
    /// escape sequences a contributor planted in the pull request straight to the terminal at the
    /// end of the pipe. A pipe so often ends on one that a patch in it is defanged like a diff.
    #[test]
    fn a_patch_in_a_pipe_is_defanged_like_a_diff() {
        let hostile: &[u8] = b"+\x1b]0;owned\x07\n+\x1b[2Jcleared\n";
        let piped = for_output(
            hostile,
            &DiffFilterArgs::default(),
            &Term::piped(),
            DiffKind::Patch,
            Dest::Pipe,
            false,
        );
        let piped = String::from_utf8(piped.into_owned()).expect("shown text is UTF-8");
        assert!(!piped.contains('\x1b') && !piped.contains('\x07'), "{piped:?}");
        assert!(piped.contains("^[") && piped.contains("owned"), "{piped:?}");
    }

    /// **Security.** Bug this prevents: `gea pr diff 5 --output /dev/tty | …` (stdout piped,
    /// `--output` a terminal) drawing the diff for the piped console, which keeps a lone `\r`,
    /// so a contributor's carriage return overwrote a line on the terminal it reached. A
    /// terminal destination is drawn for as one, whatever the console is.
    #[test]
    fn a_terminal_output_is_drawn_for_as_a_terminal() {
        let how = DiffFilterArgs::default();
        for kind in [DiffKind::Diff, DiffKind::Patch] {
            let out =
                for_output(b"+fake\rreal\n", &how, &Term::piped(), kind, Dest::Terminal, false);
            let out = String::from_utf8(out.into_owned()).unwrap();
            assert!(out.contains("^M") && !out.contains('\r'), "{out:?}");
        }
    }

    /// Bug this prevents: colour forced into a pipe (`--color always`, `CLICOLOR_FORCE=1`)
    /// painting a piped patch's lines, which `git am` then rejects. Defanged, never coloured.
    #[test]
    fn a_piped_patch_is_never_coloured() {
        let coloured = Term { tty: false, width: 80, color: true, hyperlinks: false };
        let how = DiffFilterArgs::default();
        let piped =
            for_output(b"+added\n-removed\n", &how, &coloured, DiffKind::Patch, Dest::Pipe, false);
        assert_eq!(&*piped, b"+added\n-removed\n");
        let diff = for_output(b"+added\n", &how, &coloured, DiffKind::Diff, Dest::Pipe, false);
        assert!(diff.contains(&0x1b), "a diff keeps forced colour in a pipe");
    }

    /// Bug this prevents: colourising before sanitising, which would strip the SGR codes we just
    /// added and produce a diff spelled `^[[32m+ added`.
    #[test]
    fn colour_is_applied_after_sanitising_not_before() {
        let term = Term { tty: true, width: 80, color: true, hyperlinks: false };
        let out = render("+added\n-removed\n", &term, false);
        assert!(out.contains("\x1b["), "colour was requested: {out:?}");
        assert!(!out.contains("^["), "our own escapes must not be caret-escaped: {out:?}");

        // ...and with colour off there are no escapes at all.
        let plain = render("+added\n", &Term::tty(80), false);
        assert_eq!(plain, "+added\n");
    }

    /// git's C-quoting, octal UTF-8 bytes included, comes back as the path it names.
    #[test]
    fn quoted_paths_are_unquoted() {
        assert_eq!(unquote_path(r#""caf\303\251.txt""#), "café.txt");
        assert_eq!(unquote_path(r#""a\tb\"c\\d""#), "a\tb\"c\\d");
        assert_eq!(unquote_path("plain name.txt"), "plain name.txt");
        assert_eq!(unquote_path(r#""\377""#), "\u{fffd}", "not UTF-8: replaced, not dropped");
    }

    /// git ends a `---`/`+++` path that has a space with one tab; only that one is removed.
    #[test]
    fn marker_paths_lose_one_trailing_tab() {
        assert_eq!(marker_path("b/with space.txt\t"), "b/with space.txt");
        assert_eq!(marker_path("b/tab\t\t"), "b/tab\t", "only one");
        assert_eq!(marker_path("\"b/caf\\303\\251 x.txt\"\t"), "b/café x.txt");
        assert_eq!(marker_path("b/plain"), "b/plain");
    }

    /// A diff touching five files, one of each kind `files` must tell apart.
    const MIXED: &str = "\
diff --git a/src/a.rs b/src/a.rs
index 1..2 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,2 +1,3 @@
 keep
-old
+new
+more
diff --git a/docs/new.md b/docs/new.md
new file mode 100644
index 0..1
--- /dev/null
+++ b/docs/new.md
@@ -0,0 +1 @@
+hello
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 1..0
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/old name.txt b/new name.txt
similarity index 90%
rename from old name.txt
rename to new name.txt
diff --git a/logo.png b/logo.png
index 1..2 100644
Binary files a/logo.png and b/logo.png differ
diff --git a/with space.txt b/with space.txt
--- a/with space.txt\t
+++ b/with space.txt\t
@@ -1 +1 @@
--- a line that looks like a header
+++ and one more
";

    fn summary<'a>(f: &'a FileDiff<'_>) -> (&'a str, &'a str, Change, bool, usize, usize) {
        (&f.old_path, &f.new_path, f.change, f.binary, f.added, f.removed)
    }

    #[test]
    fn files_reads_paths_changes_and_counts_of_every_kind() {
        let all = files(MIXED);
        let got: Vec<_> = all.iter().map(summary).collect();
        assert_eq!(
            got,
            [
                ("src/a.rs", "src/a.rs", Change::Modified, false, 2, 1),
                ("docs/new.md", "docs/new.md", Change::Added, false, 1, 0),
                ("gone.txt", "gone.txt", Change::Deleted, false, 0, 1),
                ("old name.txt", "new name.txt", Change::Renamed, false, 0, 0),
                ("logo.png", "logo.png", Change::Modified, true, 0, 0),
                // `---`/`+++` inside a hunk are lines, not headers.
                ("with space.txt", "with space.txt", Change::Modified, false, 1, 1),
            ]
        );
        assert_eq!(all.iter().map(|f| f.text).collect::<String>(), MIXED, "sections tile the diff");
        assert!(all[1].text.starts_with("diff --git a/docs/new.md"));
    }

    fn filter(paths: &[&str], exclude: &[&str]) -> PathFilter {
        let parse = |v: &[&str]| v.iter().map(|p| p.parse().unwrap()).collect::<Vec<PathGlob>>();
        PathFilter::new(&parse(paths), &parse(exclude))
    }

    fn kept(f: &PathFilter) -> Vec<String> {
        files(MIXED).into_iter().filter(|d| f.keeps(d)).map(|d| d.new_path.into_owned()).collect()
    }

    /// Brace alternatives written as directories, in `--path` and in `--exclude`.
    #[test]
    fn brace_directory_alternatives_filter_both_ways() {
        assert_eq!(kept(&filter(&["{docs/,src/}"], &[])), ["src/a.rs", "docs/new.md"]);
        let all = kept(&filter(&[], &[]));
        let rest = kept(&filter(&[], &["{docs/,src/}"]));
        assert_eq!(rest.len(), all.len() - 2, "{rest:?}");
        assert!(!rest.iter().any(|p| p.starts_with("docs/") || p.starts_with("src/")), "{rest:?}");
        assert_eq!(kept(&filter(&[], &["{target/,vendor/}"])), all, "nothing under either");
    }

    #[test]
    fn path_filter_matches_file_dir_and_glob() {
        assert_eq!(kept(&filter(&["src/a.rs"], &[])), ["src/a.rs"]);
        assert_eq!(kept(&filter(&["docs/"], &[])), ["docs/new.md"]);
        assert_eq!(kept(&filter(&["*.txt"], &[])), ["gone.txt", "new name.txt", "with space.txt"]);
        // A rename is kept for a match on either side.
        assert_eq!(kept(&filter(&["old name.txt"], &[])), ["new name.txt"]);
        assert_eq!(kept(&filter(&[], &[])).len(), 6);
    }

    #[test]
    fn exclude_wins_over_path() {
        assert_eq!(kept(&filter(&["*.txt"], &["gone.txt"])), ["new name.txt", "with space.txt"]);
        assert_eq!(kept(&filter(&[], &["*.txt", "docs/", "*.png"])), ["src/a.rs"]);
    }

    #[test]
    fn name_only_and_name_status_list_what_is_kept() {
        let all = files(MIXED);
        let term = Term::piped();
        assert_eq!(
            summarise(&all[..4], Summary::NameOnly, &term, false),
            "src/a.rs\ndocs/new.md\ngone.txt\nnew name.txt\n"
        );
        assert_eq!(
            summarise(&all[..4], Summary::NameStatus, &term, false),
            "M\tsrc/a.rs\nA\tdocs/new.md\nD\tgone.txt\nR\told name.txt\tnew name.txt\n"
        );
    }

    /// `git diff --stat`'s layout: names padded to one column, counts right-aligned, a bar, and
    /// a totals line that leaves out a zero side.
    #[test]
    fn stat_totals_match_git_stat_shape() {
        let out = summarise(&files(MIXED), Summary::Stat, &Term::piped(), false);
        insta::assert_snapshot!(out);
        let only_added = summarise(&files(MIXED)[1..2], Summary::Stat, &Term::piped(), false);
        assert!(only_added.ends_with(" 1 file changed, 1 insertion(+)\n"), "{only_added}");
        // Nothing added or removed (a pure rename): git names both sides, at zero.
        let renamed = &files(MIXED)[3..4];
        assert_eq!((renamed[0].added, renamed[0].removed), (0, 0));
        let out = summarise(renamed, Summary::Stat, &Term::piped(), false);
        assert!(out.ends_with(" 1 file changed, 0 insertions(+), 0 deletions(-)\n"), "{out}");
    }

    #[test]
    fn a_large_change_scales_its_bar() {
        assert_eq!(scaled(30, 10, 40), (30, 10));
        assert_eq!(scaled(400, 0, 400), (STAT_BAR, 0));
        assert_eq!(scaled(1, 399, 400), (1, 39), "a non-zero side never rounds away");
    }

    /// A file name is contributor text too.
    #[test]
    fn summaries_are_sanitised() {
        let hostile = "diff --git a/x\x1b[2J b/x\x1b[2J\n--- a/x\x1b[2J\n+++ b/x\x1b[2J\n";
        for how in [Summary::NameOnly, Summary::NameStatus, Summary::Stat] {
            let out = summarise(&files(hostile), how, &Term::piped(), false);
            assert!(!out.contains('\x1b') && out.contains("^["), "{how:?}: {out:?}");
        }
    }

    /// No filter and no summary: the diff exactly as before.
    #[test]
    fn unfiltered_is_the_whole_diff_unchanged() {
        assert_eq!(shown(MIXED, &DiffFilterArgs::default(), &Term::piped(), false), MIXED);
        let how =
            DiffFilterArgs { paths: vec!["src/".parse().unwrap()], ..DiffFilterArgs::default() };
        assert_eq!(shown(MIXED, &how, &Term::piped(), false), files(MIXED)[0].text);
    }

    /// Each quoted token of a `diff --git` header is read on its own and unquoted, octal UTF-8
    /// included, whether one side or both are quoted.
    #[test]
    fn quoted_header_paths_are_read_token_by_token() {
        let both = "\"a/caf\\303\\251 x.txt\" \"b/caf\\303\\251 x.txt\"";
        let (old, new) = header_paths(both);
        assert_eq!((old.as_ref(), new.as_ref()), ("café x.txt", "café x.txt"));
        let (old, new) = header_paths("\"a/old\\tname\" b/new name");
        assert_eq!((old.as_ref(), new.as_ref()), ("old\tname", "new name"));
        let (old, new) = header_paths("a/plain \"b/caf\\303\\251\"");
        assert_eq!((old.as_ref(), new.as_ref()), ("plain", "café"));
        let (old, new) = header_paths("a/src/x.rs b/src/x.rs");
        assert_eq!((old.as_ref(), new.as_ref()), ("src/x.rs", "src/x.rs"));
    }

    /// A quoted path with a space, as git writes it: quoted, then the tab.
    #[test]
    fn a_quoted_marker_path_with_a_space_is_read_whole() {
        let diff = "diff --git \"a/caf\\303\\251 x.txt\" \"b/caf\\303\\251 x.txt\"\n\
                    --- \"a/caf\\303\\251 x.txt\"\t\n\
                    +++ \"b/caf\\303\\251 x.txt\"\t\n\
                    @@ -1 +1 @@\n-a\n+b\n";
        let f = &files(diff)[0];
        assert_eq!((f.old_path.as_ref(), f.new_path.as_ref()), ("café x.txt", "café x.txt"));
    }
}
