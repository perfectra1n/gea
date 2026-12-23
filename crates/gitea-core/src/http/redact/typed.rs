//! Masking what was typed, by looking for it.
//!
//! The parent module masks the credentials of an address by reading it, and a password with a
//! space, a `/`, a `,` or a `://` in it, a scheme with a slash missing, or an address with no
//! scheme at all can always be read another way: as a path, as `owner:branch`, as a list, as a
//! sentence. What a message prints is made from what was typed, though, and that is at hand. So
//! each credential on the command line is looked for, in every spelling a message, a request's
//! path, a JSON report or a command to paste gives it, and masked wherever it is found.
//!
//! Only what can be a credential is looked for: what stands before an `@` in an address and has
//! a `:` in it, or follows a `//` and is no host. An ordinary link (`https://h.example/a@b`), a
//! mention (`@bob`), a version (`pkg@1.2`) and ssh's login (`git@h.example:o/r`) are left as
//! they are, so a comment's text or a command to paste still reads as it was typed.

use std::borrow::Cow;

use super::MASK;
use crate::http::encode;

/// The credentials in the arguments of a command line and the addresses in its environment.
#[derive(Debug, Default, Clone)]
pub struct Typed {
    /// Spellings looked for anywhere, longest first.
    anywhere: Vec<String>,
    /// Pieces of a password, looked for only where they stand as a word of their own: a reader
    /// that split the password at one of its characters prints a piece alone.
    words: Vec<String>,
}

/// The shortest piece of a password looked for on its own. A shorter one is too likely to be
/// some other word of a message, and says too little of the password to matter.
const SHORTEST_PIECE: usize = 3;

/// The shortest credential looked for anywhere, rather than as a word of its own.
const SHORTEST_NEEDLE: usize = 4;

/// What a reader of a value may split a password at.
const SPLITS: &[char] =
    &[' ', ',', '/', '\\', '?', '#', ';', '&', '"', '\'', ':', '@', '=', '\t', '%', '+'];

impl Typed {
    /// The credentials in `values`: arguments as typed (`--repo=…` and `key=…` are read for
    /// what follows the `=` as well), and the addresses the environment holds.
    pub fn of<S: AsRef<str>>(values: impl IntoIterator<Item = S>) -> Self {
        let mut found = Found::default();
        for value in values {
            let value = value.as_ref();
            // Nearly every argument there is.
            if value.contains('@') {
                secrets_in(value, &mut found);
            }
        }
        let mut anywhere = Vec::new();
        let mut words = Vec::new();
        for login in &found.logins {
            for variant in variants(login) {
                anywhere.extend(spellings(&variant));
            }
        }
        for secret in &found.passwords {
            // A password of a character or two, looked for everywhere, would mask half of every
            // message: it is looked for as a word.
            if secret.chars().count() < SHORTEST_NEEDLE {
                words.push(secret.clone());
                continue;
            }
            for variant in variants(secret) {
                let pieces = variant.split(SPLITS).filter(|p| p.chars().count() >= SHORTEST_PIECE);
                words.extend(pieces.map(str::to_owned));
                anywhere.extend(spellings(&variant));
            }
        }
        for list in [&mut anywhere, &mut words] {
            list.retain(|s| !s.is_empty() && s != MASK);
            list.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            list.dedup();
        }
        Self { anywhere, words }
    }

    pub fn is_empty(&self) -> bool {
        self.anywhere.is_empty() && self.words.is_empty()
    }

    /// `text` with every spelling of a credential masked.
    pub fn masked<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut out = Cow::Borrowed(text);
        for needle in &self.anywhere {
            if out.contains(needle.as_str()) {
                out = Cow::Owned(out.replace(needle.as_str(), MASK));
            }
        }
        for word in &self.words {
            if out.contains(word.as_str()) {
                out = Cow::Owned(masked_as_a_word(&out, word));
            }
        }
        out
    }
}

