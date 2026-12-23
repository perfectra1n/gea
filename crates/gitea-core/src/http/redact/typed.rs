//! Masking what was typed, by looking for it.
//!
//! The parent module masks the credentials of an address by reading it, and a password with a
//! space, a `/`, a `,` or a `://` in it, a scheme with a slash missing, or an address with no
//! scheme at all can always be read another way: as a path, as `owner:branch`, as a list, as a
//! sentence. What a message prints is made from what was typed, though, and that is at hand. So
//! each credential on the command line is looked for, in every spelling a message, a request's
//! path, a JSON report or a command to paste gives it, and masked wherever it is found.
//!
//! Only what can be a credential is looked for: what follows the `:` of a login before an `@` in
//! an address, or a token where a login goes (`https://TOKEN@h`). A login alone
//! (`https://alice@h`), an ordinary link (`https://h.example/a@b`), a mention (`@bob`), a version
//! (`pkg@1.2`) and ssh's login (`git@h.example:o/r`) are left as they are, so a comment's text or
//! a command to paste still reads as it was typed. Nothing is masked inside a longer word.

use std::borrow::Cow;

use super::MASK;
use crate::http::encode;

/// The credentials in the arguments of a command line and the addresses in its environment.
#[derive(Debug, Default, Clone)]
pub struct Typed {
    /// Every spelling of each whole credential, longest first.
    whole: Vec<Needle>,
    /// Pieces of a password, as a reader that split it at one of its characters prints one
    /// alone, and a password too short to look for in every spelling: masked on standard error
    /// only ([`Typed::masked`]).
    pieces: Vec<Needle>,
}

/// One spelling looked for, with its searcher built once.
#[derive(Clone)]
struct Needle(memchr::memmem::Finder<'static>);

impl Needle {
    fn of(text: &str) -> Self {
        Self(memchr::memmem::Finder::new(text.as_bytes()).into_owned())
    }

    fn bytes(&self) -> &[u8] {
        self.0.needle()
    }
}

impl std::fmt::Debug for Needle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(self.bytes()))
    }
}

/// The shortest piece of a password looked for on its own. A shorter one is too likely to be
/// some other word of a message, and says too little of the password to matter.
const SHORTEST_PIECE: usize = 6;

/// The shortest credential looked for in every spelling, and on standard output; a shorter one
/// is looked for as typed, as a word, and on standard error alone.
const SHORTEST_NEEDLE: usize = 4;

/// The longest host name read after an `@`: a DNS name is at most 253 characters.
const LONGEST_HOST: usize = 256;

/// The longest stretch before an `@` read as a login and a password: a longer one is prose.
const LONGEST_SPAN: usize = 1024;

/// The most `:` in one span read as the end of a login.
const MOST_COLONS: usize = 16;

/// The most places in one word an address may start at, read for each `@`.
const MOST_STARTS: usize = 4;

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
        let mut whole = Vec::new();
        let mut pieces = Vec::new();
        for secret in &found.passwords {
            // A password of a character or three is looked for as typed, as a word: in every
            // spelling it would be in half of every message.
            if secret.chars().count() < SHORTEST_NEEDLE {
                pieces.push(secret.clone());
                continue;
            }
            for variant in variants(secret) {
                let long = |p: &&str| {
                    p.chars().count() >= SHORTEST_PIECE && !p.bytes().all(|b| b.is_ascii_digit())
                };
                pieces.extend(variant.split(SPLITS).filter(long).map(str::to_owned));
                whole.extend(spellings(&variant));
            }
        }
        let needles = |mut list: Vec<String>| {
            list.retain(|s| !s.is_empty() && s != MASK);
            list.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            list.dedup();
            list.iter().map(|s| Needle::of(s)).collect()
        };
        Self { whole: needles(whole), pieces: needles(pieces) }
    }

    pub fn is_empty(&self) -> bool {
        self.whole.is_empty() && self.pieces.is_empty()
    }

    /// `text` with every spelling of a credential masked, and every long piece of a password:
    /// for standard error, where a message may have split one.
    pub fn masked<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.masked_str(text, true)
    }

    /// `text` with every spelling of a whole credential masked, and no piece: for standard
    /// output, where what is printed is what was asked for, and a word of it is not a password.
    pub fn masked_whole<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.masked_str(text, false)
    }

    /// [`Typed::masked`] on bytes, which need not be UTF-8: what is not a credential passes
    /// unchanged.
    pub fn masked_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        self.masked_in(bytes, true).into_owned()
    }

    fn masked_str<'a>(&self, text: &'a str, pieces: bool) -> Cow<'a, str> {
        match self.masked_in(text.as_bytes(), pieces) {
            Cow::Borrowed(_) => Cow::Borrowed(text),
            // A needle is UTF-8 and so starts on a character, and the mask is ASCII.
            Cow::Owned(bytes) => Cow::Owned(
                String::from_utf8(bytes)
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            ),
        }
    }

    fn masked_in<'a>(&self, text: &'a [u8], pieces: bool) -> Cow<'a, [u8]> {
        let lists: &[&Vec<Needle>] =
            if pieces { &[&self.whole, &self.pieces] } else { &[&self.whole] };
        let mut out = Cow::Borrowed(text);
        for needle in lists.iter().copied().flatten() {
            if let Some(masked) = masked_as_a_word(&out, needle) {
                out = Cow::Owned(masked);
            }
        }
        out
    }
}

