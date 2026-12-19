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

/// Whether a diff or patch is printed with its escape sequences as they are: when the user passed
/// `--allow-escape-sequences`, and for a `--patch` written anywhere but a terminal.
///
/// A patch off a terminal is a file for `git am`, and one whose form feeds had become `^L` no
/// longer applies; there is no terminal for it to reprogram. A diff stays defanged in a pipe too,
/// because a pipe so often ends in a pager or a log someone reads on a terminal.
pub fn keeps_escapes(allow: bool, patch: bool, term: &Term) -> bool {
    allow || (patch && !term.tty)
}

/// Replace control characters with caret notation, unless `allow` (the user passed
/// `--allow-escape-sequences`): [`crate::output::table::defang_block`], which says what survives.
pub fn sanitize(text: &str, allow: bool) -> String {
    if allow { text.to_owned() } else { crate::output::table::defang_block(text) }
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
    #[test]
    fn only_a_patch_off_a_terminal_keeps_its_escapes() {
        let (pipe, tty) = (Term::piped(), Term::tty(80));
        assert!(keeps_escapes(false, true, &pipe));
        assert!(!keeps_escapes(false, true, &tty));
        assert!(!keeps_escapes(false, false, &pipe));
        assert!(keeps_escapes(true, false, &tty));
        let patch = "+\x0cpage\n";
        assert_eq!(render(patch, &pipe, keeps_escapes(false, true, &pipe)), patch);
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
}
