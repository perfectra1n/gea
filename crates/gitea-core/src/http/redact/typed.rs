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
    /// What standard output masks: every spelling of each whole credential, and a short one
    /// only inside its own address ([`Typed::masked_whole`]).
    stdout: Matcher,
    /// What standard error masks: every spelling of each credential four characters or longer,
    /// and the long pieces of a password, as a reader that split it at one of its characters
    /// prints one alone ([`Typed::masked`]).
    stderr: Matcher,
}

/// The needles looked for in one pass, by one automaton.
#[derive(Debug, Default, Clone)]
struct Matcher {
    automaton: Option<aho_corasick::AhoCorasick>,
    needles: Vec<Needle>,
    /// The longest needle's length.
    longest: usize,
    /// Whether a needle holds a newline.
    spans_lines: bool,
    /// The automaton could not be built: everything is masked, and gea refuses to start.
    broken: bool,
}

/// What builds a matcher's automaton: aho-corasick, or in a test one that fails.
type Build = fn(&[Needle]) -> Option<aho_corasick::AhoCorasick>;

fn build(needles: &[Needle]) -> Option<aho_corasick::AhoCorasick> {
    aho_corasick::AhoCorasick::new(needles.iter().map(|n| &n.text)).ok()
}

/// One spelling looked for, and how much of each end of it is kept: `:pw@` keeps its `:` and
/// its `@`, so a short password is masked in its address and nowhere else.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Needle {
    text: Vec<u8>,
    keep_before: usize,
    keep_after: usize,
}

impl Needle {
    fn whole(text: String) -> Self {
        Self { text: text.into_bytes(), keep_before: 0, keep_after: 0 }
    }
}

impl Matcher {
    fn of(needles: Vec<Needle>, build: Build) -> Self {
        // A needle found inside the mask itself would mask a mask.
        let needles: Vec<Needle> =
            needles.into_iter().filter(|n| !contains(MASK.as_bytes(), &n.text)).collect();
        let longest = needles.iter().map(|n| n.text.len()).max().unwrap_or(0);
        let spans_lines = needles.iter().any(|n| n.text.contains(&b'\n'));
        if needles.is_empty() {
            return Self { needles, ..Self::default() };
        }
        let automaton = build(&needles);
        let broken = automaton.is_none();
        Self { automaton, needles, longest, spans_lines, broken }
    }

    /// `text` with every needle masked where it does not stand inside a longer word, or `None`
    /// when it is nowhere so. Every match is found, overlapping ones included, so a match that
    /// stands inside a word hides no other; of those that stand alone, the leftmost and then the
    /// longest is masked.
    fn masked(&self, text: &[u8]) -> Option<Vec<u8>> {
        // Fail closed: what could not be looked for is masked whole.
        if self.broken {
            return (!text.is_empty()).then(|| MASK.as_bytes().to_vec());
        }
        let automaton = self.automaton.as_ref()?;
        // What is already masked is no text to mask again.
        // Matches come in order of their ends, and the masks in order: a cursor walks them.
        let masks: Vec<std::ops::Range<usize>> = find_all(text, MASK.as_bytes());
        let mut mask = 0;
        let mut alone: Vec<(usize, usize, &Needle)> = Vec::new();
        for found in automaton.find_overlapping_iter(text) {
            let needle = &self.needles[found.pattern().as_usize()];
            let (at, end) = (found.start(), found.end());
            // Masks wholly before this match are behind every later one too, as the longest
            // needle is shorter than any gap the cursor skips back over.
            while masks.get(mask).is_some_and(|m| m.end + self.longest <= end) {
                mask += 1;
            }
            let overlaps = masks[mask..].iter().take_while(|m| m.start < end).any(|m| at < m.end);
            if overlaps {
                continue;
            }
            if stands_alone(text, at, end, needle) {
                alone.push((at, end, needle));
            }
        }
        if alone.is_empty() {
            return None;
        }
        alone.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
        // Overlapping matches are one range, masked to the end of the last: what two passwords
        // share is no reason to print the rest of the second.
        let mut ranges: Vec<(usize, usize, usize, usize)> = Vec::new();
        for (at, end, needle) in alone {
            match ranges.last_mut() {
                Some(last) if at < last.1 => {
                    if end > last.1 {
                        last.1 = end;
                        last.3 = needle.keep_after;
                    }
                }
                _ => ranges.push((at, end, needle.keep_before, needle.keep_after)),
            }
        }
        let mut out = Vec::with_capacity(text.len());
        let mut copied = 0;
        for (at, end, keep_before, keep_after) in ranges {
            out.extend_from_slice(&text[copied..at]);
            out.extend_from_slice(&text[at..at + keep_before]);
            out.extend_from_slice(MASK.as_bytes());
            out.extend_from_slice(&text[end - keep_after..end]);
            copied = end;
        }
        out.extend_from_slice(&text[copied..]);
        Some(out)
    }

    fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }

    fn longest(&self) -> usize {
        self.longest
    }

    /// Where `held` may be cut at or before `cut` with no match that [`Matcher::masked`] masks
    /// cut in two: before the run of overlapping ones that straddles the cut. It moves back once,
    /// and no further than twice the longest needle, so a line of nothing but matches (`------`)
    /// is still passed on in parts.
    fn cut(&self, held: &[u8], cut: usize) -> usize {
        let Some(automaton) = self.automaton.as_ref() else { return cut };
        let floor = cut.saturating_sub(2 * self.longest());
        let mut found: Vec<(usize, usize)> = automaton
            .find_overlapping_iter(&held[floor..])
            .map(|m| (floor + m.start(), floor + m.end(), &self.needles[m.pattern().as_usize()]))
            .filter(|&(at, end, needle)| stands_alone(held, at, end, needle))
            .map(|(at, end, _)| (at, end))
            .collect();
        found.sort_unstable();
        let mut run: Option<(usize, usize)> = None;
        for (at, end) in found {
            run = match run {
                Some((start, last)) if at < last => Some((start, last.max(end))),
                _ if at >= cut => break,
                _ => Some((at, end)),
            };
            if let Some((start, last)) = run
                && start < cut
                && last > cut
            {
                // The run may go on past this match; its start is where to cut.
                let _ = last;
                return start.max(floor);
            }
        }
        cut
    }
}

/// The longest escape [`escape_at`] reads.
const LONGEST_ESCAPE: usize = 32;

