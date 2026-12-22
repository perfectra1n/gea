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
/// what it is.
///
/// ZWNJ and ZWJ (U+200C, U+200D) are unprintable here too, because on their own they disguise
/// a name as well as any (`main` and a ZWJ reads as `main`). Text decides them in context with
/// [`unprintable_at`], which lets one print between the characters it joins: emoji sequences,
/// and the letters of Persian, Hindi and the other joining scripts.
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

/// [`unprintable`] for `c` between `prev` and `next` (`None` at either end of the text).
///
/// A ZWJ prints between an emoji (or an emoji's presentation selector or skin-tone modifier)
/// and an emoji, and a ZWJ or a ZWNJ between two letters of a joining script. Anywhere else,
/// at either end of the text or beside ASCII, a joiner joins nothing a reader can see, and is
/// escaped like any other invisible character.
pub fn unprintable_at(prev: Option<char>, c: char, next: Option<char>) -> bool {
    let both = |f: fn(char) -> bool| prev.is_some_and(f) && next.is_some_and(f);
    match c {
        '\u{200D}' => !(prev.is_some_and(emoji_side) && next.is_some_and(emoji) || both(joining)),
        '\u{200C}' => !both(joining),
        c => unprintable(c),
    }
}

/// An emoji, approximately: the pictographic blocks emoji sequences are built from.
fn emoji(c: char) -> bool {
    matches!(
        c,
        '\u{2300}'..='\u{23FF}'
            | '\u{2600}'..='\u{27BF}'
            | '\u{2B00}'..='\u{2BFF}'
            | '\u{1F000}'..='\u{1FAFF}'
    )
}

/// What may stand before a ZWJ in an emoji sequence: an emoji, its presentation selector
/// (U+FE0F), or a skin-tone modifier (part of the emoji block).
fn emoji_side(c: char) -> bool {
    emoji(c) || c == '\u{FE0F}'
}

/// A letter (or combining sign) of a script whose letters a joiner joins or keeps apart:
/// Arabic, Syriac, Thaana, N'Ko, the Indic scripts, Myanmar, Khmer and Mongolian.
fn joining(c: char) -> bool {
    matches!(
        c,
        '\u{0600}'..='\u{061B}'
            | '\u{061D}'..='\u{07FF}'
            | '\u{0860}'..='\u{08FF}'
            | '\u{0900}'..='\u{0DFF}'
            | '\u{1000}'..='\u{109F}'
            | '\u{1780}'..='\u{18AF}'
            | '\u{A8E0}'..='\u{A8FF}'
            | '\u{FB50}'..='\u{FDFF}'
            | '\u{FE70}'..='\u{FEFE}'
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
///
/// For a name: a ref, a login, a printed command, a confirmation. Every joiner is escaped, even
/// one that joins letters, because a name with an invisible joiner in it is a different name
/// that reads the same. Body text keeps the joiners it needs: [`escape_unprintable_text`].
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

/// [`escape_unprintable`] for text a person reads as prose (a description, a comment): a
/// joiner between the characters it joins is kept ([`unprintable_at`]), so emoji sequences and
/// Persian, Hindi and other joined words read as written.
pub fn escape_unprintable_text(s: &str) -> std::borrow::Cow<'_, str> {
    let chars: Vec<char> = s.chars().collect();
    let shown = |i: usize| {
        let prev = i.checked_sub(1).and_then(|p| chars.get(p)).copied();
        !unprintable_at(prev, chars[i], chars.get(i + 1).copied())
    };
    if (0..chars.len()).all(shown) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for (i, c) in chars.iter().enumerate() {
        if shown(i) { out.push(*c) } else { push_escaped(&mut out, *c) }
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

    /// **Security.** Bug this prevents: a joiner used to disguise a name. `main` followed by a
    /// ZWJ reads as `main`, so a joiner prints only between characters it actually joins: two
    /// emoji (ZWJ), or two letters of a joining script (ZWNJ or ZWJ). At either end of the text,
    /// or beside ASCII, it is escaped.
    #[test]
    fn a_joiner_prints_only_between_what_it_joins() {
        assert_eq!(escape_unprintable_text("main\u{200d}"), "main\\u{200d}");
        assert_eq!(escape_unprintable_text("ma\u{200c}in"), "ma\\u{200c}in");
        assert_eq!(escape_unprintable_text("\u{200d}\u{1f468}"), "\\u{200d}\u{1f468}");
        assert_eq!(escape_unprintable_text("\u{645}\u{200c}"), "\u{645}\\u{200c}");
        // A joiner between an emoji and a letter joins nothing.
        assert_eq!(escape_unprintable_text("\u{1f468}\u{200d}a"), "\u{1f468}\\u{200d}a");
        // A heart with its emoji presentation selector, then a joiner, is a real sequence.
        let couple = "\u{1f469}\u{200d}\u{2764}\u{fe0f}\u{200d}\u{1f468}";
        assert_eq!(escape_unprintable_text(couple), couple);
        // Devanagari uses both: क्‍ष and क्‌ष.
        let hindi = "\u{915}\u{94d}\u{200d}\u{937} \u{915}\u{94d}\u{200c}\u{937}";
        assert_eq!(escape_unprintable_text(hindi), hindi);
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