/// A byte of a word: a letter, a digit, or a byte of a character beyond ASCII.
fn in_a_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80
}

/// Whether what `before` ends with leaves a word starting after it: nothing, no letter or digit,
/// a `%XX` escape or a terminal's escape sequence (`ESC [ … m`).
fn ends_a_word(before: &[u8]) -> bool {
    let Some(&last) = before.last() else { return true };
    if !in_a_word(last) {
        return true;
    }
    if let [.., b'%', hi, lo] = before
        && hi.is_ascii_hexdigit()
        && lo.is_ascii_hexdigit()
    {
        return true;
    }
    if last == b'm' {
        let params = before[..before.len() - 1]
            .iter()
            .rev()
            .take_while(|b| b.is_ascii_digit() || **b == b';')
            .count();
        let lead = before.len() - 1 - params;
        return before[..lead].ends_with(b"\x1b[");
    }
    false
}

/// Whether what `after` starts with leaves a word ending before it.
fn starts_after_a_word(after: &[u8]) -> bool {
    after.first().is_none_or(|&b| !in_a_word(b))
}

/// `text` with `needle` masked where it does not stand inside a longer word, or `None` when it
/// is nowhere so. Each side is judged by the text itself, a mask already made included.
fn masked_as_a_word(text: &[u8], needle: &Needle) -> Option<Vec<u8>> {
    let mut found = needle.0.find_iter(text).peekable();
    let needle = needle.bytes();
    found.peek()?;
    let starts_word = needle.first().is_some_and(|&b| in_a_word(b));
    let ends_word = needle.last().is_some_and(|&b| in_a_word(b));
    let mut out = Vec::with_capacity(text.len());
    let mut copied = 0;
    let mut masked = false;
    for at in found {
        if at < copied {
            continue; // inside one just masked
        }
        let end = at + needle.len();
        let alone = (!starts_word || ends_a_word(&text[..at]))
            && (!ends_word
                || starts_after_a_word(&text[end..])
                || text[end..].starts_with(b"\x1b["));
        if alone {
            out.extend_from_slice(&text[copied..at]);
            out.extend_from_slice(MASK.as_bytes());
            copied = end;
            masked = true;
        }
    }
    if !masked {
        return None;
    }
    out.extend_from_slice(&text[copied..]);
    Some(out)
}

/// What [`secrets_in`] finds.
#[derive(Default)]
struct Found {
    /// Passwords and tokens. A login is no secret.
    passwords: Vec<String>,
}

/// What ends a word in prose, where an address may start after it.
fn opens(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '(' | '<')
}

/// Every credential `value` may hold, however its address is read: for each `@`, from each place
/// an address may start before it. In one pass, each `@` read against a few starts and a bounded
/// span, so a large body is read in time linear in its size.
fn secrets_in(value: &str, out: &mut Found) {
    // Where the value itself starts, and what follows a leading `key=`: an address there is the
    // whole of it, and may hold a space. Anywhere else a space ends it, as it does in prose.
    let mut wholes = vec![0];
    if let Some(eq) = value.find('=')
        && !value[..eq].contains(char::is_whitespace)
    {
        wholes.push(eq + 1);
    }
    let mut word = 0;
    // Each place right after a `//`, or after the `/` of an `https:/` that lacks one.
    let mut slashes: Vec<usize> = Vec::new();
    let mut prev = None;
    for (at, c) in value.char_indices() {
        let next = at + c.len_utf8();
        if c == '@' {
            at_sign(value, at, word, &slashes, &wholes, out);
        }
        if c == '/' {
            let doubled = prev == Some('/');
            let lacks_one = prev == Some(':')
                && !value[next..].starts_with('/')
                && is_scheme_word(last_word(&value[..at - 1]));
            if doubled || lacks_one {
                slashes.push(next);
            }
        }
        if opens(c) {
            word = next;
        }
        prev = Some(c);
    }
}