/// The escape gea's output writes that starts at `text[i]`, its longest reading: a `%XX`
/// percent escape, or one encoded again and again (`%25XX`, `%2525XX`); a backslash escape (`\`
/// and a letter, `\xXX`, `\uXXXX`, `\u{…}`); a caret (`^A`, `^?`); a colour (`ESC [ … m`). One
/// cut short by the end of `text` reaches its end. The one grammar of escapes: a word ends
/// before one ([`ends_a_word`]), and no cut falls inside one ([`escape_start`]).
fn escape_at(text: &[u8], i: usize) -> Option<std::ops::Range<usize>> {
    let rest = &text[i..];
    let hex = |b: &u8| b.is_ascii_hexdigit();
    let end = |len: usize| Some(i..(i + len).min(text.len()));
    match *rest.first()? {
        b'%' => {
            let mut len = 1;
            while let Some(pair) = rest.get(len..len + 2) {
                if !pair.iter().all(hex) {
                    break;
                }
                len += 2;
                // Only a `%` encoded again (`25`) goes on to another pair.
                if pair != b"25" {
                    break;
                }
            }
            (len > 1 || rest.len() < 3).then(|| i..i + len.max(rest.len().min(3)))
        }
        b'\\' => match rest.get(1) {
            None => end(1),
            Some(b'x') => rest[2..].iter().take(2).all(hex).then(|| i..(i + 4).min(text.len())),
            Some(b'u') if rest.get(2) == Some(&b'{') => {
                let close = rest[3..].iter().take(9).position(|&b| b == b'}');
                match close {
                    Some(at) if rest[3..3 + at].iter().all(hex) => end(3 + at + 1),
                    None if rest[3..].iter().take(9).all(hex) && rest.len() < 12 => end(rest.len()),
                    _ => None,
                }
            }
            Some(b'u') => rest[2..].iter().take(4).all(hex).then(|| i..(i + 6).min(text.len())),
            Some(c) if c.is_ascii_alphanumeric() => end(2),
            _ => None,
        },
        b'^' => match rest.get(1) {
            None => end(1),
            Some(b'@'..=b'_' | b'?') => end(2),
            _ => None,
        },
        0x1b => {
            let params = rest
                .get(2..)
                .map_or(0, |p| p.iter().take_while(|b| b.is_ascii_digit() || **b == b';').count());
            match (rest.get(1), rest.get(2 + params)) {
                (None, _) | (Some(b'['), None) => end(rest.len()),
                (Some(b'['), Some(b'm')) => end(2 + params + 1),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether an escape that starts at `start` can end at `end`: for a percent escape, after any of
/// its pairs (`%25` is a `%` of its own, and the start of `%253A`).
fn escape_ends(text: &[u8], start: usize, end: usize) -> bool {
    let Some(longest) = escape_at(text, start) else { return false };
    if text[start] != b'%' {
        return longest.end == end;
    }
    end > start + 1 && end <= longest.end && (end - start - 1).is_multiple_of(2)
}

/// Where an escape that `cut` falls inside starts ([`escape_at`]), or `cut`.
fn escape_start(held: &[u8], cut: usize) -> usize {
    let from = cut.saturating_sub(LONGEST_ESCAPE);
    (from..cut).find(|&start| escape_at(held, start).is_some_and(|r| r.end > cut)).unwrap_or(cut)
}

/// Whether `needle` occurs in `hay`.
fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Every place `needle` occurs in `hay`.
fn find_all(hay: &[u8], needle: &[u8]) -> Vec<std::ops::Range<usize>> {
    if hay.len() < needle.len() {
        return Vec::new();
    }
    (0..=hay.len() - needle.len())
        .filter(|&at| &hay[at..at + needle.len()] == needle)
        .map(|at| at..at + needle.len())
        .collect()
}

/// Whether the match of `needle` at `at..end` in `text` stands alone, as [`Matcher::masked`]
/// masks it: not inside a longer word, unless its address's own delimiters are around it.
fn stands_alone(text: &[u8], at: usize, end: usize, needle: &Needle) -> bool {
    let delimited = needle.keep_before > 0;
    let starts_word = !delimited && needle.text.first().is_some_and(|&b| in_a_word(b));
    let ends_word = !delimited && needle.text.last().is_some_and(|&b| in_a_word(b));
    (!starts_word || ends_a_word(text, at))
        && (!ends_word || starts_after_a_word(&text[end..]) || text[end..].starts_with(b"\x1b["))
}

/// The needles for `secret` inside its own address alone, `:secret@`, in every spelling a
/// credential has ([`ENCODINGS`] and [`CHAINS`]): the address encoded whole (`%3Asecret%40`,
/// `%3Aa+b%40`) or the password alone (`:a%20b@`), and each escaped as output escapes it. Its
/// delimiters are kept.
fn in_its_address(secret: &str) -> Vec<Needle> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (_, encode) in ENCODINGS {
        let (colon, at) = (encode(":"), encode("@"));
        let whole = (encode(&format!(":{secret}@")), colon.len(), at.len());
        let alone = (format!(":{}@", encode(secret)), 1, 1);
        for (text, keep_before, keep_after) in [whole, alone] {
            for chain in CHAINS {
                // `:` and `@` pass every escaping as they are, so the ends stay as long.
                let text = escaped(&text, chain);
                if seen.insert(text.clone()) {
                    out.push(Needle { text: text.into_bytes(), keep_before, keep_after });
                }
            }
        }
    }
    out
}

/// The shortest piece of a password looked for on its own. A shorter one is too likely to be
/// some other word of a message, and says too little of the password to matter.
const SHORTEST_PIECE: usize = 6;

/// The shortest password looked for on its own; a shorter one, or one of digits only, is looked
/// for only inside its own address (`:pw@`), as no number or short word of a message is one.
const SHORTEST_NEEDLE: usize = 4;

/// The shortest password standard output looks for on its own. A shorter one (`admin`) is as
/// likely a word of the document a command printed, and is masked there in its address alone.
const SHORTEST_ON_STDOUT: usize = 8;

/// The most needles of each kind beyond what every credential has (its own spelling and its
/// primary encodings): the other spellings of whole credentials, the most telling first, and
/// the pieces.
const MOST_NEEDLES: usize = 64;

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

/// Whether a reader may split a password at `c`: one of [`SPLITS`], or a control character (C0,
/// DEL, C1), which a message shows escaped, in caret form.
fn splits(c: char) -> bool {
    SPLITS.contains(&c) || c.is_control()
}

impl Typed {
    /// The credentials in `values`: arguments as typed, and the addresses the environment holds.
    ///
    /// Two shapes hold one. `scheme://user:pass@host` (or `//user:pass@`, an `https:/` missing a
    /// slash, a token where the user goes) anywhere in a value, a sentence included; and
    /// `user:pass@host/path` with no `//`, only as the whole value or the whole of what follows a
    /// leading `key=` or `--flag=`, with no space anywhere in it. Nothing else in a sentence is
    /// read for a password, and a password with a space in it is one only after a `//`.
    pub fn of<S: AsRef<str>>(values: impl IntoIterator<Item = S>) -> Self {
        Self::of_with(values, build)
    }

    /// [`Typed::of`] as it is when its automata cannot be built: broken, for a test of what
    /// refuses to run then.
    #[doc(hidden)]
    pub fn unbuildable<S: AsRef<str>>(values: impl IntoIterator<Item = S>) -> Self {
        Self::of_with(values, |_| None)
    }

    /// [`Typed::of`] with the automata built by `build`.
    fn of_with<S: AsRef<str>>(values: impl IntoIterator<Item = S>, build: Build) -> Self {
        let mut found = Found::default();
        for value in values {
            let value = value.as_ref();
            // Nearly every argument there is.
            if value.contains('@') {
                secrets_in(value, &mut found);
            }
        }
        let mut passwords = found.passwords;
        passwords.sort();
        passwords.dedup();
        let mut stdout = Needles::default();
        let mut stderr = Needles::default();
        // What each password may have besides what it must, a fair share of the cap.
        let share = MOST_NEEDLES.div_ceil(passwords.len().max(1));
        // Each password's pieces, longest first.
        let mut pieces: Vec<Vec<String>> = Vec::new();
        for secret in &passwords {
            let length = secret.chars().count();
            if length < SHORTEST_NEEDLE || secret.bytes().all(|b| b.is_ascii_digit()) {
                let address = in_its_address(secret);
                stdout.add(address.clone());
                stderr.add(address);
                continue;
            }
            if length < SHORTEST_ON_STDOUT {
                stdout.add(in_its_address(secret));
            }
            let spelled = Spelled::of(secret, share);
            if length >= SHORTEST_ON_STDOUT {
                stdout.add(spelled.must.iter().chain(&spelled.may).cloned().map(Needle::whole));
            }
            stderr.add(spelled.must.into_iter().chain(spelled.may).map(Needle::whole));
            let long = |p: &&str| {
                p.chars().count() >= SHORTEST_PIECE && !p.bytes().all(|b| b.is_ascii_digit())
            };
            let mut own: Vec<String> = Vec::new();
            for variant in &spelled.variants {
                own.extend(variant.split(splits).filter(long).map(str::to_owned));
            }
            own.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            own.dedup();
            own.retain(|p| p != MASK);
            pieces.push(own);
        }
        // Round and round the passwords, each one's longest left first, to the cap: no
        // password's pieces take every place.
        let mut kept_pieces: Vec<String> = Vec::new();
        let longest_list = pieces.iter().map(Vec::len).max().unwrap_or(0);
        'all: for round in 0..longest_list {
            for own in &pieces {
                if kept_pieces.len() == MOST_NEEDLES {
                    break 'all;
                }
                if let Some(piece) = own.get(round)
                    && !kept_pieces.contains(piece)
                {
                    kept_pieces.push(piece.clone());
                }
            }
        }
        stderr.add(kept_pieces.into_iter().map(Needle::whole));
        Self { stdout: Matcher::of(stdout.kept, build), stderr: Matcher::of(stderr.kept, build) }
    }

    pub fn is_empty(&self) -> bool {
        !self.is_broken() && self.stderr.is_empty() && self.stdout.is_empty()
    }

    /// Whether what was collected could not be made ready to look for: then everything is
    /// masked, and gea refuses to run rather than print what it cannot mask.
    pub fn is_broken(&self) -> bool {
        self.stdout.broken || self.stderr.broken
    }

    /// `text` with every spelling of a credential masked, and every long piece of a password:
    /// for standard error, where a message may have split one.
    pub fn masked<'a>(&self, text: &'a str) -> Cow<'a, str> {
        masked_str(&self.stderr, text)
    }

    /// `text` with every spelling of a whole credential masked, and no piece: for standard
    /// output, where what is printed is what was asked for, and a word of it is not a password.
    pub fn masked_whole<'a>(&self, text: &'a str) -> Cow<'a, str> {
        masked_str(&self.stdout, text)
    }

    /// [`Typed::masked`] on bytes, which need not be UTF-8: what is not a credential passes
    /// unchanged.
    pub fn masked_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        self.masked_in(bytes, true)
    }

    /// [`Typed::masked_whole`] on bytes.
    pub fn masked_whole_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        self.masked_in(bytes, false)
    }

    /// `bytes` masked as standard error (`stderr`) or standard output masks them.
    pub fn masked_in(&self, bytes: &[u8], stderr: bool) -> Vec<u8> {
        self.matcher(stderr).masked(bytes).unwrap_or_else(|| bytes.to_vec())
    }

    /// Whether a credential standard error (`stderr`) or output looks for holds a newline, so a
    /// writer passing on whole lines must keep back what could be the start of one.
    pub fn spans_lines(&self, stderr: bool) -> bool {
        self.matcher(stderr).spans_lines
    }

    /// Whether anything is masked on standard output.
    pub fn masks_whole(&self) -> bool {
        !self.stdout.is_empty()
    }

    /// The length of the longest needle standard error (`stderr`) or output looks for: a writer
    /// that passes on what it holds in parts keeps that much less one back, so that no credential
    /// is cut in two.
    pub fn longest(&self, stderr: bool) -> usize {
        self.matcher(stderr).longest()
    }

    /// Where `held` may be cut at or before `cut` without cutting in two a credential (or on
    /// standard error a piece of one) that it holds whole.
    ///
    /// Nor inside a `%XX` escape or a colour's escape sequence: either may be what makes a
    /// password after it a word of its own, and the part after the cut would not see it.
    pub fn cut(&self, held: &[u8], cut: usize, stderr: bool) -> usize {
        let matcher = self.matcher(stderr);
        // Each step moves back before what it would cut, a match or an escape; together they
        // move no further back than twice the longest needle and an escape sequence.
        let floor = cut.saturating_sub(2 * matcher.longest() + 32);
        let mut at = cut;
        for _ in 0..4 {
            let next = escape_start(held, matcher.cut(held, at));
            if next == at {
                break;
            }
            at = next;
        }
        at.max(floor)
    }

    fn matcher(&self, stderr: bool) -> &Matcher {
        if stderr { &self.stderr } else { &self.stdout }
    }
}

