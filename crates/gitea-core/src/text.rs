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

/// Text a user chose that is printed as **one line**, a table cell or a detail value (a name, a
/// subject, a check's context): every control character, `\t`, `\n` and `\r` included, becomes
/// caret notation. A newline in a cell would forge a row of its own, and a tab a column, in
/// exactly the TSV a script splits. `Table::row` (and so `Emit::detail`) applies it to every
/// text cell; a `Cell::Drawn` must be built from text that went through it first.
pub fn defang_line(text: &str) -> String {
    escape(text, Keep::Nothing)
}

/// `text` in double quotes, defanged as a name: how a message quotes a name the server sent (a
/// label, an asset), in place of Rust's debug quoting, which is not gea's to choose for display.
///
/// A `"` or a `\` inside is escaped (`\"`, `\\`), so the text cannot close its quotes and
/// make what follows read as part of the message.
pub fn defang_quoted(text: &str) -> String {
    format!("\"{}\"", defang_line(&escape_quotes(text)))
}

/// [`defang_quoted`] for prose (a title): a joiner or a mark the writer meant is kept.
pub fn defang_quoted_prose(text: &str) -> String {
    format!("\"{}\"", defang_prose_line(&escape_quotes(text)))
}

/// `text` with each `\` and `"` escaped by a backslash, for inside double quotes.
fn escape_quotes(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(['\\', '"']) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// [`defang_line`] for prose on one line (a title, a description in a cell): every control is
/// escaped, `\t`, `\n` and `\r` included, and so are the bidi embeddings, overrides, isolates
/// and line separators, but the marks a writer means are kept ([`crate::text::unprintable_in_prose`]):
/// the joiners of an emoji sequence or a Persian word, an RLM in Hebrew, a zero-width space.
pub fn defang_prose_line(text: &str) -> String {
    escape(text, Keep::ProseLine)
}

/// Text a user chose that is printed as a **block** (a diff, a whole commit or tag message, a
/// description): control characters become caret notation, but `\t` and `\n` survive, and `\r`
/// does as part of a `\r\n` line ending, because a diff of a file containing tabs has to remain
/// one. A `\r` of its own does not: it returns the cursor to the start of the line, so what
/// follows it overwrites what came before.
pub fn defang_block(text: &str) -> String {
    escape(text, Keep::Layout)
}

/// [`defang_block`] for text on its way to a program rather than a terminal (a diff in a pipe
/// or a file): a carriage return is kept wherever it is, because it is part of the bytes the
/// reader wants (`git apply` reads a lone one as content), and only a terminal would act on it.
/// Every other control is escaped as [`defang_block`] escapes it.
pub fn defang_block_for_pipe(text: &str) -> String {
    escape(text, Keep::LayoutAndCr)
}

/// Which harmless control characters survive [`escape`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keep {
    /// None: the text is one name.
    Nothing,
    /// None, but the marks prose keeps: the text is one line of prose.
    ProseLine,
    /// `\t`, `\n`, and `\r` before `\n`: the text is a block with its own layout.
    Layout,
    /// `\t`, `\n` and every `\r`: a block on its way to a program, not a terminal.
    LayoutAndCr,
}

/// [Unprintable](crate::text::unprintable) characters escaped as a printed command escapes
/// them (C0 and DEL as `^X`, the rest as `\u{..}`): visible, harmless, and reversible by eye.
/// `keep` spares the layout characters of a block.
fn escape(text: &str, keep: Keep) -> String {
    let dangerous = |c: char, next: Option<char>| match (c, keep) {
        ('\t' | '\n', Keep::Layout | Keep::LayoutAndCr) | ('\r', Keep::LayoutAndCr) => false,
        ('\r', Keep::Layout) => next != Some('\n'),
        // A name (one cell, one line) shows every mark and joiner; prose and a block keep them.
        (c, Keep::Nothing) => crate::text::unprintable(c),
        (c, Keep::Layout | Keep::LayoutAndCr | Keep::ProseLine) => {
            crate::text::unprintable_in_prose(c)
        }
    };
    let mut chars = text.chars().peekable();
    let mut out: Option<String> = None;
    let mut at = 0;
    while let Some(c) = chars.next() {
        let unsafe_here = dangerous(c, chars.peek().copied());
        if unsafe_here {
            let out = out.get_or_insert_with(|| {
                let mut s = String::with_capacity(text.len() + 8);
                s.push_str(&text[..at]);
                s
            });
            crate::text::push_escaped(out, c);
        } else if let Some(out) = out.as_mut() {
            out.push(c);
        }
        at += c.len_utf8();
    }
    out.unwrap_or_else(|| text.to_owned())
}