/// `text` with `word` masked where neither side of it is a letter or a digit.
fn masked_as_a_word(text: &str, word: &str) -> String {
    let alone = |c: Option<char>| !c.is_some_and(char::is_alphanumeric);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(word) {
        let (before, after) = (&rest[..at], &rest[at + word.len()..]);
        out.push_str(before);
        let edges = alone(before.chars().next_back()) && alone(after.chars().next());
        // The `%XX` before it: a hex digit is no word's edge there.
        let encoded = before.len() >= 3 && before.as_bytes()[before.len() - 3] == b'%';
        if edges || encoded {
            out.push_str(MASK);
        } else {
            out.push_str(word);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// What [`secrets_in`] finds.
#[derive(Default)]
struct Found {
    /// Passwords and tokens, whose pieces are secret too.
    passwords: Vec<String>,
    /// Whole userinfos, `login:password`, looked for whole: a login alone is no secret.
    logins: Vec<String>,
}

/// Every credential `value` may hold, however its address is read: from each place an address
/// may start to each `@` after it.
fn secrets_in(value: &str, out: &mut Found) {
    let ats: Vec<usize> = value.match_indices('@').map(|(at, _)| at).collect();
    // Where the value itself starts, or what follows a leading `key=`: an address there is the
    // whole of it, and may hold a space. Anywhere else a space ends it, as it does in prose.
    let whole = |start: usize| {
        start == 0
            || value[..start]
                .strip_suffix('=')
                .is_some_and(|key| !key.contains(|c: char| c.is_whitespace() || c == '='))
    };
    for (start, after_slashes) in starts(value) {
        let rest = &value[start..];
        // `https://h.example/src/a@b`: what follows the `//` is a host, and the `@` is in a
        // path. `// ask @bob` is a comment.
        if after_slashes && (opens_with_a_host(rest) || rest.starts_with(char::is_whitespace)) {
            continue;
        }
        for &at in ats.iter().filter(|&&at| at > start) {
            let span = &value[start..at];
            let spaced = span.contains(char::is_whitespace);
            if spaced && !after_slashes && !whole(start) {
                // Every later `@` is further on in the same prose.
                break;
            }
            // A login is followed by a host: `ping @bob`, `Note: see @bob` are no address.
            if (spaced || !after_slashes) && !host_follows(&value[at + 1..], whole(start)) {
                continue;
            }
            let colons: Vec<usize> = span.match_indices(':').map(|(c, _)| c).collect();
            if colons.is_empty() {
                // A token alone where a login goes: `https://TOKEN@h`. Not ssh's login, and not
                // a name with an `@` in it, which has no `//` before it.
                if after_slashes && !is_ssh(&value[..start]) {
                    out.passwords.push(span.to_owned());
                }
                continue;
            }
            if after_slashes {
                out.logins.push(span.to_owned());
            }
            // The password is what follows the login's `:`; which `:` that is depends on the
            // reading, so each.
            for colon in colons {
                let password = &span[colon + 1..];
                // `Note: ping @bob`: a password neither starts nor ends with a space, and its
                // login has none.
                let trimmed = password.trim() == password && !password.is_empty();
                let login = span[..colon].rsplit("//").next().unwrap_or_default();
                if trimmed
                    && !login.contains(char::is_whitespace)
                    && !is_no_password(&span[..colon], password)
                {
                    out.passwords.push(password.to_owned());
                }
            }
        }
    }
}

/// Whether `after`, what follows an `@`, starts with a host: a name with a dot in it, or one a
/// path or a port follows, or one that ends a value that is an address whole (`u:pw@h`).
fn host_follows(after: &str, whole: bool) -> bool {
    let end = after
        .find(|c: char| matches!(c, '/' | ':' | '?' | '#') || c.is_whitespace())
        .unwrap_or(after.len());
    let name = &after[..end];
    let named = !name.is_empty()
        && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '.' | '_' | '[' | ']'));
    let next = after[end..].chars().next();
    named
        && (name.contains('.')
            || name.starts_with('[')
            || name.eq_ignore_ascii_case("localhost")
            || matches!(next, Some('/' | ':'))
            || (whole && next.is_none()))
}

/// Whether the `:` between `before` and `after` is a scheme's, a port's or an IPv6 address's
/// rather than a login's: `https://h`, `h.example:3000/`, `[::1]`, or a password that is an
/// address of its own, `origin:https://h.example/`.
fn is_no_password(before: &str, after: &str) -> bool {
    if after.starts_with('/') && is_scheme_word(before) {
        return true;
    }
    if let Some((scheme, rest)) = after.split_once("://")
        && !scheme.is_empty()
        && is_scheme_word(scheme)
        && scheme.len() == last_word(scheme).len()
        && opens_with_a_host(rest)
    {
        return true;
    }
    let segment = before.rsplit('/').next().unwrap_or_default();
    if segment.starts_with('[') && !segment.contains(']') {
        return true;
    }
    let digits = after.bytes().take_while(u8::is_ascii_digit).count();
    let port =
        digits > 0 && matches!(after.as_bytes().get(digits), None | Some(b'/' | b'?' | b'#'));
    let host = segment.contains('.')
        || segment.ends_with(']')
        || segment.eq_ignore_ascii_case("localhost");
    port && host && !segment.contains('@')
}

/// Where an address may start in `value`, and whether it is right after a `//` or the `/` of an
/// `https:/` that lacks one: the value's start, and after each character that may stand before an
/// address or a login.
fn starts(value: &str) -> Vec<(usize, bool)> {
    let mut out = vec![(0, false)];
    for (at, c) in value.char_indices() {
        let next = at + c.len_utf8();
        if next >= value.len() {
            break;
        }
        let lacks_one = !value[next..].starts_with('/')
            && value[..at].strip_suffix(':').is_some_and(|b| is_scheme_word(last_word(b)));
        let after_slashes = c == '/' && (value[..at].ends_with('/') || lacks_one);
        let opens = c.is_whitespace() || matches!(c, '=' | '"' | '\'' | '(' | '<' | ',');
        if after_slashes || opens || c == '/' {
            out.push((next, after_slashes));
        }
    }
    out
}

fn last_word(s: &str) -> &str {
    s.rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '+').next().unwrap_or_default()
}

