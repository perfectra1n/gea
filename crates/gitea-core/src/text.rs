//! What a terminal must never be handed raw, and how it is shown instead.
//!
//! One predicate for every place gea prints text it did not write: table cells and blocks
//! (`gea`'s `output::table`), printed commands and request bodies in advice
//! ([`crate::error::render`]), and names in prose. So a name shows the same way in a table, a
//! sentence and a command.

/// Whether `c` must not reach a terminal as it is:
///
/// - a control character (C0, DEL, C1);
/// - a bidi embedding, override or isolate (U+202A–U+202E, U+2066–U+2069), which reorders the
///   text around it;
/// - a direction mark (LRM U+200E, RLM U+200F, ALM U+061C), which can reorder neutral
///   characters such as digits beside it (`1`, RLM, `2` can display as `21`);
/// - an invisible character (the zero-width space U+200B, the word joiner and invisible
///   operators U+2060–U+2065, the BOM U+FEFF), which makes a name look like another
///   (`main` followed by U+200B reads as `main`);
/// - a line or paragraph separator (U+2028, U+2029), which a script's line splitting may honour.
///
/// A reversed or disguised name in a command or a confirmation reads as something other than
/// what it is. ZWNJ and ZWJ (U+200C, U+200D) are unprintable here too, because they disguise a
/// name as well as any (`main` and a ZWJ reads as `main`).
///
/// This is the set for a **name**. Prose has its own, smaller set: [`unprintable_in_prose`].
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

/// Whether `c` must not reach a terminal as it is in **prose** (a title, a description, a
/// body): only what drives the terminal or reorders text beyond itself.
///
/// - a control character (C0, DEL, C1; a caller keeps the layout it allows, `\n` and `\t`);
/// - a bidi embedding, override or isolate (U+202A–U+202E, U+2066–U+2069), which reorders
///   everything after it on the line;
/// - a line or paragraph separator (U+2028, U+2029).
///
/// The marks and invisible characters a writer means are kept: the joiners (emoji sequences,
/// Persian and Hindi words), LRM, RLM and ALM (which set the direction of the text around
/// them, as a Hebrew or Arabic writer needs), the zero-width space, the word joiner and the
/// BOM. Prose is read, not pasted or compared, so a mark in it disguises nothing.
pub fn unprintable_in_prose(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{2028}' | '\u{2029}')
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
///
/// For a name: a ref, a login, a printed command, a confirmation. Every joiner is escaped, even
/// one that joins letters, because a name with an invisible joiner in it is a different name
/// that reads the same. Prose keeps the marks it needs: [`escape_unprintable_text`].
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

/// [`escape_unprintable`] for text a person reads as prose (a description, a comment): only
/// what is [unprintable in prose](unprintable_in_prose) is escaped.
pub fn escape_unprintable_text(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(unprintable_in_prose) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if unprintable_in_prose(c) { push_escaped(&mut out, c) } else { out.push(c) }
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
            '\u{2066}', '\u{2069}',
        ] {
            assert!(unprintable(c), "{c:?}");
        }
        for c in ['a', 'é', '\u{a0}', '\u{2027}', '\u{202f}', '\u{206a}', '\u{2010}'] {
            assert!(!unprintable(c), "{c:?}");
        }
        assert_eq!(escape_unprintable("a\u{1b}b\u{7f}\u{202e}c"), "a^[b^?\\u{202e}c");
        assert_eq!(escape_unprintable("plain"), "plain");
    }

    /// Bug this prevents: text in a script that needs the joiners shown as escapes. The family
    /// emoji is three people held together by ZWJ; Persian writes "می‌خواهم" with a ZWNJ inside
    /// the word. Both join the letters on either side and move nothing.
    #[test]
    fn the_joiners_print() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let persian = "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}";
        for text in [family, persian] {
            assert_eq!(escape_unprintable_text(text), text);
        }
    }

    /// Bug this prevents: prose shown with the marks and invisible characters a writer meant.
    /// A Hebrew sentence with an RLM came out with `\u{200f}` in it, and a README's BOM, a
    /// zero-width space that breaks a long URL, and a word joiner were all escaped. Prose keeps
    /// them; only what can drive the terminal or reorder the text beyond itself is escaped:
    /// controls, the bidi embeddings, overrides and isolates, and the line separators. A name
    /// still escapes every one.
    #[test]
    fn prose_keeps_the_marks_a_name_escapes() {
        for c in [
            '\u{feff}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{61c}',
            '\u{2060}', '\u{2064}',
        ] {
            assert!(!unprintable_in_prose(c), "{c:?}");
            assert!(unprintable(c), "{c:?}");
        }
        for c in [
            '\u{1b}', '\u{7}', '\u{7f}', '\u{9b}', '\u{202a}', '\u{202e}', '\u{2066}', '\u{2069}',
            '\u{2028}', '\u{2029}',
        ] {
            assert!(unprintable_in_prose(c), "{c:?}");
        }
        let hebrew = "\u{5e9}\u{5dc}\u{5d5}\u{5dd}\u{200f} 1 2";
        assert_eq!(escape_unprintable_text(hebrew), hebrew);
        assert_eq!(escape_unprintable_text("\u{feff}# Title"), "\u{feff}# Title");
        assert_eq!(escape_unprintable_text("a\u{202e}b\u{1b}"), "a\\u{202e}b^[");
    }

    /// **Security.** Bug this prevents: an invisible mark changing what a printed name or
    /// number reads as. An RLM between digits reorders them in a right-to-left context
    /// (`1\u{200f}2` can display as `21`), and `main\u{200B}` looks exactly like `main` in a
    /// command a user pastes. The marks, the zero-width space, the word joiner and the
    /// invisible operators, and the BOM are escaped, as are the overrides and isolates.
    #[test]
    fn invisible_marks_and_lookalikes_are_escaped() {
        assert_eq!(escape_unprintable("1\u{200f}2"), "1\\u{200f}2");
        assert_eq!(escape_unprintable("main\u{200B}"), "main\\u{200b}");
        for c in [
            '\u{61c}', '\u{200b}', '\u{200e}', '\u{200f}', '\u{2060}', '\u{2063}', '\u{2065}',
            '\u{feff}', '\u{202a}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2069}', '\u{2028}',
            '\u{2029}',
        ] {
            assert!(unprintable(c), "{c:?}");
        }
    }
}