/// The needles of one stream as they are gathered, each once: what every credential must have,
/// and its share of the others ([`Spelled`]).
#[derive(Default)]
struct Needles {
    kept: Vec<Needle>,
    seen: std::collections::BTreeSet<Vec<u8>>,
}

impl Needles {
    fn add(&mut self, needles: impl IntoIterator<Item = Needle>) {
        for needle in needles {
            if needle.text.is_empty() || needle.text == MASK.as_bytes() {
                continue;
            }
            if self.seen.insert(needle.text.clone()) {
                self.kept.push(needle);
            }
        }
    }
}

fn masked_str<'a>(matcher: &Matcher, text: &'a str) -> Cow<'a, str> {
    match matcher.masked(text.as_bytes()) {
        None => Cow::Borrowed(text),
        // A needle is UTF-8 and so starts on a character, and the mask is ASCII.
        Some(bytes) => Cow::Owned(
            String::from_utf8(bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
        ),
    }
}

/// A byte of a word: a letter, a digit, `_`, or a byte of a character beyond ASCII.
fn in_a_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Whether a word starts at `text[at]`: nothing before it, no letter or digit, or an escape
/// gea's output writes ([`escape_at`]) that ends there.
fn ends_a_word(text: &[u8], at: usize) -> bool {
    let Some(&last) = text[..at].last() else { return true };
    if !in_a_word(last) {
        return true;
    }
    (at.saturating_sub(LONGEST_ESCAPE)..at).any(|start| escape_ends(text, start, at))
}

