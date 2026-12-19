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

use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::color::{paint, style_by_name};

/// Sanitise, then colourise if colour is on.
///
/// In that order, deliberately: colourising first and sanitising afterwards would mangle the SGR
/// codes we had just added.
pub fn render(diff: &str, term: &Term, allow_escapes: bool) -> String {
    let safe = sanitize(diff, allow_escapes);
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

/// What a diff or patch leaf prints.
///
/// * A patch going anywhere but a terminal is the text as the client decoded it, neither
///   defanged nor coloured: it is input for `git am`, and one whose form feeds had become `^L`,
///   or whose lines carried colour codes, no longer applies. There is no terminal for it to
///   reprogram.
/// * A diff saved with `--output` is defanged but never coloured, whatever the terminal the
///   command ran in would have shown: a file is not a terminal, and `git apply` reads it.
/// * Anything else is [`render`]'s view. A diff stays defanged in a pipe, because a pipe so often
///   ends in a pager or a log read on a terminal, and keeps colour there only when forced.
pub fn for_output(
    text: &str,
    term: &Term,
    kind: DiffKind,
    dest: Dest,
    allow_escapes: bool,
) -> String {
    match (kind, dest) {
        (DiffKind::Patch, Dest::Pipe | Dest::File) => text.to_owned(),
        (DiffKind::Diff, Dest::File) => {
            render(text, &Term { color: false, ..*term }, allow_escapes)
        }
        (DiffKind::Patch | DiffKind::Diff, Dest::Terminal) | (DiffKind::Diff, Dest::Pipe) => {
            render(text, term, allow_escapes)
        }
    }
}

/// Replace control characters with caret notation, unless `allow` (the user passed
/// `--allow-escape-sequences`): [`crate::output::table::defang_block`], which says what survives.
pub fn sanitize(text: &str, allow: bool) -> String {
    if allow { text.to_owned() } else { crate::output::table::defang_block(text) }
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

    /// Bug this prevents: `gea commit diff REF --patch > x.patch` writing `^L` for a form feed
    /// and `^[` for an ESC byte, so `git am x.patch` rejected the hunk whose context no longer
    /// matched the file. A patch off a terminal keeps its bytes; on one, and a diff anywhere,
    /// is still defanged unless asked.
    /// Colour forced into a pipe (`CLICOLOR_FORCE=1`, `--color always`) or a terminal writing to
    /// `--output` must not reach a patch; a diff saved with `--output` is defanged and uncoloured.
    #[test]
    fn only_a_patch_off_a_terminal_keeps_its_bytes() {
        let patch = "+\x0cpage\n-gone\n";
        let coloured = Term { tty: true, width: 80, color: true, hyperlinks: false };
        for dest in [Dest::Pipe, Dest::File] {
            assert_eq!(
                for_output(patch, &coloured, DiffKind::Patch, dest, false),
                patch,
                "{dest:?}"
            );
        }
        let shown = for_output(patch, &coloured, DiffKind::Patch, Dest::Terminal, false);
        assert!(shown.contains("^L") && shown.contains("\x1b["), "{shown:?}");
        let piped = for_output(patch, &coloured, DiffKind::Diff, Dest::Pipe, false);
        assert!(piped.contains("^L"), "a diff stays defanged in a pipe: {piped:?}");
        let saved = for_output(patch, &coloured, DiffKind::Diff, Dest::File, false);
        assert!(saved.contains("^L") && !saved.contains('\x1b'), "{saved:?}");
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
}
