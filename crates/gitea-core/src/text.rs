//! What a terminal must never be handed raw, and how it is shown instead.
//!
//! One predicate for every place gea prints text it did not write: table cells and blocks
//! (`gea`'s `output::table`), printed commands and request bodies in advice
//! ([`crate::error::render`]), and names in prose. So a name shows the same way in a table, a
//! sentence and a command.

/// Whether `c` must not reach a terminal as it is: a control character (C0, DEL, C1), a bidi
/// embedding, override or isolate (U+202A–U+202E, U+2066–U+2069), which reorders the text
/// around it, or a line or paragraph separator (U+2028, U+2029), which a script's line splitting
/// may honour. A reversed name in a command or a confirmation reads as something other than
/// what it is.
///
/// The joiners and marks print: ZWJ and ZWNJ (U+200C, U+200D) build emoji sequences and are
/// part of how Persian, Hindi and other scripts are spelled; LRM, RLM and ALM (U+200E, U+200F,
/// U+061C), the word joiner and the zero-width space only steer direction and line breaking.
/// None of them moves the characters around it.
pub fn unprintable(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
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
            '\u{2066}', '\u{2069}',
        ] {
            assert!(unprintable(c), "{c:?}");
        }
        for c in ['a', 'é', '\u{a0}', '\u{2027}', '\u{202f}', '\u{206a}', '\u{2010}', '\u{200d}'] {
            assert!(!unprintable(c), "{c:?}");
        }
        assert_eq!(escape_unprintable("a\u{1b}b\u{7f}\u{202e}c"), "a^[b^?\\u{202e}c");
        assert_eq!(escape_unprintable("plain"), "plain");
    }

    /// Bug this prevents: text in a script that needs the joiners and marks shown as escapes.
    /// The family emoji is three people held together by ZWJ; Persian writes "می‌خواهم" with a
    /// ZWNJ inside the word; LRM, RLM, ALM and the word joiner only steer how text breaks and
    /// which way it runs. None of them reorders what is around it, so all of them print. The
    /// overrides and isolates do reorder it, and the line separators split it.
    #[test]
    fn joiners_and_marks_print_and_overrides_do_not() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let persian = "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}";
        for text in [family, persian, "a\u{200e}b\u{200f}c\u{61c}d\u{2060}e"] {
            assert_eq!(escape_unprintable(text), text);
        }
        for c in
            ['\u{202a}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2069}', '\u{2028}', '\u{2029}']
        {
            assert!(unprintable(c), "{c:?}");
        }
    }
}