/// Whether what `after` starts with leaves a word ending before it.
fn starts_after_a_word(after: &[u8]) -> bool {
    after.first().is_none_or(|&b| !in_a_word(b))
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

/// Every credential `value` holds in the two shapes [`Typed::of`] reads.
fn secrets_in(value: &str, out: &mut Found) {
    after_slashes(value, out);
    let value = value.trim();
    bare(value, out);
    if let Some((key, right)) = value.split_once('=')
        && !key.is_empty()
        && !key.contains(char::is_whitespace)
    {
        bare(right, out);
    }
}

/// `user:pass@host/path`, a value whole: a plain login, its password, and after the `@` a host
/// and a path. The `@` is the last one a host and a path follow, as a password may hold one.
fn bare(value: &str, out: &mut Found) {
    if value.contains(char::is_whitespace) {
        return;
    }
    // The first `@` an authority follows ends the userinfo: a password may hold an `@`, which
    // no host follows, and a path after the authority may hold one too (`…/@scope/pkg`).
    for (at, _) in value.match_indices('@') {
        let Some((login, password)) = split_userinfo(&value[..at]) else { continue };
        // `C:/…/node_modules/@types/…` is a path: no password starts with a `/`.
        if password.is_empty() || password.starts_with('/') || !is_plain_login(login) {
            continue;
        }
        let digits = password.bytes().take_while(u8::is_ascii_digit).count();
        let port_shaped = digits > 0 && password.as_bytes().get(digits) == Some(&b'/');
        let after = &value[at + 1..];
        // `name:digits/…@X` reads as a host and a port too: a login only before a host and a
        // path (`gitea:3000/o/r/issues?q=@me` is none). Anything else is a login before an
        // authority, or before a dotted host with nothing after it: the `:` is what no mail
        // address has (`user:pass@h.example`, where `name@h.example` is none).
        let authority = if port_shaped {
            host_and_path_follow(after)
        } else {
            authority_follows(after) || bare_host(after)
        };
        if !authority {
            continue;
        }
        // An authority follows the `@`, so `john.doe:2024/…` is a login and a password, not a
        // host and a port.
        if !is_no_password(login, password, false) {
            out.passwords.push(password.to_owned());
        }
        return;
    }
}

/// `userinfo` as a login and a password: at the first `:` after the login's last `@`, so a
/// login may be a mail address (`alice@corp.com:pass`), or at its first `:` when none follows
/// one, as a password may hold an `@` (`u:pa@ss`).
fn split_userinfo(userinfo: &str) -> Option<(&str, &str)> {
    if let Some(last_at) = userinfo.rfind('@')
        && let Some(colon) = userinfo[last_at..].find(':')
    {
        let colon = last_at + colon;
        return Some((&userinfo[..colon], &userinfo[colon + 1..]));
    }
    userinfo.split_once(':')
}

/// Whether `after` is a dotted host name, a real one ([`is_a_host`]), with nothing after it.
fn bare_host(after: &str) -> bool {
    host_name(after).is_some_and(|(name, next)| next.is_none() && is_a_host(name))
}

/// Every credential after a `//` in `value`: for each `@`, read from a few places a `//` (or the
/// `/` of an `https:/` missing one) puts before it, in one pass and a bounded span, so a large
/// body is read in time linear in its size.
fn after_slashes(value: &str, out: &mut Found) {
    let mut word = 0;
    // Each place right after a `//`, or after the `/` of an `https:/` that lacks one.
    let mut slashes: Vec<usize> = Vec::new();
    let mut prev = None;
    for (at, c) in value.char_indices() {
        let next = at + c.len_utf8();
        if c == '@' && !slashes.is_empty() {
            at_sign(value, at, word, &slashes, out);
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

/// The credentials an `@` at `at` may end: read from each `//` in its word, and, as an address
/// with a space in its password, from the last `//` before the word.
fn at_sign(value: &str, at: usize, word: usize, slashes: &[usize], out: &mut Found) {
    // Every start is within the longest span: a word longer than that is read from there.
    let floor = ceil_char_boundary(value, at.saturating_sub(LONGEST_SPAN));
    let word = word.max(floor);
    let first_in_word = slashes.partition_point(|&s| s < word);
    let in_word = slashes[first_in_word..].iter().rev().take(MOST_STARTS);
    let before_word = slashes[..first_in_word].last().filter(|&&s| s >= floor);
    for &start in in_word.chain(before_word) {
        if start < at {
            span(value, start, at, out);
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

/// The credentials in `value[start..at]`, what stands between a `//` and an `@`: the password
/// after a login's `:`, or a token where the login goes.
fn span(value: &str, start: usize, at: usize, out: &mut Found) {
    let rest = &value[start..];
    // `// ask @bob` is a comment.
    if rest.starts_with(char::is_whitespace) {
        return;
    }
    let span = &value[start..at];
    let after = &value[at + 1..];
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
        // reading, so each. A password neither starts nor ends with a space, and its login has
        // none.
        let password = &span[i + 1..];
        let trimmed = !password.is_empty()
            && !password.starts_with(char::is_whitespace)
            && !password.ends_with(char::is_whitespace);
        if trimmed && !spaced_login && logs_in(&span[..i], password, after) {
            out.passwords.push(password.to_owned());
        }
    }
    // A token where a login goes: `https://TOKEN@h`. A login alone is no secret.
    if colons == 0 && !is_ssh(&value[..start]) && looks_like_a_token(span) {
        out.passwords.push(span.to_owned());
    }
}

/// Whether `login:password@after`, read from right after a `//`, is a login and a password.
///
/// - A `/`, `?` or `#` before the `:` puts it in a path or a query, where it needs a real host
///   after the `@` ([`host_follows`]): `…/packages/@scope/pkg` is a path's.
/// - Where the address starts, `name:digits/…@X` reads as a host and a port too: it is a login
///   and a password only when a host and a path follow the `@`, any host, one word included
///   (`john.doe:2024/pass@gitea/o/r`); else it is a host and a port and holds none
///   (`gitea:3000/o/r/issues?q=@me`, `registry:5000/img@sha256:…`).
/// - Anything else there is a login and a password before any host name.
fn logs_in(login: &str, password: &str, after: &str) -> bool {
    let in_a_path = login.contains(['/', '?', '#']);
    let digits = password.bytes().take_while(u8::is_ascii_digit).count();
    let port_shaped = digits > 0 && password.as_bytes().get(digits) == Some(&b'/');
    let host = if in_a_path {
        host_follows(after)
    } else if port_shaped {
        host_and_path_follow(after)
    } else {
        host_name(after).is_some()
    };
    // A host follows the `@`, so `john.doe:2024/…` is no host and port, but `localhost:3000/…`
    // and an IP's are whatever follows ([`is_no_password`]).
    host && (!password.contains(char::is_whitespace) || host_name(after).is_some())
        && !is_no_password(login, password, false)
}

/// Whether `after`, what follows an `@`, is a host of any shape and a path after it
/// (`gitea/o/r`, `gitea:3000/o/r`).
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
/// login: a name of userinfo's characters, as [`crate::types::carries_credentials`] reads one,
/// or none (`:TOKEN@host/…`), or a mail address (`alice@corp.com`); and no scheme (`mailto`).
fn is_plain_login(login: &str) -> bool {
    const SCHEMES: &[&str] =
        &["mailto", "tel", "sip", "sips", "xmpp", "news", "urn", "data", "file", "http", "https"];
    let name = match login.split_once('@') {
        Some((name, host)) => {
            let mail = !name.is_empty() && host.contains('.') && is_a_host(host);
            if !mail || !crate::types::instance_url::is_host_name(host) {
                return false;
            }
            name
        }
        None => login,
    };
    crate::types::instance_url::is_plausible_user(name)
        && !SCHEMES.iter().any(|s| login.eq_ignore_ascii_case(s))
}

/// Whether `after`, what follows the `@` of a value that is an address whole, is its authority:
/// a host name of any shape ([`crate::types::instance_url::is_host_name`]), a bracketed address, with a path,
/// a query or a fragment after it, or a `:PORT` with or without one; or `localhost`, whatever
/// follows. A dotted name alone (`team@example.com`) is as much a mail address, and is none
/// here: [`bare_host`] takes it after a login and a password.
fn authority_follows(after: &str) -> bool {
    let head = at_most(after, LONGEST_HOST + 8);
    let end = head.find(['/', '?', '#']).unwrap_or(head.len());
    let authority = &head[..end];
    let ends = end < head.len();
    let (host, port) = match authority.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((inside, rest)) if !inside.is_empty() => (&authority[..inside.len() + 2], rest),
            _ => return false,
        },
        None => authority.split_once(':').map_or((authority, ""), |(h, p)| (h, p)),
    };
    let bracketed = host.starts_with('[');
    if !bracketed && !crate::types::instance_url::is_host_name(host) {
        return false;
    }
    let port = port.strip_prefix(':').unwrap_or(port);
    let with_port = !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit());
    if !port.is_empty() && !with_port {
        return false;
    }
    with_port || ends || host.eq_ignore_ascii_case("localhost") || (bracketed && ends)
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
    let bracketed = name.starts_with('[') && name.ends_with(']') && name.len() > 2;
    let named = bracketed || crate::types::instance_url::is_host_name(name);
    named.then(|| (name, head[end..].chars().next()))
}

/// Whether `name` can only be a host: a dotted name, a bracketed address, or this machine. A
/// word alone (`@scope/pkg`, `@types/x`) is a path's.
fn is_a_host(name: &str) -> bool {
    let dotted = name.contains('.') && !name.starts_with('.') && !name.ends_with('.');
    dotted
        || (name.starts_with('[') && name.ends_with(']'))
        || name.eq_ignore_ascii_case("localhost")
}

/// Whether `after`, what follows an `@`, starts with a host ([`is_a_host`]).
fn host_follows(after: &str) -> bool {
    host_name(after).is_some_and(|(name, _)| is_a_host(name))
}

/// Whether the `:` between `before` and `after` is a scheme's, a port's or an IPv6 address's
/// rather than a login's: `https://h`, `h.example:3000/`, `[::1]`, or a password that is an
/// address of its own, `origin:https://h.example/`.
///
/// `port` is whether a host and a port is a reading: not when a host follows the `@`.
fn is_no_password(before: &str, after: &str, port: bool) -> bool {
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
    // `localhost:3000/…`, `127.0.0.1:3000/…`, `[::1]:3000/…` are a host and a port whatever
    // follows: no login is spelled so. A dotted name is one only when no host follows the `@`.
    let machine = segment.eq_ignore_ascii_case("localhost")
        || segment.ends_with(']')
        || (!segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
    let port = (port || machine)
        && digits > 0
        && matches!(after.as_bytes().get(digits), None | Some(b'/' | b'?' | b'#'));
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
/// `/` (`gea api`) or taken away as a shell's escape (an alias's words), spaces turned into `-`
/// as a wiki page's title has them, or into `+`.
fn variants(secret: &str) -> Vec<String> {
    let decoded = super::percent_decoded(secret).into_owned();
    let mut out = Vec::new();
    for base in [secret.to_owned(), decoded] {
        out.push(base.clone());
        out.push(base.replace('\\', "/"));
        out.push(base.replace('\\', ""));
        out.push(base.replace(' ', "-"));
        out.push(base.replace(' ', "+"));
    }
    out
}

/// The spellings of one credential: what it must have, and what it may, up to its share.
struct Spelled {
    /// What a reader may have made of it ([`variants`]), each once.
    variants: Vec<String>,
    /// As typed and as decoded, each primary encoding of it ([`ENCODINGS`]), through each
    /// chain of escapings output really applies ([`CHAINS`]): whatever the cap.
    must: Vec<String>,
    /// The others: the other variants, and the other encodings, in that order, up to `share`.
    may: Vec<String>,
}

impl Spelled {
    fn of(secret: &str, share: usize) -> Self {
        let mut unique: Vec<String> = Vec::new();
        for variant in variants(secret) {
            if !unique.contains(&variant) {
                unique.push(variant);
            }
        }
        let variants = unique;
        let decoded = super::percent_decoded(secret).into_owned();
        let mut seen = std::collections::BTreeSet::new();
        let (mut must, mut may) = (Vec::new(), Vec::new());
        for variant in &variants {
            let own = *variant == secret || *variant == decoded;
            let mut encodings_seen = std::collections::BTreeSet::new();
            for (primary, encode) in ENCODINGS {
                let encoded = encode(variant);
                // An encoding that changes nothing spells nothing new.
                if !encodings_seen.insert(encoded.clone()) {
                    continue;
                }
                let needed = own && *primary;
                // Once its share is full, nothing optional is spelled at all.
                if !needed && may.len() >= share {
                    continue;
                }
                for chain in CHAINS {
                    let spelled = escaped(&encoded, chain);
                    if !seen.insert(spelled.clone()) {
                        continue;
                    }
                    if needed {
                        must.push(spelled);
                    } else if may.len() < share {
                        may.push(spelled);
                    } else {
                        break;
                    }
                }
            }
        }
        Self { variants, must, may }
    }
}

/// How a value is encoded where it is printed, each with whether it is primary (a credential
/// has those whatever the cap): as typed; percent-encoded as a path segment and as a path, in
/// either case of hex, and again (`%2520`); and, besides, as a form and as a URL has it.
type Encode = fn(&str) -> String;

const ENCODINGS: &[(bool, Encode)] = &[
    (true, str::to_owned),
    (true, every_byte),
    (true, |s| lower_hex(&every_byte(s))),
    (true, |s| every_byte(s).replace("%2F", "/")),
    (true, |s| lower_hex(&every_byte(s)).replace("%2f", "/")),
    (true, |s| every_byte(&every_byte(s))),
    (false, encode::form),
    (false, |s| lower_hex(&encode::form(s))),
    (false, as_a_url_has_it),
];

/// One way output escapes text it prints.
type Escape = fn(&str) -> String;

/// A message quoting a value as Rust does (`{:?}`).
const RUST: Escape = quoted;
/// A JSON report or document (serde_json: a control character as `\u0001`, nothing beyond
/// ASCII escaped).
const JSON: Escape = json;
/// A command to paste ([`crate::dry_run::shell_word`]), without the quotes around the word.
const SHELL: Escape = |s| unwrapped(crate::dry_run::shell_word(s), '\'');
/// The defanging every cell, message and view goes through ([`crate::text`]): a control
/// character in caret form (`^A`, `^[`, `^?`), the rest as `\u{…}`.
const LINE: Escape = crate::text::defang_line;
const PROSE_LINE: Escape = crate::text::defang_prose_line;
const BLOCK: Escape = crate::text::defang_block;
/// A name a message quotes ([`crate::text::defang_quoted`]), without its quotes.
const QUOTED: Escape = |s| unwrapped(crate::text::defang_quoted(s), '"');
const QUOTED_PROSE: Escape = |s| unwrapped(crate::text::defang_quoted_prose(s), '"');
/// What every human view is written through last ([`crate::text::inert`]).
const INERT: Escape = |s| crate::text::inert(s).into_owned();
/// A printed command's and the error renderer's defanging.
const NAME: Escape = |s| crate::text::escape_unprintable(s).into_owned();
const PROSE: Escape = |s| crate::text::escape_unprintable_text(s).into_owned();

/// `s` without the `quote` around it, when it has them.
fn unwrapped(s: String, quote: char) -> String {
    match s.strip_prefix(quote).and_then(|rest| rest.strip_suffix(quote)) {
        Some(inner) => inner.to_owned(),
        None => s,
    }
}

/// The escapings gea's output applies, as the very functions it applies them with, in the
/// orders it composes them, innermost first: each alone; a quoted value defanged
/// (`defang_line(&format!("{:?}", …))`, the renderer's `escape_unprintable(&format!("{:?}", …))`);
/// a printed command (`shell_word`, then defanged); what a JSON error report or document wraps
/// (a quoted, defanged or pasted value, a command, a JSON string); what `inert` sees after a
/// view defanged it; a command a message quotes; a quoted value quoted again. Nothing else
/// stacks, so nothing else is spelled.
const CHAINS: &[&[Escape]] = &[
    &[],
    &[RUST],
    &[JSON],
    &[SHELL],
    &[LINE],
    &[PROSE_LINE],
    &[BLOCK],
    &[QUOTED],
    &[QUOTED_PROSE],
    &[INERT],
    &[NAME],
    &[PROSE],
    &[RUST, LINE],
    &[RUST, NAME],
    &[SHELL, NAME],
    &[RUST, JSON],
    &[JSON, JSON],
    &[QUOTED, JSON],
    &[LINE, JSON],
    &[PROSE_LINE, JSON],
    &[NAME, JSON],
    &[PROSE, JSON],
    &[SHELL, JSON],
    &[SHELL, NAME, JSON],
    &[QUOTED, INERT],
    &[LINE, INERT],
    &[BLOCK, INERT],
    &[RUST, INERT],
    &[SHELL, RUST],
    &[RUST, RUST],
];

/// `s` through each escaping of `chain`, innermost first.
fn escaped(s: &str, chain: &[Escape]) -> String {
    chain.iter().fold(s.to_owned(), |text, escape| escape(&text))
}

/// `s` with the hex digits of its percent escapes in lower case.
fn lower_hex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut escape = 0;
    for c in s.chars() {
        if c == '%' {
            escape = 2;
            out.push(c);
        } else if escape > 0 {
            escape -= 1;
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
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
        "'https://u:PW@h.test/o/r'",
    ];

    /// Bug this prevents: a password printed because of what is in it, or of what is wrong with
    /// the address it was typed in.
    #[test]
    fn a_typed_password_is_masked_however_it_is_spelled() {
        let between = ["", " ", "/", "?", "#", "@", ":", "\\", "\"", "'", ",", ")", "://", "%2F"];
        for between in between {
            for shape in SHAPES {
                // A password with a space in it is one only after a `//`.
                if between.contains(char::is_whitespace) && !shape.contains("/u:PW") {
                    continue;
                }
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
            // Without a `//`, no address in a sentence is read for a password.
            "TODO:investigate the crash at alice@h/o/r",
            "use image:latest@registry/x for it",
            "see u:pw1234@h.example/o/r in the log",
            "u:s3cr3t z9tail@h.example/o/r",
            "--body=see u:pw1234@h.example/o/r",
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
        assert_eq!(typed.masked("malices alice."), "malices <redacted>.");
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
            "cc: bob@x.example, dd: carol@y.example",
            "see Label:name@host.example in the log",
        ] {
            let typed = Typed::of([text]);
            assert!(typed.is_empty(), "{text}: {typed:?}");
        }
        let typed = Typed::of(["u:s3cr3t@h.example/o/r"]);
        assert_eq!(typed.masked("u:s3cr3t@h"), "u:<redacted>@h");
    }

    /// Bug this prevents: a short password, or one of digits only, masked out of everything gea
    /// said wherever it stood as a word: it is masked inside its own address alone.
    #[test]
    fn a_short_or_numeric_password_is_masked_in_its_address_only() {
        for (typed, password) in
            [("https://u:pw1@h.example/o/r", "pw1"), ("https://u:123456@h.example/o/r", "123456")]
        {
            let typed = Typed::of([typed]);
            let word = format!("{password} is a word, order {password}");
            assert_eq!(typed.masked(&word), word);
            assert_eq!(typed.masked_whole(&word), word);
            assert_eq!(
                typed.masked(&format!("GET https://u:{password}@h")),
                "GET https://u:<redacted>@h"
            );
            assert_eq!(typed.masked(&format!("u%3A{password}%40h")), "u%3A<redacted>%40h");
        }
        assert!(Typed::of(["https://u:x@h.example/o/r"]).masked("x y").contains('x'));
    }

    /// Bug this prevents: a password missed after a match that stood inside a word, the search
    /// going on from that match's end rather than from the next character.
    #[test]
    fn a_match_inside_a_word_does_not_hide_the_next() {
        let typed = Typed::of(["https://u:abcd-abcd@h.example/o/r"]);
        assert_eq!(typed.masked_whole("xabcd-abcd-abcd"), "xabcd-<redacted>");
        let typed = Typed::of(["https://u:ab-ab@h.example/o/r"]);
        assert_eq!(typed.masked("xab-ab-ab"), "xab-<redacted>");
    }

    /// Bug this prevents: an argument with many addresses in it making thousands of searches of
    /// everything gea prints.
    #[test]
    fn the_needles_are_capped() {
        let many: Vec<String> =
            (0..200).map(|i| format!("https://u:p4ssw0rd{i:03}x@h.example/o/r")).collect();
        let typed = Typed::of(many);
        // Each has its own spelling, one needle for a password of letters and digits, and the
        // others are capped.
        assert!(typed.stdout.needles.len() <= 200 + MOST_NEEDLES, "{}", typed.stdout.needles.len());
        assert!(
            typed.stderr.needles.len() <= 200 + 2 * MOST_NEEDLES,
            "{}",
            typed.stderr.needles.len()
        );
        // The raw spelling of each comes before any other spelling of any.
        assert_eq!(typed.masked("p4ssw0rd000x"), "<redacted>");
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

    /// **Security.** Bug this prevents: a credential's own spelling left out of the needles,
    /// because the others' spellings filled the cap first, so with a few passwords typed one of
    /// them was printed as it was.
    #[test]
    fn every_credential_is_masked_however_many_were_typed() {
        for count in [4, 9] {
            let passwords: Vec<String> =
                (0..count).map(|i| format!("p\"w\\\\{i} q'x{i}z")).collect();
            let values: Vec<String> =
                passwords.iter().map(|p| format!("https://u:{p}@h.example/o/r")).collect();
            let typed = Typed::of(&values);
            for password in &passwords {
                for text in [password.clone(), format!("{password:?}"), every_byte(password)] {
                    let said = typed.masked_whole(&text);
                    assert!(
                        said.contains("<redacted>") && !said.contains("q'x"),
                        "{count}: {text} -> {said}"
                    );
                    let said = typed.masked(&text);
                    assert!(
                        said.contains("<redacted>") && !said.contains("q'x"),
                        "{count}: {text} -> {said}"
                    );
                }
            }
        }
    }

    /// **Security.** Bug this prevents: `john.doe:2024/pass@h.example/o/r` read as a host and a
    /// port, `john.doe:2024`, so its password was printed.
    #[test]
    fn a_login_with_a_dot_and_a_password_of_digits_and_a_slash_is_one() {
        for value in
            ["john.doe:2024/pass@h.example/o/r", "https://john.doe:2024/pass@h.example/o/r"]
        {
            let said = Typed::of([value]).masked_whole("GET john.doe:2024/pass@h.example");
            assert_eq!(said, "GET john.doe:<redacted>@h.example", "{value}");
        }
        // A host and a port it still is when no `@` and host follow.
        assert!(Typed::of(["https://h.example:3000/o/r/src/a@b"]).is_empty());
    }

    /// **Security.** Bug this prevents: two matches that overlap masked as the first alone, so
    /// the end of the second, a part of a password, was printed.
    #[test]
    fn overlapping_matches_are_masked_together() {
        let typed = Typed::of(["https://u:xyzw-xyzw@h.example/o/r"]);
        assert_eq!(typed.masked_whole("xyzw-xyzw-xyzw"), "<redacted>");
        let typed =
            Typed::of(["https://u:ab-cd-ef@h.example/o/r", "https://u:ef-gh-ij@h.example/o/r"]);
        assert_eq!(typed.masked_whole("ab-cd-ef-gh-ij"), "<redacted>");
    }

    /// Bug this prevents: a password masked inside an identifier, `_` taken for no letter.
    #[test]
    fn an_underscore_is_a_letter_of_a_word() {
        let typed = Typed::of(["https://u:s3cr3tz9@h.example/o/r"]);
        assert_eq!(typed.masked("my_s3cr3tz9_var s3cr3tz9"), "my_s3cr3tz9_var <redacted>");
    }

    /// Bug this prevents: `admin:admin@localhost` in GEA_HOST masking every `admin` in a
    /// document on stdout, the login a command printed included. On stdout a password shorter
    /// than eight is masked inside its own address alone; on stderr it is masked as a word.
    #[test]
    fn a_short_password_is_a_word_on_stdout_only_in_its_address() {
        let typed = Typed::of(["http://admin:admin@localhost:3000"]);
        assert_eq!(typed.masked_whole("admin"), "admin");
        assert_eq!(typed.masked_whole("{\"login\":\"admin\"}"), "{\"login\":\"admin\"}");
        assert_eq!(
            typed.masked_whole("http://admin:admin@localhost"),
            "http://admin:<redacted>@localhost"
        );
        assert_eq!(typed.masked("as admin."), "as <redacted>.");
    }

    /// **Security.** Bug this prevents: a writer that passes what it holds in parts cutting a
    /// credential, or a piece of one on stderr, in two, so neither half was masked.
    #[test]
    fn a_cut_never_falls_inside_a_credential_or_a_piece() {
        let typed = Typed::of(["https://u:s3cr3tpass,z9tailpiece@h.example/o/r"]);
        let held = b"aaaa s3cr3tpass,z9tailpiece bbbb z9tailpiece cccc";
        for cut in 0..held.len() {
            for stderr in [false, true] {
                let at = typed.cut(held, cut, stderr);
                assert!(at <= cut);
                let (head, tail) = held.split_at(at);
                let said = [typed.masked_in(head, stderr), typed.masked_in(tail, stderr)].concat();
                let said = String::from_utf8(said).unwrap();
                assert!(!said.contains("s3cr3tpass"), "{cut} {stderr}: {said}");
                if stderr {
                    assert!(!said.contains("z9tailpiece"), "{cut}: {said}");
                }
            }
        }
    }

    /// Bug this prevents: a path with an `@scope` in it read as a login and a password, the
    /// port and the path before it masked: after an `@`, only a real host makes an address.
    #[test]
    fn a_path_with_an_at_is_no_address() {
        for text in [
            "http://localhost:3000/api/v1/repos/o/r/contents/packages/@scope/pkg/package.json",
            "C:/proj/node_modules/@types/x.tgz",
            "--file=C:/proj/node_modules/@types/x.tgz",
            "https://127.0.0.1:3000/api/v1/@scope.io/pkg",
            "http://localhost:3000/a/@b.example/c",
        ] {
            let typed = Typed::of([text]);
            assert!(typed.is_empty(), "{text}: {typed:?}");
        }
        let typed = Typed::of(["john.doe:2024/pass@h.example/o/r"]);
        assert_eq!(typed.masked_whole("john.doe:2024/pass@h"), "john.doe:<redacted>@h");
    }

    /// Bug this prevents: a password masked as one percent-encoding spells it and not as
    /// another, `%2f` for `%2F`.
    #[test]
    fn a_percent_escape_is_read_in_either_case() {
        let typed = Typed::of(["https://u:s3cr3t/z9tail@h.example/o/r"]);
        for text in ["u%3as3cr3t%2fz9tail%40h", "u%3As3cr3t%2Fz9tail%40h"] {
            let said = typed.masked_whole(text);
            assert!(!said.contains("z9tail"), "{text}: {said}");
        }
        let typed = Typed::of(["https://u:pw1@h.example/o/r"]);
        assert_eq!(typed.masked("u%3apw1%40h"), "u%3a<redacted>%40h");
    }

    /// **Security.** Bug this prevents: the pieces of one password, many and long, taking every
    /// place under the cap, so another's were not looked for on stderr at all.
    #[test]
    fn every_password_keeps_its_longest_pieces_under_the_cap() {
        let many: Vec<String> = (0..70).map(|k| format!("aaaa{k:02}xx")).collect();
        let mut values = vec![format!("https://u:{}@h.example/o/r", many.join(","))];
        values.extend((0..40).map(|i| format!("https://u:zzpiece{i:02},b@h.example/o/r")));
        let typed = Typed::of(&values);
        for i in 0..40 {
            let piece = format!("zzpiece{i:02}");
            assert_eq!(typed.masked(&format!("said {piece} here")), "said <redacted> here", "{i}");
        }
    }

    /// Bug this prevents: a cut that moves back before one match only to land inside another,
    /// and so on to the start: a line of `-` held whole however long it grew.
    #[test]
    fn a_cut_moves_back_once() {
        let typed = Typed::of(["https://u:------,abcdefgh@h.example/o/r"]);
        let held = vec![b'-'; 4096];
        let cut = typed.cut(&held, 4000, true);
        assert!(cut >= 4000 - 2 * typed.longest(true) - 32, "{cut}");
    }

    /// **Security.** Bug this prevents: a password before a one-word host (`gitea`, a docker
    /// service's name), with `_` in it, or with a port and no path, not collected, so it was
    /// printed. Where an address starts, any host name counts; only an `@` inside a path needs a
    /// real host after it.
    #[test]
    fn any_host_counts_where_an_address_starts() {
        for (value, password) in [
            ("ada:s3cr3t,z9tail@gitea/o/r", "s3cr3t,z9tail"),
            ("ada:pw@gitea_web:3000/o/r", "pw"),
            ("ada:pw@h.example:3000", "pw"),
            ("https://u:pw with space@gitea/o/r", "pw with space"),
            ("https://ada:s3cr3tpw@gitea_web:3000", "s3cr3tpw"),
            ("--repo=ada:s3cr3tpw@gitea/o/r", "s3cr3tpw"),
            (":s3cr3ttok3n@gitea/o/r", "s3cr3ttok3n"),
            ("ada:s3cr3tpw@localhost", "s3cr3tpw"),
            ("ada:s3cr3tpw@[::1]:3000/o/r", "s3cr3tpw"),
        ] {
            let typed = Typed::of([value]);
            let text = format!("GET u:{password}@host");
            assert_eq!(typed.masked(&text), "GET u:<redacted>@host", "{value}");
        }
        for value in [
            "http://localhost:3000/api/v1/repos/o/r/contents/packages/@scope/pkg/package.json",
            "C:/proj/node_modules/@types/x.tgz",
            "https://h.example/o/r/src/a:b@scope/pkg",
            "team@example.com",
        ] {
            let typed = Typed::of([value]);
            assert!(typed.is_empty(), "{value}: {typed:?}");
        }
    }

    /// **Security.** Bug this prevents: an address `carries_credentials` refuses as one with a
    /// password in it, whose password stderr then printed, `Typed` not reading it as one.
    #[test]
    fn whatever_carries_credentials_has_a_password_collected() {
        for value in [
            "ada:s3cr3t,z9tail@gitea/o/r",
            "ada:pw@gitea_web:3000/o/r",
            "ada:pw@h.example:3000",
            ":tok3nvalue@gitea/o/r",
            "a+b:pw12345@h.example/o/r",
            "ada:s3cret@localhost",
            "ada:s3cret@[::1]:3000",
            "ada:s3cret@10.0.0.1/o/r",
            "ada:s3cret@h.example/o/r",
            "ada!x:s3cret@gitea:3000",
        ] {
            assert!(crate::types::carries_credentials(value), "{value}");
            assert!(!Typed::of([value]).is_empty(), "{value}");
        }
    }

    /// **Security.** Bug this prevents: a writer's cut inside the `%XX` or the colour sequence
    /// before a password, so the half after the cut read the password as the end of a word.
    #[test]
    fn a_cut_never_falls_inside_the_escape_before_a_password() {
        let typed = Typed::of(["https://u:s3cr3tpass@h.example/o/r"]);
        for held in [
            &b"aaaa u%3As3cr3tpass%40h bbbb"[..],
            &b"aaaa \x1b[1;33ms3cr3tpass\x1b[0m bbbb"[..],
            &b"aaaa %2F%3As3cr3tpass cccc"[..],
        ] {
            for cut in 0..=held.len() {
                for stderr in [false, true] {
                    let at = typed.cut(held, cut, stderr);
                    assert!(at <= cut);
                    let (head, tail) = held.split_at(at);
                    let said =
                        [typed.masked_in(head, stderr), typed.masked_in(tail, stderr)].concat();
                    let said = String::from_utf8_lossy(&said).into_owned();
                    assert!(!said.contains("s3cr3tpass"), "{cut} {stderr}: {said:?}");
                }
            }
        }
    }

    /// **Security.** Bug this prevents: a password with a `\` in it printed after an alias's
    /// words were read as a shell reads them, the `\` taken away.
    #[test]
    fn a_password_is_masked_with_its_backslashes_taken_away() {
        let typed = Typed::of(["ssh://u:s3cr3t\\z9tail@h.example/o/r"]);
        let said = typed.masked("\"ssh://u:s3cr3tz9tail@h.example/o/r\" is not a command");
        assert!(!said.contains("s3cr3tz9tail"), "{said}");
    }

    /// **Security.** Bug this prevents: a password with a control character in it printed on
    /// stderr, where every message is defanged first and the character shows in caret form
    /// (`^A`, `^[`, `^?`), a spelling no needle had.
    #[test]
    fn a_password_with_a_control_character_is_masked_as_defanged() {
        for control in ['\u{1}', '\u{1b}', '\u{7f}', '\u{85}'] {
            let password = format!("s3cr3t{control}z9tail");
            let typed = Typed::of([format!("https://u:{password}@h.example/o/r")]);
            let name = crate::text::escape_unprintable(&password).into_owned();
            let prose = crate::text::escape_unprintable_text(&password).into_owned();
            for text in
                [name.clone(), prose, format!("{name:?}"), json(&name), format!("{:?}", password)]
            {
                for said in [typed.masked(&text), typed.masked_whole(&text)] {
                    assert!(
                        !said.contains("z9tail") && !said.contains("s3cr3t"),
                        "{control:?}: {text} -> {said}"
                    );
                }
            }
        }
    }

    /// Bug this prevents: `name:digits/…@X` read one way where it starts an address and another
    /// in its path. A host and a port, read as a login and a password only when a host and a
    /// path follow the `@` (any host, one word included); a `:` after a `/` is a path's.
    #[test]
    fn a_host_and_a_port_is_a_login_only_before_a_host_and_a_path() {
        for (value, password) in [
            ("https://john.doe:2024/s3cr3tpw@gitea/o/r", "2024/s3cr3tpw"),
            ("https://u:pw x/yzlongpw@gitea/o/r", "pw x/yzlongpw"),
            ("john.doe:2024/s3cr3tpw@gitea/o/r", "2024/s3cr3tpw"),
        ] {
            let typed = Typed::of([value]);
            let text = format!("GET u:{password}@host");
            assert_eq!(typed.masked(&text), "GET u:<redacted>@host", "{value}");
        }
        for value in [
            "http://gitea:3000/o/r/issues?q=@me",
            "http://gitea:3000/o/r/src/branch/feat@v2",
            "docker://registry:5000/img@sha256:abc",
            "gitea:3000/o/r/issues?q=@me",
            "registry:5000/img@sha256:abc",
        ] {
            let typed = Typed::of([value]);
            assert!(typed.is_empty(), "{value}: {typed:?}");
        }
    }

    /// **Security.** Bug this prevents: a password percent-encoded twice (`%2520`), or after a
    /// backslash escape (`\n`, `\t`, `\u0001`, `\x01`) or a doubly encoded escape (`%253A`),
    /// printed: no needle spelled it so, or its edge read as a letter of a word.
    #[test]
    fn a_password_is_masked_encoded_twice_and_after_an_escape() {
        let typed = Typed::of(["https://u:s3cr3t z9tail@h.example/o/r"]);
        for text in [
            "GET /u%253As3cr3t%2520z9tail%2540h",
            "\"line\\ns3cr3t z9tail\"",
            "\"tab\\ts3cr3t z9tail\"",
            "\"\\u0001s3cr3t z9tail\"",
            "\"\\x01s3cr3t z9tail\"",
        ] {
            let said = typed.masked_whole(text);
            assert!(!said.contains("z9tail"), "{text} -> {said}");
        }
    }

    /// **Security.** Bug this prevents: a short password, masked only inside its own address,
    /// printed where that address is escaped or encoded: in a pretty JSON body, Rust-quoted in a
    /// message, or with its spaces as `%20` or `+`.
    #[test]
    fn a_short_password_is_masked_in_its_address_however_that_is_spelled() {
        let typed = Typed::of(["https://u:pw\"x1@h.example/o/r"]);
        let body = serde_json::json!({ "body": "see https://u:pw\"x1@h.example/x" });
        let pretty = serde_json::to_string_pretty(&body).unwrap();
        assert!(!typed.masked_whole(&pretty).contains("pw\\\"x1"), "{pretty}");
        let typed = Typed::of(["https://u:p\"w@h.example/o/r"]);
        let said = format!("{:?} is no name", "https://u:p\"w@h.example/o/r");
        assert!(!typed.masked(&said).contains("p\\\"w"), "{said}");
        let typed = Typed::of(["https://u:a b c@h.example/o/r"]);
        for text in ["GET /u%3Aa%20b%20c%40h", "GET /u:a%20b%20c@h", "form u%3Aa+b+c%40h"] {
            let said = typed.masked_whole(text);
            assert!(!said.contains("a%20b") && !said.contains("a+b"), "{text} -> {said}");
        }
    }

    /// **Security.** Bug this prevents: with a few passwords typed, the twice-escaped spelling of
    /// one (Rust-quoted, then a JSON error report) left out by the cap, so the report printed it.
    #[test]
    fn every_credential_keeps_the_escapings_that_stack() {
        for count in [5, 8] {
            let passwords: Vec<String> =
                (0..count).map(|i| format!("q\"w\\e\u{1}{i}rtyuiop")).collect();
            let values: Vec<String> =
                passwords.iter().map(|p| format!("https://u:{p}@h.example/o/r")).collect();
            let typed = Typed::of(&values);
            for password in &passwords {
                let message = format!("no repository {password:?}");
                let defanged = crate::text::escape_unprintable(password).into_owned();
                for text in [json(&message), json(&json(password)), json(&defanged)] {
                    let said = typed.masked(&text);
                    assert!(!said.contains("rtyuiop"), "{count}: {text} -> {said}");
                }
            }
        }
    }

    /// Bug this prevents: gea slow to start with a password typed, every spelling of it made
    /// by every escaping of every other; or with many, as a long `--body` of addresses has.
    #[test]
    fn collecting_is_quick() {
        let started = std::time::Instant::now();
        let _ = Typed::of(["https://u:s3cr3t\"pa ss\\word@h.example/o/r"]);
        let one = started.elapsed();
        let body: Vec<String> =
            (0..1000).map(|i| format!("https://u:p4ss\"w0rd {i}@h{i}.example/o/r")).collect();
        let started = std::time::Instant::now();
        let typed = Typed::of([format!("--body={}", body.join(" "))]);
        let many = started.elapsed();
        assert!(!typed.is_empty());
        eprintln!("one credential: {one:?}; a thousand in a body: {many:?}");
        // Generous, for a debug build on a busy machine: a release build is well under a
        // millisecond for one and 200 ms for a thousand.
        assert!(one < std::time::Duration::from_millis(20), "{one:?}");
        assert!(many < std::time::Duration::from_secs(4), "{many:?}");
    }

    /// Every escape form gea's output writes, before a password.
    const ESCAPED: &[&str] = &[
        "x%3As3cr3tpass y",
        "x%253As3cr3tpass y",
        "x%25253As3cr3tpass y",
        "x\\ns3cr3tpass y",
        "x\\ts3cr3tpass y",
        "x\\x01s3cr3tpass y",
        "x\\u0001s3cr3tpass y",
        "x\\u{1}s3cr3tpass y",
        "x^Is3cr3tpass y",
        "x^?s3cr3tpass y",
        "x\u{1b}[1;33ms3cr3tpass\u{1b}[0m y",
    ];

    /// **Security.** Bug this prevents: a password after an escape gea's output writes read as
    /// the end of a word, or a writer's cut landing inside the escape, so it was printed. One
    /// grammar of escapes decides both.
    #[test]
    fn an_escape_is_a_word_break_and_is_never_cut() {
        let typed = Typed::of(["https://u:s3cr3tpass@h.example/o/r"]);
        for text in ESCAPED {
            let held = text.as_bytes();
            for stderr in [false, true] {
                let said = String::from_utf8(typed.masked_in(held, stderr)).unwrap();
                assert!(!said.contains("s3cr3tpass"), "{text:?}: {said:?}");
                for cut in 0..=held.len() {
                    let at = typed.cut(held, cut, stderr);
                    let (head, tail) = held.split_at(at);
                    let said =
                        [typed.masked_in(head, stderr), typed.masked_in(tail, stderr)].concat();
                    let said = String::from_utf8_lossy(&said).into_owned();
                    assert!(!said.contains("s3cr3tpass"), "{text:?} at {cut}: {said:?}");
                }
            }
        }
    }

    /// **Security.** Bug this prevents: a password printed as one of gea's output functions
    /// prints it, or as two of them composed, a spelling no chain had.
    #[test]
    fn every_output_function_s_spelling_is_masked() {
        let password = "s3\"cr\\3t\u{1}pass\tword";
        let typed = Typed::of([format!("https://u:{password}@h.example/o/r")]);
        let debug = format!("{password:?}");
        let outputs = [
            crate::text::defang_quoted(password),
            crate::text::defang_quoted_prose(password),
            crate::text::defang_line(password),
            crate::text::defang_prose_line(password),
            crate::text::defang_block(password),
            crate::text::inert(password).into_owned(),
            crate::text::escape_unprintable(password).into_owned(),
            crate::text::escape_unprintable_text(password).into_owned(),
            debug.clone(),
            serde_json::to_string(password).unwrap(),
            crate::dry_run::shell_word(password),
            crate::text::defang_line(&debug),
            crate::text::escape_unprintable(&debug).into_owned(),
            crate::text::escape_unprintable(&crate::dry_run::shell_word(password)).into_owned(),
            serde_json::to_string(&crate::text::defang_quoted(password)).unwrap(),
            serde_json::to_string(&crate::text::defang_line(password)).unwrap(),
            serde_json::to_string(&debug).unwrap(),
            crate::text::inert(&crate::text::defang_quoted(password)).into_owned(),
        ];
        for text in outputs {
            let said = typed.masked(&text);
            assert!(!said.contains("pass"), "{text} -> {said}");
        }
    }

    /// Bug this prevents: a mask masked again, a needle found inside `<redacted>` itself.
    #[test]
    fn a_mask_is_never_masked() {
        for password in ["redacted", "dacted>x", "<redact", "acted> b"] {
            let typed = Typed::of([format!("https://u:{password}@h.example/o/r")]);
            assert_eq!(typed.masked("a <redacted> b"), "a <redacted> b", "{password}");
            assert_eq!(typed.masked_whole("a <redacted> b"), "a <redacted> b", "{password}");
        }
    }

    /// **Security.** Bug this prevents: masking that could not be set up passing everything
    /// through unmasked. It fails closed: what could not be built is broken, and says so.
    #[test]
    fn a_matcher_that_cannot_be_built_is_broken() {
        let typed = Typed::unbuildable(["https://u:s3cr3tpass@h.example/o/r"]);
        assert!(typed.is_broken() && !typed.is_empty());
        assert!(!Typed::of(["https://u:s3cr3tpass@h.example/o/r"]).is_broken());
    }

    /// **Security.** Bug this prevents: a login that is a mail address
    /// (`alice@corp.com:pass@h/o/r`), or a login and password before a dotted host with nothing
    /// after it (`user:pass@h.example`), not read as one, so the password was printed. A `:`
    /// before the `@` is what no plain mail address has.
    #[test]
    fn a_mail_address_login_and_a_bare_host_hold_a_password() {
        for (value, password) in [
            ("alice@corp.com:s3cr3tpass@h.example/o/r", "s3cr3tpass"),
            ("alice@corp.com:s3cr@tpass@h.example/o/r", "s3cr@tpass"),
            ("https://alice@corp.com:s3cr3tpass@h.example/o/r", "s3cr3tpass"),
            ("u:s3cr3tpass@h.example", "s3cr3tpass"),
            ("--host=u:s3cr3tpass@h.example", "s3cr3tpass"),
            ("Label:name1234@host.example", "name1234"),
        ] {
            let typed = Typed::of([value]);
            let text = format!("GET u:{password}@host");
            assert_eq!(typed.masked(&text), "GET u:<redacted>@host", "{value}");
        }
        for value in ["name@h.example", "alice@corp.com", "u@h.example/o/r"] {
            assert!(Typed::of([value]).is_empty(), "{value}");
        }
    }

    /// Bug this prevents: masking a document full of masks and of matches, each match compared
    /// with every mask, slow enough to stall a command's output.
    #[test]
    fn many_masks_and_matches_are_masked_quickly() {
        let typed = Typed::of(["https://u:s3cr3tpass@h.example/o/r"]);
        let text = "<redacted> s3cr3tpass ".repeat(20_000);
        let started = std::time::Instant::now();
        let said = typed.masked(&text);
        let took = started.elapsed();
        assert!(!said.contains("s3cr3tpass"));
        eprintln!("masked in {took:?}");
        assert!(took < std::time::Duration::from_millis(250), "{took:?}");
    }
}