/// The credentials an `@` at `at` may end: read from the start of its word, from each `//` in
/// that word, and, as a whole address with a space in it, from the last `//` before the word and
/// from the value's start.
fn at_sign(
    value: &str,
    at: usize,
    word: usize,
    slashes: &[usize],
    wholes: &[usize],
    out: &mut Found,
) {
    // Every start is within the longest span: a word longer than that (a list of addresses with
    // no space in it) is read from there.
    let floor = ceil_char_boundary(value, at.saturating_sub(LONGEST_SPAN));
    let word = word.max(floor);
    let first_in_word = slashes.partition_point(|&s| s < word);
    let in_word = slashes[first_in_word..].iter().rev().take(MOST_STARTS);
    let before_word = slashes[..first_in_word].last().filter(|&&s| s >= floor);
    let mut starts: Vec<(usize, bool)> = vec![(word, slashes.get(first_in_word) == Some(&word))];
    starts.extend(in_word.map(|&s| (s, true)));
    starts.extend(before_word.map(|&s| (s, true)));
    starts.extend(wholes.iter().filter(|&&s| s != word && s >= floor).map(|&s| (s, false)));
    for (start, after_slashes) in starts {
        if start < at {
            span(value, start, at, after_slashes, wholes.contains(&start), out);
        }
    }
}

/// The first character boundary of `s` at or after `at`.
fn ceil_char_boundary(s: &str, mut at: usize) -> usize {
    while at < s.len() && !s.is_char_boundary(at) {
        at += 1;
    }
    at.min(s.len())
}