fn is_scheme_word(word: &str) -> bool {
    let word = last_word(word);
    ["http", "https", "ssh", "git", "git+ssh", "ssh+git", "ftp", "ftps"]
        .iter()
        .any(|s| word.eq_ignore_ascii_case(s))
}

/// Whether `lead` ends with a scheme under which a login alone is no credential.
fn is_ssh(lead: &str) -> bool {
    let lead = lead.to_ascii_lowercase();
    ["ssh://", "git+ssh://", "ssh+git://"].iter().any(|scheme| lead.ends_with(scheme))
}

/// Whether `rest` starts with what can only be a host: one with a dot, brackets or a port, or
/// this machine, with no `@` before the path that follows it.
fn opens_with_a_host(rest: &str) -> bool {
    let Some(end) = rest.find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace()) else {
        // Nothing but an authority: `h.example@x` is a login, not a host.
        return false;
    };
    let authority = &rest[..end];
    let name = match authority.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => authority,
    };
    let bracketed = name.starts_with('[') && name.ends_with(']');
    let plain = !name.is_empty()
        && !name.contains(['@', ':'])
        && (name.contains('.') || name.eq_ignore_ascii_case("localhost"));
    bracketed || plain
}

/// `secret`, and what a reader may have made of it before printing: decoded, a `\` read as a
/// `/`, spaces turned into `-` as a wiki page's title has them.
fn variants(secret: &str) -> Vec<String> {
    let decoded = super::percent_decoded(secret).into_owned();
    let mut out = Vec::new();
    for base in [secret.to_owned(), decoded] {
        out.push(base.replace('\\', "/"));
        out.push(base.replace(' ', "-"));
        out.push(base.replace(' ', "+"));
        out.push(base);
    }
    out
}

/// How `s` is spelled where a message, a request's path, a JSON report or a shell prints it.
fn spellings(s: &str) -> Vec<String> {
    let encodings = [
        s.to_owned(),
        every_byte(s),
        every_byte(s).replace("%2F", "/"),
        encode::form(s),
        as_a_url_has_it(s),
    ];
    let mut out = Vec::new();
    for encoded in encodings {
        let quoted_once = quoted(&encoded);
        let shell = encoded.replace('\'', r"'\''");
        out.push(quoted(&quoted_once));
        out.push(quoted(&shell));
        out.push(quoted_once);
        out.push(shell);
        out.push(encoded);
    }
    out
}

/// `s` percent-encoded as one path segment is: every byte outside the unreserved set.
fn every_byte(s: &str) -> String {
    encode::query(s).into_owned()
}

/// `s` inside a Rust or JSON string literal, without its quotes.
fn quoted(s: &str) -> String {
    let s = format!("{s:?}");
    s[1..s.len() - 1].to_owned()
}

