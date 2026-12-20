//! What a terminal must never be handed raw, and how it is shown instead.
//!
//! One predicate for every place gea prints text it did not write: table cells and blocks
//! (`gea`'s `output::table`), printed commands and request bodies in advice
//! ([`crate::error::render`]), and names in prose. So a name shows the same way in a table, a
//! sentence and a command.

/// Whether `c` must not reach a terminal as it is: a control character (C0, DEL, C1), or one of
/// the invisible format characters that reorder, hide or break text: the bidi marks, embeddings,
/// overrides and isolates (U+061C, U+200E–U+200F, U+202A–U+202E, U+2066–U+2069), the zero-width
/// and invisible format characters (U+200B–U+200D, U+2060–U+2065, U+FEFF), and the line and
/// paragraph separators (U+2028, U+2029), which a script's line splitting may honour. A reversed
/// name in a command or a confirmation reads as something other than what it is.
pub fn unprintable(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061C}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
        )
}

/// Append `c`, an [`unprintable`] character, as text: C0 and DEL in caret notation (`ESC` as
/// `^[`, DEL as `^?`), anything else as `\u{…}`. Visible, harmless, and reversible by eye.
pub fn push_escaped(out: &mut String, c: char) {
    match u32::from(c) {
        n @ 0..=0x1f => {
            out.push('^');
            out.push(char::from(b'@' + u8::try_from(n).unwrap_or(0)));
        }
        0x7f => out.push_str("^?"),
        n => {
            use std::fmt::Write as _;
            let _ = write!(out, "\\u{{{n:x}}}");
        }
    }
}

/// `s` with every [`unprintable`] character [escaped](push_escaped), borrowed when there is none.
pub fn escape_unprintable(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(unprintable) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if unprintable(c) { push_escaped(&mut out, c) } else { out.push(c) }
    }
    std::borrow::Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **Security.** Bug this prevents: a right-to-left override in a ref name reordering a
    /// printed command on screen (`gea branch delete <RLO>niam` reading as `main`).
    #[test]
    fn bidi_controls_and_separators_are_unprintable() {
        for c in [
            '\u{1b}', '\u{7f}', '\u{9b}', '\u{2028}', '\u{2029}', '\u{202a}', '\u{202e}',
            '\u{2066}', '\u{2069}', '\u{61c}', '\u{200b}', '\u{200f}', '\u{2060}', '\u{feff}',
        ] {
            assert!(unprintable(c), "{c:?}");
        }
        for c in ['a', 'é', '\u{a0}', '\u{2027}', '\u{202f}', '\u{206a}', '\u{2010}'] {
            assert!(!unprintable(c), "{c:?}");
        }
        assert_eq!(escape_unprintable("a\u{1b}b\u{7f}\u{202e}c"), "a^[b^?\\u{202e}c");
        assert_eq!(escape_unprintable("plain"), "plain");
    }
}