/// `s` cut to at most `most` bytes, at a character boundary.
fn at_most(s: &str, most: usize) -> &str {
    let mut end = most.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// The credentials in `value[start..at]`, read as what stands between the start of an address
/// and its `@`.
///
/// Two shapes hold a password, and nothing else does:
///
/// - after a `//` (or the `/` of an `https:/` missing one): `scheme://user:pass@host`, and a
///   token where the user goes, `https://TOKEN@host`;
/// - with no `//`: `user:pass@host/path`, a login that is a plain name, a host, and a path after
///   it, as `gea pr view u:pass@h/o/r` reads. `mailto:alice@corp.example`, `cc: bob@x.example`
///   and `Label:name@host` are none: no path follows, or the name is a scheme, or a space.
fn span(value: &str, start: usize, at: usize, after_slashes: bool, whole: bool, out: &mut Found) {
    let rest = &value[start..];
    // `https://h.example/src/a@b`: what follows the `//` is a host, and the `@` is in a path.
    // `// ask @bob` is a comment.
    if after_slashes && (opens_with_a_host(rest) || rest.starts_with(char::is_whitespace)) {
        return;
    }
    let span = &value[start..at];
    let spaced = span.contains(char::is_whitespace);
    if spaced && !after_slashes && !whole {
        return;
    }
    // A login is followed by a host: `ping @bob`, `Note: see @bob` are no address.
    let after = &value[at + 1..];
    let addressed = match after_slashes {
        true => !spaced || host_follows(after, whole),
        false => host_and_path_follow(after),
    };
    if !addressed {
        return;
    }
    let mut colons = 0;
    // Where the login before each `:` starts, and whether it holds a space: from the last `//`.
    let mut login_start = 0;
    let mut spaced_login = false;
    let mut previous = None;
    for (i, c) in span.char_indices() {
        if c == '/' && previous == Some('/') {
            login_start = i + 1;
            spaced_login = false;
        } else if c.is_whitespace() && i >= login_start {
            spaced_login = true;
        }
        previous = Some(c);
        if c != ':' {
            continue;
        }
        colons += 1;
        if colons > MOST_COLONS {
            break;
        }
        // The password is what follows the login's `:`; which `:` that is depends on the
        // reading, so each. `Note: ping @bob`: a password neither starts nor ends with a space,
        // and its login has none.
        let password = &span[i + 1..];
        let trimmed = !password.is_empty()
            && !password.starts_with(char::is_whitespace)
            && !password.ends_with(char::is_whitespace);
        // Without a `//`, the login is a plain name and no scheme: `mailto:alice@…` is none.
        // The login is what follows the last character a path, a key or a list puts before it:
        // `repos/o/r/u:pass@h/…`, `--owner=u:pass@h/…`.
        let login = span[..i].rsplit(['/', '=', ',', ';', '&', '?', '#', '(', '[']).next();
        let plain = after_slashes || login.is_some_and(is_plain_login);
        if trimmed && plain && !spaced_login && !is_no_password(&span[..i], password) {
            out.passwords.push(password.to_owned());
        }
    }
    // A token where a login goes: `https://TOKEN@h`. A login alone is no secret.
    if colons == 0 && after_slashes && !is_ssh(&value[..start]) && looks_like_a_token(span) {
        out.passwords.push(span.to_owned());
    }
}

/// Whether `s`, alone where a login goes, is a token rather than a name: twenty characters or
/// more of letters, digits, `-` and `_`, with both a letter and a digit in them, as Gitea's
/// tokens (forty hex digits) and other forges' are.
fn looks_like_a_token(s: &str) -> bool {
    s.len() >= 20
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && s.bytes().any(|b| b.is_ascii_digit())
        && s.bytes().any(|b| b.is_ascii_alphabetic())
}

/// Whether `login`, what stands before the `:` of a `user:pass@host/path` with no `//`, is a
/// plain name: letters, digits, `.`, `_` and `-`, and not a scheme such as `mailto`.
fn is_plain_login(login: &str) -> bool {
    const SCHEMES: &[&str] =
        &["mailto", "tel", "sip", "sips", "xmpp", "news", "urn", "data", "file", "http", "https"];
    !login.is_empty()
        && login.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !SCHEMES.iter().any(|s| login.eq_ignore_ascii_case(s))
}

/// The host name `after` starts with, read no further than a host can be long, and what follows
/// it: `None` when it holds what no host name does.
fn host_name(after: &str) -> Option<(&str, Option<char>)> {
    let head = at_most(after, LONGEST_HOST + 1);
    let end = head
        .find(|c: char| matches!(c, '/' | ':' | '?' | '#' | ',') || c.is_whitespace())
        .unwrap_or(head.len());
    if end > LONGEST_HOST {
        return None;
    }
    let name = &head[..end];
    let named = !name.is_empty()
        && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '.' | '_' | '[' | ']'));
    named.then(|| (name, head[end..].chars().next()))
}

/// Whether `after`, what follows an `@`, is a host and a path: `h.example/o/r`, `h:3000/o/r`.
fn host_and_path_follow(after: &str) -> bool {
    let Some((name, next)) = host_name(after) else { return false };
    match next {
        Some('/') => true,
        Some(':') => {
            let port = &after[name.len() + 1..];
            let digits = port.bytes().take(6).take_while(u8::is_ascii_digit).count();
            digits > 0 && port.as_bytes().get(digits) == Some(&b'/')
        }
        _ => false,
    }
}

/// Whether `after`, what follows an `@`, starts with a host: a name with a dot in it, or one a
/// path or a port follows, or one that ends a value that is an address whole (`u:pw@h`).
fn host_follows(after: &str, whole: bool) -> bool {
    let Some((name, next)) = host_name(after) else { return false };
    name.contains('.')
        || name.starts_with('[')
        || name.eq_ignore_ascii_case("localhost")
        || matches!(next, Some('/' | ':'))
        || (whole && next.is_none())
}