/// Text on its way to a terminal, with every control that could reprogram it shown instead:
/// the last line of defence behind [`defang_line`] and [`defang_block`], applied to everything
/// a command's human view writes (see gea's `cmd::support::Emit`).
///
/// What gea itself draws survives: an SGR sequence (`ESC [ … m`, colour and weight), an OSC 8
/// hyperlink (`ESC ] 8 ; … ESC \`), and a block's layout, as [`defang_block`] keeps it. Any other
/// escape sequence (a window title, the clipboard, a cursor move, a screen clear), any other
/// control character, and the bidi overrides, isolates and line separators are escaped, so server
/// text a renderer forgot to defang cannot retitle the window, move the cursor, clear the screen
/// or reach the clipboard.
///
/// **It does not catch an SGR or an OSC 8 hyperlink in server text**: those are the sequences gea
/// draws, and by the time text reaches here the two cannot be told apart. What stops them is
/// defanging at the source: `Table::row` defangs every name and prose cell as it is added (a
/// cell gea styled is a `Cell::Drawn`), and so every detail value, and each free-form view
/// ([`defang_line`], [`defang_block`]) the server text it prints.
pub fn inert(text: &str) -> std::borrow::Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0; // `text[..copied]` is in `out` (or needed no change)
    let mut i = 0;
    let mut changed = false;
    while i < text.len() {
        let rest = &text[i..];
        let Some(c) = rest.chars().next() else { break };
        if c == '\x1b'
            && let Some(len) = drawn_sequence(&text[i..])
        {
            i += len;
            continue;
        }
        let next = rest[c.len_utf8()..].chars().next();
        let keep = match c {
            '\t' | '\n' => true,
            '\r' => next == Some('\n'),
            c => !crate::text::unprintable_in_prose(c),
        };
        if !keep {
            out.push_str(&text[copied..i]);
            crate::text::push_escaped(&mut out, c);
            copied = i + c.len_utf8();
            changed = true;
        }
        i += c.len_utf8();
    }
    if !changed {
        return std::borrow::Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    std::borrow::Cow::Owned(out)
}

/// The length of the escape sequence `seq` starts with when it is one gea draws: an SGR whose
/// parameters are ones gea sets ([`gea_sgr`]), or an OSC 8 hyperlink to an http(s) target (or
/// the empty one that closes a link), then the `ESC \` terminator.
fn drawn_sequence(seq: &str) -> Option<usize> {
    if let Some(params) = seq.as_bytes().strip_prefix(b"\x1b[") {
        let n = params.iter().take_while(|b| b.is_ascii_digit() || **b == b';').count();
        let params = std::str::from_utf8(&params[..n]).ok()?;
        return (seq.as_bytes().get(2 + n) == Some(&b'm') && gea_sgr(params)).then_some(2 + n + 1);
    }
    // An http(s) link, or the empty target that closes one: gea's own are percent-encoded to
    // printable ASCII. A control (an ESC that is not the terminator, a BEL) ends the match, and
    // the sequence is escaped.
    let body = seq.strip_prefix("\x1b]8;")?;
    let n: usize = body.chars().take_while(|c| !c.is_control()).map(char::len_utf8).sum();
    let (_params, target) = body[..n].split_once(';')?;
    let gea_target = target.is_empty()
        || ((target.starts_with("https://") || target.starts_with("http://"))
            && target.bytes().all(|b| b.is_ascii_graphic()));
    (gea_target && body[n..].starts_with("\x1b\\")).then_some(4 + n + 2)
}

/// Whether `params` (an SGR's, between `ESC [` and `m`) sets only what gea draws: reset, bold,
/// dim, italic, underline and their resets, the 16 foreground colours and the default, and a
/// 256-colour or 24-bit foreground. Never conceal, blink, reverse or strike-through.
fn gea_sgr(params: &str) -> bool {
    if params.is_empty() {
        return true;
    }
    let mut parts = params.split(';').map(str::parse::<u16>);
    while let Some(p) = parts.next() {
        match p {
            Ok(0..=4 | 22..=24 | 39 | 30..=37 | 90..=97) => {}
            Ok(38) => match parts.next() {
                Some(Ok(5)) => {
                    if !matches!(parts.next(), Some(Ok(0..=255))) {
                        return false;
                    }
                }
                Some(Ok(2)) => {
                    for _ in 0..3 {
                        if !matches!(parts.next(), Some(Ok(0..=255))) {
                            return false;
                        }
                    }
                }
                _ => return false,
            },
            _ => return false,
        }
    }
    true
}