/// `s` in an address that was given whole, where only what no address can hold is encoded.
fn as_a_url_has_it(s: &str) -> String {
    let keep = |c: char| c.is_ascii_graphic() && !matches!(c, '"' | '<' | '>' | '`' | '{' | '}');
    let mut out = String::new();
    for c in s.chars() {
        match keep(c) {
            true => out.push(c),
            false => out.push_str(&every_byte(c.encode_utf8(&mut [0; 4]))),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHAPES: &[&str] = &[
        "https://u:PW@h.test/o/r",
        "//u:PW@h.test/o/r",
        "u:PW@h.test/o/r",
        "x=//u:PW@h.test/o/r",
        "--repo=https://u:PW@h.test/o/r",
        "see https://u:PW@h.test/o/r ok",
        "https://h.test/a?b=https://u:PW@h.test/o/r",
        "https:/u:PW@h.test/o/r",
        "https:///u:PW@h.test/o/r",
        "ssh://u:PW@h.test/o/r",
        "https://PW@h.test/o/r",
        "o/r@https://u:PW@h.test",
        "'https://u:PW@h.test/o/r'",
    ];

    /// Bug this prevents: a password printed because of what is in it, or of what is wrong with
    /// the address it was typed in.
    #[test]
    fn a_typed_password_is_masked_however_it_is_spelled() {
        let between = ["", " ", "/", "?", "#", "@", ":", "\\", "\"", "'", ",", ")", "://", "%2F"];
        for between in between {
            for shape in SHAPES {
                let value = shape.replace("PW", &format!("s3cr3t{between}z9tail"));
                let typed = Typed::of([&value]);
                let bare = value.trim_start_matches("--repo=").trim_start_matches("x=");
                for text in [
                    format!("no {value} here"),
                    format!("{value:?} is no name"),
                    format!("{:?}", format!("{bare:?} is no name")),
                    format!("GET /repos/{}", every_byte(bare)),
                    format!("GET /repos/{}", every_byte(bare).replace("%2F", "/")),
                    format!("GET /wiki/{}", every_byte(&bare.replace(' ', "-"))),
                    format!("GET /{}", bare.replace('\\', "/")),
                    format!("no branch {}", bare.rsplit_once("u:").map_or("", |(_, rest)| rest)),
                    format!("unknown: {}", bare.replace(',', ", unknown: ")),
                    format!("'{}'", bare.replace('\'', r"'\''")),
                    super::super::typed(bare),
                    super::super::urls_in_text(bare).into_owned(),
                ] {
                    let said = typed.masked(&text);
                    assert!(
                        !said.contains("s3cr3t") && !said.contains("z9tail"),
                        "{value}: {said}"
                    );
                }
            }
        }
    }

    /// Bug this prevents: a comment, or a command to paste, that no longer says what was typed.
    #[test]
    fn what_is_no_password_is_left_as_it_is() {
        for text in [
            "see https://h.example/a for more, or mail me@h.example",
            "https://h.example:3000/o/r/src/branch/a@b",
            "http://localhost:3000/@me and http://[::1]:3000/@me",
            "// ask @bob",
            "ssh://git@h.example/o/r",
            "git@h.example:o/r",
            "pkg@1.2",
            "@bob: hi",
            "a b",
            "origin:https://h.example/@me",
            "Note: ping @bob, and thanks: @alice",
            "fixed in a1b2 (see: @bob/notes) // todo: @carol",
        ] {
            let typed = Typed::of([text]);
            assert!(typed.is_empty(), "{text}: {typed:?}");
        }
    }

    /// Bug this prevents: a long comment, with mentions, links and colons in it, taken for a
    /// password somewhere, or read slowly.
    #[test]
    fn a_long_comment_holds_no_password() {
        let line = "Note: ping @bob, see https://h.example/o/r/src/a@b and http://localhost/x \
                    (thanks: @alice) // todo: @carol\n";
        let typed = Typed::of([line.repeat(2000)]);
        assert!(typed.is_empty(), "{typed:?}");
    }

    /// Bug this prevents: a piece of a password masked inside an ordinary word of a message.
    #[test]
    fn a_piece_is_masked_only_as_a_word() {
        let typed = Typed::of(["https://u:repo page@h.example/o/r"]);
        let said = typed.masked("check repository access, page 2: repo");
        assert_eq!(said, "check repository access, <redacted> 2: <redacted>");
    }
}