/// Whether the `:` between `before` and `after` is a scheme's, a port's or an IPv6 address's
/// rather than a login's: `https://h`, `h.example:3000/`, `[::1]`, or a password that is an
/// address of its own, `origin:https://h.example/`.
fn is_no_password(before: &str, after: &str) -> bool {
    if after.starts_with('/') && is_scheme_word(before) {
        return true;
    }
    // Only the start of `after` can be a scheme.
    let lead = at_most(after, 16);
    if let Some(scheme_end) = lead.find("://") {
        let scheme = &after[..scheme_end];
        if !scheme.is_empty()
            && is_scheme_word(scheme)
            && scheme.len() == last_word(scheme).len()
            && opens_with_a_host(&after[scheme_end + 3..])
        {
            return true;
        }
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
    let tail = &lead.as_bytes()[lead.len().saturating_sub(10)..];
    let tail = String::from_utf8_lossy(tail).to_ascii_lowercase();
    ["ssh://", "git+ssh://", "ssh+git://"].iter().any(|scheme| tail.ends_with(scheme))
}

/// Whether `rest` starts with what can only be a host: one with a dot, brackets or a port, or
/// this machine, with no `@` before the path that follows it.
fn opens_with_a_host(rest: &str) -> bool {
    let head = at_most(rest, LONGEST_HOST + 8);
    let Some(end) = head.find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace()) else {
        // Nothing but an authority: `h.example@x` is a login, not a host.
        return false;
    };
    let authority = &head[..end];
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
        // serde_json escapes otherwise than Rust does: a control character as `\u0001`, and
        // nothing beyond ASCII.
        let json_once = json(&encoded);
        out.push(json(&json_once));
        out.push(json_once);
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

/// `s` as serde_json writes it in a string, without its quotes.
fn json(s: &str) -> String {
    let s = serde_json::to_string(s).unwrap_or_default();
    s.get(1..s.len().saturating_sub(1)).unwrap_or_default().to_owned()
}

/// `s` inside a Rust string literal, without its quotes.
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
        "o/r@https://u:PW@h.test",
        "--owner=u:PW@h.test/o/r",
        "repos/o/r/u:PW@h.test/o/r",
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
        let typed = Typed::of(["https://u:reposit pages2@h.example/o/r"]);
        let said = typed.masked("check repository access, pages2 2: reposit");
        assert_eq!(said, "check repository access, <redacted> 2: <redacted>");
    }

    /// Bug this prevents: gea stalling before it starts on a large `--body`, a mail log with an
    /// address and a colon on every line, read once for each pair of them.
    #[test]
    fn a_large_body_is_read_in_linear_time() {
        let line = "Dec 23 10:00:01 mx postfix/smtp[123]: from user@mail.example to: \
                    other@h.example status: sent, via https://h.example/q@x.example\n";
        let body = line.repeat(100 * 1024 / line.len());
        let started = std::time::Instant::now();
        let _ = Typed::of([format!("--body={body}")]);
        let took = started.elapsed();
        assert!(took < std::time::Duration::from_millis(500), "{took:?}");
    }

    /// Bug this prevents: `https://alice@h.example/o/r`, a login and no password, taken for a
    /// secret, so `alice` was masked in everything gea said. A token is one, where it is long
    /// and looks like one.
    #[test]
    fn a_login_alone_is_no_secret_and_a_token_is() {
        assert!(Typed::of(["https://alice@h.example/o/r"]).is_empty());
        assert!(Typed::of(["https://alice.smith@h.example/o/r"]).is_empty());
        let token = "https://0123456789abcdef0123456789abcdef01234567@h.example/o/r";
        let said =
            Typed::of([token]).masked("GET https://0123456789abcdef0123456789abcdef01234567@h");
        assert_eq!(said, "GET https://<redacted>@h");
    }

    /// Bug this prevents: a password masked inside a longer word: `alice` in `malice`.
    #[test]
    fn a_password_is_never_masked_inside_a_word() {
        let typed = Typed::of(["https://u:alice@h.example/o/r"]);
        assert_eq!(typed.masked("malice, alice"), "malice, <redacted>");
        assert_eq!(typed.masked_whole("malices alice."), "malices <redacted>.");
        assert_eq!(typed.masked("u%3Aalice%40h"), "u%3A<redacted>%40h");
        // `%` and two letters is no escape: `%zzalice` is a word.
        assert_eq!(typed.masked("%zzalice"), "%zzalice");
    }

    /// Bug this prevents: a password next to a colour's escape sequence left unmasked, the
    /// sequence's last letter taken for a letter of a word.
    #[test]
    fn an_escape_sequence_is_a_boundary() {
        let typed = Typed::of(["https://u:s3cr3t z9tail@h.example/o/r"]);
        let said = typed.masked("\u{1b}[33ms3cr3t\u{1b}[0m and \u{1b}[1mz9tail\u{1b}[0m");
        assert!(!said.contains("s3cr3t") && !said.contains("z9tail"), "{said:?}");
    }

    /// Bug this prevents: a piece masked twice in a row only once, its neighbour's edge read
    /// from what was already masked rather than from the text.
    #[test]
    fn pieces_side_by_side_are_each_judged_by_the_text() {
        let typed = Typed::of(["https://u:s3cr3t,z9tail@h.example/o/r"]);
        assert_eq!(typed.masked("as3cr3t z9tail"), "as3cr3t <redacted>");
        assert_eq!(typed.masked("z9tail z9tail"), "<redacted> <redacted>");
    }

    /// Bug this prevents: standard output, a document a program reads, with a common word or a
    /// number masked out of it because it is a piece of a password. Only a whole password is
    /// masked there, and a piece is masked on stderr only when it is long and no number.
    #[test]
    fn pieces_are_for_stderr_and_long() {
        let typed = Typed::of(["https://u:s3cr3t,z9tail,123456,the@h.example/o/r"]);
        assert_eq!(typed.masked_whole("s3cr3t and z9tail"), "s3cr3t and z9tail");
        assert_eq!(typed.masked("s3cr3t 123456 the"), "<redacted> 123456 the");
    }

    /// Bug this prevents: a line that is not UTF-8 changed by masking it.
    #[test]
    fn bytes_that_are_not_text_pass_unchanged() {
        let typed = Typed::of(["https://u:s3cr3t z9tail@h.example/o/r"]);
        let said = typed.masked_bytes(b"\xff\xfe s3cr3t z9tail \xff");
        assert_eq!(said, b"\xff\xfe <redacted> \xff".to_vec());
    }

    /// Bug this prevents: an address in prose read as a login and a password, so a word of it
    /// was masked in everything gea said. Without a `//`, only `user:pass@host/path` is one.
    #[test]
    fn a_colon_before_an_address_is_no_login() {
        for text in [
            "mailto:alice@corp.example",
            "write to mailto:alice@corp.example/x",
            "Label:name@host.example",
            "cc: bob@x.example, dd: carol@y.example",
            "Reviewed-by:alice@corp.example",
            "ref:main@h.example",
        ] {
            let typed = Typed::of([text]);
            assert!(typed.is_empty(), "{text}: {typed:?}");
        }
        let typed = Typed::of(["u:s3cr3t@h.example/o/r"]);
        assert_eq!(typed.masked("u:s3cr3t@h"), "u:<redacted>@h");
    }

    /// Bug this prevents: a short password, a word or a number, masked out of a document on
    /// standard output wherever it stood as a word of its own.
    #[test]
    fn a_short_password_is_masked_on_stderr_only() {
        let typed = Typed::of(["https://u:pw1@h.example/o/r"]);
        assert_eq!(typed.masked_whole("pw1 is a word"), "pw1 is a word");
        assert_eq!(typed.masked("pw1 is a word"), "<redacted> is a word");
    }

    /// Bug this prevents: gea stalling before it starts on a long list of addresses with no space
    /// in it, each `@` read back to the start of the list and each host read to its end.
    #[test]
    fn a_long_list_of_addresses_is_read_in_linear_time() {
        let list: Vec<String> = (0..9000).map(|i| format!("user{i}@mail{i}.example")).collect();
        let list = list.join(",");
        assert!(list.len() > 128 * 1024);
        let started = std::time::Instant::now();
        let typed = Typed::of([format!("--to={list}")]);
        let took = started.elapsed();
        assert!(typed.is_empty(), "{typed:?}");
        assert!(took < std::time::Duration::from_millis(500), "{took:?}");
    }

    /// Bug this prevents: a password with a character JSON escapes otherwise than Rust does
    /// printed in a JSON error report.
    #[test]
    fn a_password_is_masked_as_json_spells_it() {
        let typed = Typed::of(["https://u:s3cr3t\u{1}z9tail@h.example/o/r"]);
        let inner = serde_json::to_string("s3cr3t\u{1}z9tail").unwrap();
        let twice = serde_json::to_string(&inner).unwrap();
        assert_eq!(typed.masked_whole(&inner), "\"<redacted>\"");
        let said = typed.masked_whole(&twice);
        assert!(!said.contains("s3cr3t"), "{said}");
    }
}
