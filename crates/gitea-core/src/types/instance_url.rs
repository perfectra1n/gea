//! A web page's URL on a Gitea instance, which cannot be used until its host is checked.
//!
//! A URL pasted on the command line, or one a server hands back (a commit status's
//! `target_url`, a comment's link), names an instance as well as a repository. Reading only the
//! `owner/name` out of it and acting on that repository of the instance the command talks to is
//! how a URL on `other.example` came to change `them/proj` on `git.example.org`. So the parser
//! here returns an [`InstanceUrl`] whose repository and page are private, and the one way to
//! reach them is [`InstanceUrl::on`], which takes the host the command talks to and refuses
//! any other.

use std::fmt;

use crate::config::{HostKey, HostPart};
use crate::error::{Result, usage};
use crate::http::redact;
use crate::types::RepoSlug;
use crate::types::TypedUrl;

/// Whether `raw` is written as a URL: it starts with a scheme (`https://…`) or is
/// scheme-relative (`//host/…`), whitespace around it aside. Text that only mentions a URL
/// further in (`Mirror to https://…`) is not. Such a value is never a branch, a name or an id
/// (git refuses `:` and `//` in a ref name), so it is read as a URL, and its credentials are
/// masked wherever it is kept or quoted.
pub fn written_as_url(raw: &str) -> bool {
    let raw = raw.trim();
    if raw.starts_with("//") {
        return true;
    }
    // A scheme (RFC 3986: a letter, then letters, digits, `+`, `-` or `.`) and its `://`, from
    // the start: free text that mentions a URL further in is not one.
    raw.split_once("://").is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    })
}

/// Whether `raw` surely is `USER:PASS@HOST…` with no scheme: the one test a refusal may rest
/// on, where [`masked`] is the broad one display uses.
///
/// True only when, at some `@`, what comes before is a user name (or none, as a token is
/// often written) and a non-empty password with no whitespace or `/` in either, and what comes
/// after is a real host — a dotted name ending in an alphabetic top-level domain or an IP
/// address followed by a `/` path, a name or address with a `:PORT`, `localhost` whatever
/// follows it, or another one-word host (`gitea`) followed by at least an OWNER/NAME path. A
/// bare `@host.tld` with
/// nothing after it, or a one-word host with one segment after it (`alice:deps@v2/bump`), is as
/// much a name, and is only masked.
pub fn carries_credentials(raw: &str) -> bool {
    credentials(raw, Sureness::Carried)
}

/// [`carries_credentials`] without its one-word-host reading: a host that is surely one (a
/// dotted name ending in a top-level domain or an IP address, with a path after it;
/// `localhost`, whatever follows it; or any with a `:PORT`). What a selector, which may be a
/// fork's branch, is refused on; a one-word host before OWNER/NAME (`alice:deps@scope/pkg/v2`)
/// may be such a branch, and is only masked.
pub fn surely_carries_credentials(raw: &str) -> bool {
    credentials(raw, Sureness::Sure)
}

/// How sure a credential must be.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sureness {
    /// A sure host only.
    Sure,
    /// A one-word host before OWNER/NAME as well.
    Carried,
}

/// The one test behind [`carries_credentials`] and [`surely_carries_credentials`].
fn credentials(raw: &str, how: Sureness) -> bool {
    let raw = raw.trim();
    // Every `@`, not only the last: one further on (`…/o/r/@x`) does not hide those before it.
    raw.match_indices('@').any(|(at, _)| {
        let (userinfo, rest) = (&raw[..at], &raw[at + 1..]);
        let Some((user, password)) = userinfo.split_once(':') else { return false };
        // A user name of RFC 3986's userinfo characters (unreserved, sub-delims, `%` escapes),
        // or none, a token's usual shape (`:TOKEN@host/…`).
        let plausible = |u: &str| {
            u.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'.' | b'-'
                            | b'_'
                            | b'~'
                            | b'%'
                            | b'!'
                            | b'$'
                            | b'&'
                            | b'\''
                            | b'('
                            | b')'
                            | b'*'
                            | b'+'
                            | b','
                            | b';'
                            | b'='
                    )
            })
        };
        if !plausible(user)
            || password.is_empty()
            || userinfo.chars().any(|c| c.is_whitespace() || c == '/')
        {
            return false;
        }
        // A host then a path, or a host with a port: a bare `@host.tld` is as much a name
        // (`notify:team@example.com`, `alice:update@package.json`), and is only masked.
        // The authority ends at a `/`, `?` or `#`, as a URL's does; the path is what a `/`
        // starts.
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let after = &rest[authority.len()..];
        let path = after.strip_prefix('/').map_or("", |p| p.split(['?', '#']).next().unwrap_or(p));
        // A dotted name is surely a host only before a `/` (or with a `:PORT`): git allows a `#`
        // in a branch's name. `localhost` (any case) is a host whatever follows it: a branch
        // named so is still named in the OWNER/REPO:BRANCH form, where `--head` takes it.
        let slash = after.starts_with('/');
        if real_host(authority, slash) || authority.eq_ignore_ascii_case("localhost") {
            return true;
        }
        // Or, carried, a one-word host (`gitea`) before an OWNER/NAME path, which is how a
        // clone address reads; one segment after it (`alice:deps@v2/bump`) is a branch's name.
        how == Sureness::Carried
            && !authority.is_empty()
            && authority.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            && path.split('/').filter(|s| !s.is_empty()).count() >= 2
    })
}

/// Whether `raw`, read without the punctuation around it, is written as a URL, or holds an
/// address with an `@` after its `://` anywhere ([`holds_unreadable_url`]): what an argument
/// parser refuses rather than keep as a name and send.
pub fn written_as_address(raw: &str) -> bool {
    written_as_url(unwrapped(raw)) || holds_unreadable_url(raw)
}

/// Whether `raw` holds an address with an `@` after its `://` (or after a leading `//`),
/// anywhere: one an argument parser refuses, and does not quote. Blunt on purpose: such an
/// address may hide a password in more shapes than any reading tells apart (a space, a `/`, a
/// `#` in it; a port-like start), so no reading decides, and no masking need be sure.
pub fn holds_unreadable_url(raw: &str) -> bool {
    // Both readings, each on its own: a leading `//` with an `@` after it, whatever `://` comes
    // later; and an `@` after any `://` (after the first is after any).
    let leading = unwrapped(raw).strip_prefix("//").is_some_and(|rest| rest.contains('@'));
    let schemed = raw.find("://").is_some_and(|i| raw[i + 3..].contains('@'));
    leading || schemed
}

/// How one `scheme://…` URL in some text reads, as a browser or a server reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlReading {
    /// A URL with no userinfo.
    Plain,
    /// A URL with a userinfo: a password, or a user name, which no shape tells from a token.
    Userinfo,
    /// A URL with an `@` between its `://` and the first `/`, `?` or `#` of the value, spaces
    /// included, that its userinfo does not account for (a password holding a space,
    /// `https://ada:my pass@host/…`, or a port-like start, `https://ada:2024 Winter@host/…`);
    /// or text that starts like a URL, that no URL parser reads, with an `@` after its `://`
    /// (a password holding a `/`, `?` or `#`): nothing can say safely what it holds. One with
    /// no `@` there hides no password, and is [`UrlReading::Plain`].
    Unreadable,
}

/// Every `scheme://…` URL in `raw`, read as the WHATWG URL standard reads it (the `url`
/// crate, what a browser or a server would make of it), for a refusal to rest on rather than a
/// reading of its own. A URL is the text from its scheme up to the next whitespace, without
/// the punctuation wrapping it (`<https://…>`, `(https://…),`); one inside another's query
/// (`?u=https://a:b@h/…`) is read as well.
pub fn url_readings(raw: &str) -> Vec<UrlReading> {
    url_tokens(raw)
        .into_iter()
        .map(|token| {
            let scheme_end = token.find("://").map_or(0, |at| at + 3);
            // From the `://` up to the first `/`, `?` or `#` of the whole value, spaces included:
            // an `@` there may end a password, however many words it spans
            // (`https://ada:my long pass@host/…`), whatever a parser makes of the token alone.
            let start = token.as_ptr() as usize - raw.as_ptr() as usize + scheme_end;
            let authority_at = raw[start..]
                .chars()
                .take_while(|c| !matches!(c, '/' | '?' | '#'))
                .any(|c| c == '@');
            match url::Url::parse(token) {
                Ok(u) if !u.username().is_empty() || u.password().is_some() => UrlReading::Userinfo,
                _ if authority_at => UrlReading::Unreadable,
                Ok(_) => UrlReading::Plain,
                // A token no parser reads with an `@` anywhere after its `://` (a password
                // holding a `/`, `?` or `#`, `https://ada:pa/ss@host/…`). Else (`http://` alone,
                // a port out of range) it hides nothing.
                Err(_) if token[scheme_end..].contains('@') => UrlReading::Unreadable,
                Err(_) => UrlReading::Plain,
            }
        })
        .collect()
}

/// Every `scheme://…` URL in `raw`, as [`url_readings`] reads them: from its scheme up to the
/// next whitespace, without the punctuation wrapping it, one inside another's query included.
fn url_tokens(raw: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    for word in raw.split_whitespace() {
        for (i, _) in word.match_indices("://") {
            // The scheme: RFC 3986's letters, digits, `+`, `-` and `.`, starting with a letter,
            // after the last character that is none of them, stepped past by its own length:
            // it may be a curly quote or an arrow, several bytes long.
            let start = word[..i]
                .char_indices()
                .rfind(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
                .map_or(0, |(p, c)| p + c.len_utf8());
            let start =
                start + word[start..i].find(|c: char| c.is_ascii_alphabetic()).unwrap_or(i - start);
            tokens.push(word[start..].trim_end_matches(|c: char| WRAPPING.contains(&c)));
        }
    }
    tokens
}

/// `raw` without the whitespace and punctuation wrapping it (a `:` before an `@` kept, an empty
/// user's).
pub fn unwrapped(raw: &str) -> &str {
    let start = credentials_start(raw);
    let end = raw.trim_end_matches(|c: char| c.is_whitespace() || WRAPPING.contains(&c)).len();
    &raw[start..end.max(start)]
}

/// Whether `authority` is surely a host, with `path` after it or not: a dotted name ending in an
/// alphabetic top-level domain or an IPv4 address, with a path after it; or a name, address or
/// `[…]` IPv6 address with a `:PORT`, a bracketed one with a path too.
fn real_host(authority: &str, path: bool) -> bool {
    if let Some(v6) = authority.strip_prefix('[') {
        return v6.split_once(']').is_some_and(|(inside, after)| {
            let port = after.strip_prefix(':').is_some_and(digits);
            !inside.is_empty() && (port || (path && after.is_empty()))
        });
    }
    let name = |h: &str| {
        !h.is_empty()
            && h.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    };
    let labels: Vec<&str> = authority.split('.').collect();
    let ipv4 = labels.len() == 4 && labels.iter().all(|l| digits(l) && l.len() <= 3);
    let tld = labels.len() > 1
        && labels.iter().all(|l| !l.is_empty())
        && labels
            .last()
            .is_some_and(|l| l.len() >= 2 && l.bytes().all(|b| b.is_ascii_alphabetic()));
    match authority.rsplit_once(':') {
        Some((host, port)) => name(host) && digits(port),
        None => path && name(authority) && (ipv4 || tld),
    }
}

/// Whether `raw` reads, broadly, as credentials then a host then a repository's path:
/// `USER:PASS@HOST/OWNER/NAME…`, whatever the password holds (`pa/ss`) and whatever the host
/// (`gitea`, one word). Broader than [`carries_credentials`], for `--head` alone, where a branch
/// holding `@host/owner/name` after `user:pass` is vanishingly rare; `alice:deps@v2/bump`, with
/// one segment after its `@`, is still a branch.
pub fn credentials_before_a_repository(raw: &str) -> bool {
    let raw = raw.trim();
    // Every `@` with a `:` before it, the password's own `@`s allowed.
    raw.match_indices('@').map(|(i, _)| i).filter(|&i| raw[..i].contains(':')).any(|i| {
        let after = &raw[i + 1..];
        let Some((authority, path)) = after.split_once('/') else { return false };
        // A userinfo with a `/` in it is a path's as often as a password's
        // (`alice:deps/@types/node/v20`): only a real host after it makes it an address
        // (`ada:pa/ss@forge.test/o/r`).
        let slashed = raw[..i].split_once(':').is_some_and(|(_, password)| password.contains('/'));
        let host_ok = if slashed { real_host(authority, true) } else { host(authority, true) };
        host_ok && path.split('/').filter(|s| !s.is_empty()).count() >= 2
    })
}

/// Whether `raw` reads as credentials, a host and a path: `USER:PASS@HOST/…`, the user a name,
/// the host any (`gitea`, one word, included). Broader than [`carries_credentials`], for a
/// browse target alone, which is a path in a repository, where that shape is rare enough to
/// refuse with a way to write the path anyway.
pub fn credentials_before_a_path(raw: &str) -> bool {
    let raw = raw.trim();
    raw.match_indices('@').map(|(i, _)| i).any(|i| {
        let Some((user, _)) = raw[..i].split_once(':') else { return false };
        let name =
            user.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        let Some((authority, path)) = raw[i + 1..].split_once('/') else { return false };
        name && !raw[..i].contains(char::is_whitespace) && host(authority, true) && !path.is_empty()
    })
}

/// Where the credentials of `word` end, read broadly for display: the last `@` with a `:`
/// somewhere before it and a host after it — a dotted name, a `[…]` IPv6 address, a name with a
/// `:PORT`, or a one-word name with a path after it. Every `@` is looked at, so a password
/// holding one, or a path holding one after the host, is still found. A guess for masking only:
/// hiding a name that was not a credential costs nothing, and no command is refused by it.
fn credentials_end(word: &str) -> Option<usize> {
    // A userinfo holds no whitespace: `Publish: @acme/widgets` is a name.
    let userinfo = |i: usize| word[..i].contains(':') && !word[..i].contains(char::is_whitespace);
    word.match_indices('@').map(|(i, _)| i).filter(|&i| userinfo(i)).rfind(|&i| {
        let after = &word[i + 1..];
        let (authority, path) = after.split_once('/').map_or((after, false), |(a, _)| (a, true));
        host(authority, path)
    })
}

/// Whether `authority` is a host [`credentials_end`] takes, with or without a path after it.
fn host(authority: &str, path: bool) -> bool {
    let name = |h: &str| {
        !h.is_empty()
            && h.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    };
    if let Some(v6) = authority.strip_prefix('[') {
        return v6.split_once(']').is_some_and(|(inside, after)| {
            !inside.is_empty() && (after.is_empty() || after.strip_prefix(':').is_some_and(digits))
        });
    }
    match authority.rsplit_once(':') {
        Some((h, port)) => name(h) && digits(port),
        // With nothing after it, a dotted name is a host only when it ends in a top-level
        // domain (`forge.test`), so `bump-node@v20.x` stays a name.
        None => {
            let tld = authority.rsplit_once('.').is_some_and(|(rest, last)| {
                !rest.is_empty() && last.len() >= 2 && last.bytes().all(|b| b.is_ascii_alphabetic())
            });
            let ipv4 = {
                let labels: Vec<&str> = authority.split('.').collect();
                labels.len() == 4 && labels.iter().all(|l| digits(l))
            };
            // A bare address, or one word (`gitea`), with nothing after it too: masking only
            // hides text, so it may hide a name.
            name(authority) && (path || tld || ipv4 || !authority.contains('.'))
        }
    }
}

/// Whether `s` is one or more ASCII digits.
fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Punctuation a word may be wrapped in, which is not part of it.
const WRAPPING: &[char] =
    &['(', ')', '[', ']', '{', '}', '<', '>', ',', ';', '.', ':', '!', '?', '"', '\'', '`'];

/// `raw` as gea shows a typed value: an address masked, whether written with a scheme
/// ([`redact::typed`]) or as `USER:PASS@HOST/…` with none (everything up to the end of its
/// credentials hidden), and anything else as typed. Broad on purpose: it only ever hides text.
pub fn masked(raw: &str) -> String {
    by_word(&spanning_userinfo_masked(raw), masked_word)
}

/// `text` with the userinfo of every URL whose password spans words masked: from each `://`
/// up to the last `@` before the value's first `/`, `?` or `#` that a host follows, spaces
/// included
/// (`https://ada:my long pass@host/…` is `https://<redacted>@host/…`). Every masker starts
/// here, since one that reads word by word cannot tell where such a password ends.
fn spanning_userinfo_masked(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    let mut search = 0;
    while let Some(found) = text[search..].find("://") {
        let start = search + found + 3;
        let span = text[start..]
            .find(['/', '?', '#'])
            .map_or(&text[start..], |end| &text[start..start + end]);
        search = start;
        // The last `@` that a host follows at once, with whitespace before it: the end of a
        // password with spaces in it, not an `@` of the prose around (`a literal @ in a path`).
        let host_follows =
            |at: usize| span[at + 1..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '[');
        let end = span
            .rmatch_indices('@')
            .map(|(at, _)| at)
            .find(|&at| host_follows(at) && span[..at].contains(char::is_whitespace));
        if let Some(at) = end {
            out.push_str(&text[from..start]);
            out.push_str(redact::MASK);
            from = start + at;
            search = from;
        }
    }
    out.push_str(&text[from..]);
    out
}

/// `raw` with `each` applied to every whitespace-separated word, the whitespace kept: a value of
/// several words (`Deploy ada:s3cret@forge.test/o/r`) is masked word by word, as a userinfo holds
/// no whitespace.
fn by_word(raw: &str, each: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut word = String::new();
    for c in raw.chars() {
        if c.is_whitespace() {
            if !word.is_empty() {
                out.push_str(&each(&std::mem::take(&mut word)));
            }
            out.push(c);
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        out.push_str(&each(&word));
    }
    out
}

/// One word of [`masked`].
fn masked_word(raw: &str) -> String {
    let wrapping = |c: char| c.is_whitespace() || WRAPPING.contains(&c);
    let start = credentials_start(raw);
    let end = raw.trim_end_matches(wrapping).len().max(start);
    let (lead, core, trail) = (&raw[..start], &raw[start..end], &raw[end..]);
    if written_as_url(core) {
        return format!("{lead}{}{trail}", redact::typed(core));
    }
    if let Some(at) = credentials_end(core) {
        return format!("{lead}<redacted>{}{trail}", &core[at..]);
    }
    raw.to_owned()
}

/// Where a word's own text starts, past the punctuation wrapping it: but never past a `:` with
/// an `@` after it, which is an empty user's (`:TOKEN@host`, `:!TOKEN@host`), not wrapping.
fn credentials_start(raw: &str) -> usize {
    let wrapping = |c: char| c.is_whitespace() || WRAPPING.contains(&c);
    raw.char_indices()
        .find(|&(i, c)| !wrapping(c) || (c == ':' && raw[i..].contains('@')))
        .map_or(raw.len(), |(i, _)| i)
}

/// `chunk` (text between whitespace) with any credentials in it masked as one token, from the
/// start of its userinfo to the last `@` a host follows, whatever the password holds: a quote
/// in it does not split it before it is masked.
fn masked_chunk(chunk: &str) -> String {
    let start = credentials_start(chunk);
    // A URL is the URL masking's ([`redact::urls_in_text`]): read here, its scheme would be a
    // user and its host a password.
    if written_as_url(&chunk[start..]) {
        return chunk.to_owned();
    }
    match credentials_end(&chunk[start..]) {
        Some(at) => format!("{}<redacted>{}", &chunk[..start], &chunk[start + at..]),
        None => chunk.to_owned(),
    }
}

/// `raw` as a value a user typed is echoed back in a label or a hint: a URL masked as a URL is,
/// one that carries credentials ([`carries_credentials`]) masked, and anything else as typed,
/// so a branch display masking would hide (`alice:deps@v2/bump`) can be pasted back.
pub fn echoed(raw: &str) -> String {
    by_word(&spanning_userinfo_masked(raw), |word| {
        // A URL anywhere in the word, punctuation around it or `x=` before it.
        if word.contains("://") {
            return redact::urls_in_text(word).into_owned();
        }
        // The credentials test reads the word without the punctuation wrapping it.
        let wrapping = |c: char| WRAPPING.contains(&c);
        let start = credentials_start(word);
        let core = word[start..].trim_end_matches(wrapping);
        if carries_credentials(core) { masked_word(word) } else { word.to_owned() }
    })
}

/// `text` with every address it quotes masked: a `scheme://` one wherever it stands
/// ([`redact::urls_in_text`]), and each word (split at whitespace and quotes) [`masked`] would
/// mask. Everything else is left byte for byte.
pub fn masked_text(text: &str) -> String {
    let text = spanning_userinfo_masked(text);
    let text = redact::urls_in_text(&text);
    // Credentials first, each whitespace-separated token whole, then each word.
    let mut whole = String::with_capacity(text.len());
    let mut chunk = String::new();
    for c in text.chars() {
        if c.is_whitespace() {
            whole.push_str(&masked_chunk(&std::mem::take(&mut chunk)));
            whole.push(c);
        } else {
            chunk.push(c);
        }
    }
    whole.push_str(&masked_chunk(&chunk));
    let text = whole;
    let separator = |c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`');
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    for c in text.chars() {
        if separator(c) {
            out.push_str(&masked(&std::mem::take(&mut word)));
            out.push(c);
        } else {
            word.push(c);
        }
    }
    out.push_str(&masked(&word));
    out
}

/// A page on some Gitea instance: `https://host[/subpath]/owner/name/<marker>/<rest>`.
///
/// Parsed by [`InstanceUrl::parse`]. The repository and the page are reachable only through
/// [`InstanceUrl::on`], which checks that the URL's instance is the one the command talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceUrl<T> {
    /// The URL as typed, through [`redact::typed`]: the credentials never sit in the type.
    typed: String,
    site: Option<String>,
    slug: RepoSlug,
    page: T,
}

/// An [`InstanceUrl`] whose instance has been checked: what the URL names, on `host`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnInstance<T> {
    /// The instance the URL is on: the host the command talks to.
    pub host: HostKey,
    /// The repository the page belongs to.
    pub slug: RepoSlug,
    /// What the parser's reader made of the path after the marker.
    pub page: T,
}

impl<T> InstanceUrl<T> {
    /// The instance and repository a web page belongs to, and what `read` makes of the path
    /// after the page's marker segment.
    ///
    /// `url` is `https://host[/subpath]/owner/name/<marker>/<rest>` (or scheme-relative,
    /// `//host/…`), or the same path without scheme and host (`/owner/name/<marker>/<rest>`,
    /// which is what Gitea puts in an Actions commit status's `target_url`). A `?query` and a
    /// `#fragment` are not part of the path and are dropped. Each of `markers` is one or more
    /// path segments (`"pulls"`, `"actions/runs"`), and the two segments in front of a marker
    /// are the slug. `rest`, handed to `read`, has no leading `/` and is empty when nothing
    /// follows the marker.
    ///
    /// A marker's text can also be an owner's or a repository's name (`/pull/pulls/pulls/3` is
    /// pull request 3 of `pull/pulls`), so every occurrence is tried, earliest first, and the
    /// first whose `rest` `read` accepts wins.
    ///
    /// Parsed here rather than through [`RepoRef`](crate::types::RepoRef) because the slug sits
    /// in front of more segments, which `RepoRef` would read as the repository's name.
    pub fn parse<'a>(
        url: &'a str,
        markers: &[&str],
        mut read: impl FnMut(&'a str) -> Option<T>,
    ) -> Option<Self> {
        let url = url.trim();
        // After a scheme, or a leading `//` (a scheme-relative URL), comes an authority, read by
        // the standard; its userinfo is never kept, and a value the standard reads otherwise than
        // it was typed is not one this reads.
        let (authority, path) = if written_as_url(url) {
            let parsed = TypedUrl::parse(url).ok()?;
            (Some(parsed.authority()), parsed.path().strip_prefix('/')?)
        } else {
            (None, url.strip_prefix('/')?.split(['?', '#']).next().unwrap_or_default())
        };

        // Each non-empty segment with the byte offset just past its end, so `rest` can be
        // handed back as a slice of `url` rather than rebuilt.
        let mut segments: Vec<(&str, usize)> = Vec::new();
        let mut start = 0;
        for seg in path.split('/') {
            if !seg.is_empty() {
                segments.push((seg, start + seg.len()));
            }
            start += seg.len() + 1;
        }

        let marker_len = |at: usize| {
            markers.iter().find_map(|marker| {
                let parts: Vec<&str> = marker.split('/').collect();
                let here = segments.get(at..at + parts.len())?;
                here.iter().map(|(seg, _)| *seg).eq(parts.iter().copied()).then_some(parts.len())
            })
        };
        // An owner and a name in front of the marker, so the earliest candidate is the third.
        // An `@` in front of the marker is no name's (Gitea allows none in an owner, a repository
        // or a subpath) but a password's, written with a `/` in it: such a URL names nothing.
        (2..segments.len()).find_map(|at| {
            if segments.get(..at)?.iter().any(|(seg, _)| seg.contains('@')) {
                return None;
            }
            let len = marker_len(at)?;
            let (owner, _) = segments.get(at - 2)?;
            let (name, _) = segments.get(at - 1)?;
            let (_, end) = segments.get(at + len - 1)?;
            let rest = path.get(*end..)?.trim_start_matches('/');
            let page = read(rest)?;
            let site = authority.as_deref().map(|authority| {
                let prefix = segments.get(..at - 2).unwrap_or_default().iter().map(|(seg, _)| *seg);
                std::iter::once(authority).chain(prefix).collect::<Vec<_>>().join("/")
            });
            Some(Self { typed: redact::typed(url), site, slug: RepoSlug::new(*owner, *name), page })
        })
    }

    /// What the URL names, provided it is on `host`, the instance the command talks to.
    ///
    /// A URL on any other instance is a usage error naming both, rather than a request for the
    /// same `owner/name` on this one: one client speaks to one host. The two are compared as
    /// [`HostKey`]s, so a default port, a different letter case in the host name, and
    /// credentials in the URL do not make the same instance look like another. A path without
    /// scheme and host (`/owner/name/…`) is on whichever instance served it, which is `host`.
    pub fn on(self, host: &HostKey) -> Result<OnInstance<T>> {
        if let Some(site) = &self.site {
            refuse_other_host(&self.typed, site, host)?;
        }
        Ok(OnInstance { host: host.clone(), slug: self.slug, page: self.page })
    }

    /// The URL as it was given, for a message, with any credentials in it masked.
    pub fn as_str(&self) -> &str {
        &self.typed
    }
}

impl<T> fmt::Display for InstanceUrl<T> {
    /// The URL as it was given, with any credentials in it masked.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.typed)
    }
}

/// A usage error unless `named`, a host a command-line value or a URL names, is `host`, the one
/// the command talks to.
///
/// Both are compared as [`HostKey`]s, so a subpath install and a default port read as the host
/// they are: `https://example.org:443/gitea/o/r` names `example.org/gitea`. `typed` is the value
/// as the user wrote it, for the message. A host that is not the client's is refused rather than
/// read as the same `owner/name` on this instance: one client speaks to one host.
pub fn refuse_other_host(typed: &str, named: &str, host: &HostKey) -> Result<()> {
    let other = |named: &str| {
        usage(format!(
            "{typed} names host {named}, but this command is talking to {host}; add --host {named}"
        ))
    };
    match HostKey::parse(named) {
        Ok(_) if host.same_host(named, HostPart::Site) => Ok(()),
        Ok(key) => Err(other(key.as_str())),
        Err(_) => Err(other(&redact::typed(named))),
    }
}

/// A usage error when `named`, the host a command-line value names, is written with `https://`
/// and the instance the command talks to is reached at `web_base` over plain http: its token
/// would travel in the clear to someone who asked for TLS. `typed` is the value, for the message.
pub fn refuse_plain_http(typed: &str, named: &str, web_base: &str) -> Result<()> {
    let scheme = |v: &str| v.trim().split_once("://").map(|(s, _)| s.to_ascii_lowercase());
    if scheme(named).as_deref() == Some("https") && scheme(web_base).as_deref() == Some("http") {
        return Err(usage(format!(
            "{typed} names its instance over https, but this command reaches it at {}, over \
             plain http, where its token would travel in the clear; log in to it over https: {}",
            redact::url(web_base),
            crate::error::render::command(
                "auth login",
                Some(&format!(
                    "https://{}",
                    web_base.split_once("://").map_or(web_base, |(_, r)| r)
                )),
                None
            ),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: free text that mentions a URL (a workflow named `Mirror to
    /// https://github.com/acme/x`) read as one. Only a value that starts with a scheme's `://`, or
    /// with `//`, is written as a URL.
    #[test]
    fn a_value_is_written_as_a_url_only_from_its_start() {
        for url in ["https://h/o/r", "git+ssh://h/o/r", "//h/o/r", "  HTTP://h", "a1.b-c+d://x"] {
            assert!(written_as_url(url), "{url:?}");
        }
        for text in
            ["Mirror to https://github.com/acme/x", "1http://x", "://x", "/o/r/pulls/1", "a b://x"]
        {
            assert!(!written_as_url(text), "{text:?}");
        }
        // A userinfo holds no `/`: an `@` after one is a path's.
        assert!(!credentials_before_a_repository("alice:deps/@types/node/v20"));
        assert!(credentials_before_a_repository("ada:s3cret@gitea/o/r"));
    }

    /// The strict test a refusal may rest on: only what is surely `USER:PASS@HOST…`.
    #[test]
    fn only_a_sure_credential_is_one() {
        for yes in [
            "ada:s3cret@forge.test/o/r",
            "ada:s3cret@forge.test:3000/o/r",
            "ada:s3cret@10.0.0.1/o/r",
            "ada:p@ss@forge.test/o/r",
            "ada:s3cret@[::1]:3000/o",
            ":t0ken@forge.test/o/r",
            "ada:s3cret@forge.test:3000",
            // An `@` further on does not hide the credentials before it.
            "ada:s3cret@forge.test/o/r/@x",
            // `_` in a host's label, as a container's name has it.
            "ada:s3cret@gitea_web:3000/o/r",
            "ada:s3cret@git_host.example.com/o/r",
            // A one-word host before an OWNER/NAME path, `localhost` among them.
            "ada:pw@localhost/o/r",
            "ada:s3cret@gitea/o/r",
        ] {
            assert!(carries_credentials(yes), "{yes:?}");
            assert!(!echoed(yes).contains("s3cret") && !echoed(yes).contains(":pw@"), "{yes:?}");
            assert!(!masked(yes).contains("s3cret"), "{yes:?}");
        }
        for no in [
            "Publish: @acme/widgets",
            "alice:deps@v2/bump",
            "docs/a:b@c/d.md",
            "ada:bump-node@v20.x",
            "fix@v2",
            "a:b",
            "ada:@forge.test/o",
            // Nothing after the host: a branch or a name as much as an address.
            "alice:bump@1.2.3.4",
            "alice:update@package.json",
            "notify:team@example.com",
            "ada:s3cret@forge.test",
        ] {
            assert!(!carries_credentials(no), "{no:?}");
        }
        // An empty user is still a credential, and masked.
        let shown = masked_text("push to :t0ken@forge.test/o/r now");
        assert!(!shown.contains("t0ken"), "{shown}");
        // Masked across the whole token: a quote in the password, punctuation after an empty
        // user.
        for text in [
            "\"ada:pa'ss@forge.test/o/r\"",
            "push :!t0ken@forge.test/o/r",
            "(:'t0ken@forge.test/o/r)",
        ] {
            let shown = masked_text(text);
            assert!(!shown.contains("pa'ss") && !shown.contains("t0ken"), "{text}: {shown}");
        }
        assert!(!masked(":!t0ken@forge.test/o/r").contains("t0ken"));
        // A userinfo holds no whitespace: a name with a space before its `@` is a name.
        assert_eq!(masked("Publish: @acme/widgets"), "Publish: @acme/widgets");
        // A value of several words is masked word by word, echoed alike.
        for shown in
            [masked("Deploy ada:s3cret@forge.test/o/r"), echoed("Deploy ada:s3cret@forge.test/o/r")]
        {
            assert!(!shown.contains("s3cret") && shown.starts_with("Deploy "), "{shown}");
        }
        assert_eq!(echoed("Publish: @acme/widgets"), "Publish: @acme/widgets");
        // A URL wrapped in punctuation, or behind `x=`, is masked when echoed too.
        for wrapped in [
            "<https://ada:s3cret@forge.test/o/r>",
            "(https://ada:s3cret@forge.test/o/r)",
            "x=https://ada:s3cret@forge.test/o/r",
            "(ada:s3cret@forge.test/o/r)",
        ] {
            assert!(!echoed(wrapped).contains("s3cret"), "{wrapped}: {}", echoed(wrapped));
        }
        assert_eq!(masked("CI: deploy@eu/prod"), "CI: deploy@eu/prod");
        // A URL is left to the URL masking, which keeps its scheme (and reads an `@` anywhere
        // in it as possibly ending a userinfo, so it hides what is before one, by design);
        // this masking no longer reads the scheme as a user and drops it.
        let shown = masked_text("see https://forge.test:3000/o/r/src/@types/x");
        assert!(shown.starts_with("see https://"), "{shown}");
        assert_eq!(
            masked_text("see https://forge.test:3000/o/r"),
            "see https://forge.test:3000/o/r"
        );
        let shown = masked_text("see https://ada:pw@forge.test/o/r");
        assert!(shown.contains("https://") && !shown.contains(":pw"), "{shown}");
    }

    /// Bug this prevents: `gea ci ada:pw@localhost` sent the password as a branch's name.
    /// `localhost` is a sure host whatever follows it, as it always was: refused and masked. A
    /// fork's branch named so is still named in the OWNER/REPO:BRANCH form.
    #[test]
    fn localhost_is_a_sure_host_whatever_follows_it() {
        for address in [
            "ada:pw@localhost",
            "see ada:pw@localhost",
            "ada:pw@localhost/o/r",
            "ada:pw@localhost:3000",
        ] {
            let core = address.trim_start_matches("see ");
            assert!(surely_carries_credentials(core), "{address}");
            assert!(carries_credentials(core), "{address}");
            assert!(!echoed(address).contains(":pw@"), "{address}");
            assert!(!masked(address).contains(":pw@"), "{address}");
        }
        // `localhost` is any case, and a host whatever follows it.
        for address in ["ada:pw@LOCALHOST", "ada:pw@Localhost/o/r", "ada:pw@localhost#x"] {
            assert!(surely_carries_credentials(address), "{address}");
        }
        // A dotted name is surely a host only before a `/` or a `:PORT`: git allows `#` (and a
        // name may hold `?`) where a branch is meant.
        for name in ["ada:pw@forge.test?ref=main", "ada:pw@forge.test#readme"] {
            assert!(!surely_carries_credentials(name), "{name}");
        }
        assert!(surely_carries_credentials("ada:pw@forge.test:3000#readme"));
    }

    /// The sure test, which a selector refuses on, against the broad one, which only masks: a
    /// one-word host before OWNER/NAME may be a fork's branch (`alice:deps@scope/pkg/v2`).
    #[test]
    fn a_sure_credential_is_narrower_than_a_carried_one() {
        for sure in [
            "ada:s3cret@forge.test/o/r",
            "ada:s3cret@10.0.0.1/o/r",
            "ada:pw@localhost/o/r",
            "ada:s3cret@gitea:3000/o/r",
            // A user name of RFC 3986's userinfo characters.
            "bot+ci:tok@forge.test/o/r",
            "ada%40corp.com:s3cret@forge.test/o/r",
        ] {
            assert!(surely_carries_credentials(sure), "{sure}");
            assert!(carries_credentials(sure), "{sure}");
        }
        assert!(!surely_carries_credentials("alice:deps@scope/pkg/v2"));
        assert!(carries_credentials("alice:deps@scope/pkg/v2"));
        // An address with a userinfo anywhere in a value, wrapped or not, written as a URL.
        for wrapped in ["<https://ada:s3cret@forge.test/o/r>", "x=https://a:b@h/o", "(//a:b@h/o)"] {
            assert!(written_as_address(wrapped), "{wrapped}");
        }
        assert!(!written_as_address("Mirror to https://github.com/acme/x"));
        assert!(written_as_address("https://forge.test/o/r"));
        // Any `@` after a `://` is refused, bluntly, an `@` in a path included.
        for at in [
            "x=https://a:p/ss@h.example/o",
            "x=https://a:p?ss@h.example/o",
            "Mirror to https://h.example:3000/o/@x",
        ] {
            assert!(written_as_address(at), "{at}");
        }
    }

    /// A URL in a value is read as a browser or a server reads it (WHATWG, the `url` crate):
    /// a userinfo is what that reading finds, and a URL it cannot read is unreadable, which a
    /// refusal treats as unsafe. Every shape the hand-rolled readings disagreed on, by name.
    #[test]
    fn a_url_in_text_is_read_as_a_browser_reads_it() {
        use UrlReading::{Plain, Unreadable, Userinfo};
        let other = Userinfo;
        for (text, want) in [
            // A userinfo, a password's or a user's alone.
            ("x=https://ada:s3cret@forge.test/o/r", vec![other]),
            ("Mirror to https://alice@forge.test/x", vec![other]),
            ("Mirror to https://ghp_t0ken@github.com/x", vec![other]),
            ("Mirror to https://git@github.com/acme/x", vec![other]),
            ("Mirror to https://git:pw@github.com/acme/x", vec![other]),
            ("<https://ada:s3cret@forge.test/o/r>", vec![other]),
            // A password holding a `/`, `?` or `#` makes a URL no parser reads: unreadable.
            ("x=https://ada:pa/ss@forge.test/o/r", vec![Unreadable]),
            ("x=https://ada:s3?cret@forge.test/o/r", vec![Unreadable]),
            ("x=https://ada:s3#cret@forge.test/o/r", vec![Unreadable]),
            ("x=https://ada:pa/ss@localhost", vec![Unreadable]),
            ("x=https://ada:pa/ss@gitea/o/r", vec![Unreadable]),
            // A port, then an `@` further on: a host, a port and a path, as a server reads it.
            ("x=https://ada:2024#Winter@forge.test/o/r", vec![Plain]),
            ("x=https://ada:1234/x@forge.test/o/r", vec![Plain]),
            ("x=https://ada.lovelace:2024/x@forge.test/o/r", vec![Plain]),
            ("Publish to https://npm.example:4873/@acme.io/widgets", vec![Plain]),
            ("Publish to https://localhost:4873/@acme.io/widgets", vec![Plain]),
            ("Publish to https://gitea:3000/o/@acme.io/w", vec![Plain]),
            ("Notify https://jenkins:8080/job/x?to=ops@acme.io", vec![Plain]),
            ("Mirror to https://h.example:3000/o/@x", vec![Plain]),
            ("Mirror to https://forge.test/o/r/@types/node", vec![Plain]),
            ("Publish to https://[::1]:4873/@acme.io/widgets", vec![Plain]),
            ("Publish to https://[::1]/@acme.io/widgets", vec![Plain]),
            ("Mirror to https://forge.test:/o/@acme.io", vec![Plain]),
            ("Mirror to https://github.com/acme/x", vec![Plain]),
            // A URL inside another's query is read too.
            ("https://h.example/go?u=https://a:b@x.example/y", vec![Plain, other]),
            ("CI: lint", vec![]),
            // A URL no parser reads with no `@` after its `://` hides no password: plain.
            ("Check http:// links", vec![Plain]),
            ("Lint (*://)", vec![Plain]),
            ("Probe https://localhost:99999/x", vec![Plain]),
            ("Probe https://localhost:99999/x@forge.test/o", vec![Unreadable]),
            // A password holding a space: the `@` is past the whitespace the URL stopped at.
            ("Mirror to https://ada:my pass@forge.test/x", vec![Unreadable]),
            ("Mirror to https://ada:my pass/x@forge.test/x", vec![Plain]),
            // A port-like password then a space: the URL reads whole, with nothing after its
            // authority, so the next word's `@` may end its password.
            ("x=https://ada:2024 Winter@forge.test/o/r", vec![Unreadable]),
            ("x=https://forge.test/o/r team@example.com", vec![Plain]),
            // From the `://` to the first `/`, `?` or `#`, spaces included: an `@` there may end
            // a password with spaces in it, however many words long.
            ("x=https://ada:my long pass@forge.test/o/r", vec![Unreadable]),
            ("Check http:// links and ping @ops", vec![Unreadable]),
            ("Check http:// links/docs and ping @ops", vec![Plain]),
        ] {
            assert_eq!(url_readings(text), want, "{text}");
        }
    }

    /// The refusal of every argument parser is blunt: a `://` (or a leading `//`) and an `@`
    /// anywhere after it, whatever a reading makes of it, is an address that may hide a
    /// password.
    #[test]
    fn an_at_anywhere_after_a_scheme_is_an_address() {
        for unsafe_ in [
            "https://ada:my p/ss@forge.test/o/r",
            "x=https://ada:2024#Winter@forge.test/o/r",
            "Publish to https://npm.example:4873/@acme.io/widgets",
            "Check http:// links and ping @ops",
            "//ada:s3cret@forge.test/o/r",
            "(//a:b@h/o)",
            "https://git@github.com/acme/x",
            // A leading `//` with an `@`, whatever `://` comes later.
            "//ada:my p/ss@forge.test/o/r x://y",
            // An `@` after a later `://`.
            "a://b c https://ada:pw@h/o",
        ] {
            assert!(holds_unreadable_url(unsafe_), "{unsafe_}");
            assert!(written_as_address(unsafe_), "{unsafe_}");
        }
        for fine in
            ["Mirror to https://github.com/acme/x", "Publish: @acme/widgets", "a:b@c/d", "x@y"]
        {
            assert!(!holds_unreadable_url(fine), "{fine}");
        }
        assert!(written_as_address("https://forge.test/o/r"));
    }

    /// Text around and inside an address, with multi-byte characters at every boundary, for
    /// the tests that no input panics.
    pub(crate) fn unicode_samples() -> Vec<String> {
        let marks = ["", "\u{201c}", "\u{201d}", "\u{2192}", "\u{e9}", "\u{1f600}", "\u{2019}"];
        let shapes = [
            "https://ada:s3cret@forge.test/o/r",
            "x://y",
            "://",
            "a:b@c/d/e",
            "https://h/o/r/@x",
            "//ada:pw@h/o",
            "o/r:branch",
            "#3",
        ];
        let mut out = Vec::new();
        for shape in shapes {
            for mark in marks {
                out.push(format!("{mark}{shape}{mark}"));
            }
            for (i, _) in shape.char_indices().chain([(shape.len(), ' ')]) {
                for mark in marks {
                    out.push(format!("{}{mark}{}", &shape[..i], &shape[i..]));
                }
            }
        }
        out
    }

    /// Bug this prevents: a multi-byte character just before a `://` (`\u{201c}https://…`)
    /// sliced mid-character, a panic. No text may panic any reading of an address.
    #[test]
    fn no_text_panics_a_reading_of_an_address() {
        for text in unicode_samples() {
            let _ = url_readings(&text);
            let _ = written_as_address(&text);
            let _ = written_as_url(&text);
            let _ = unwrapped(&text);
            let _ = carries_credentials(&text);
            let _ = surely_carries_credentials(&text);
            let _ = masked(&text);
            let _ = masked_text(&text);
            let _ = echoed(&text);
        }
    }

    /// A user in an https URL, `git` included, is masked by every masker: under https any user
    /// may be a token, as the credential checks read it.
    #[test]
    fn a_user_in_an_https_url_is_masked_git_included() {
        let typed = "Mirror to https://git@github.com/acme/x";
        assert!(!masked("https://git@github.com/acme/x").contains("git@"));
        assert!(!echoed(typed).contains("git@"), "{}", echoed(typed));
        assert!(!masked_text(typed).contains("git@"));
        assert!(!masked("https://alice@github.com/acme/x").contains("alice"));
    }

    /// Bug this prevents: a password with spaces in it shown in part, since every masker read
    /// the text word by word. From a `://` to the last `@` before the first `/`, `?` or `#`,
    /// spaces included, is masked by each.
    #[test]
    fn a_password_with_spaces_is_masked_whole() {
        let typed = "see https://ada:my long s3cret@forge.test/o/r please";
        for shown in [masked(typed), echoed(typed), masked_text(typed)] {
            assert_eq!(shown, "see https://<redacted>@forge.test/o/r please");
        }
        // One with no space before its `@` is the word maskers' as before.
        assert_eq!(
            masked_text("see https://forge.test/o/r/@x and a@b"),
            "see https://<redacted>@x and a@b"
        );
    }

    /// Display masking is broad, as hiding too much costs nothing: every `@` is looked at, a
    /// one-word host counts when a path follows, and a word is read without the punctuation
    /// around it.
    #[test]
    fn display_masking_hides_any_credential_it_might_be() {
        for (text, secret) in [
            ("(ada:s3cret@forge.test/o/r),", "s3cret"),
            ("u:s3cret@localhost/o/r", "s3cret"),
            ("u:s3cret@host.io/path@v2", "s3cret"),
            ("ada:p@ss@forge.test/o/r", "p@ss"),
            ("<u:s3cret@gitea:3000/o>", "s3cret"),
            ("\"u:s3cret@gitea/o/r\";", "s3cret"),
        ] {
            let shown = masked_text(text);
            assert!(!shown.contains(secret), "{text:?}: {shown}");
        }
        for text in ["fix@v2", "a:b", "x@y", "mail me@home"] {
            assert_eq!(masked_text(text), text);
        }
        // A bare address or a one-word host with nothing after it is masked: over-masking only
        // hides text.
        // So is `ada:bump-node@v20.x`, which the free-text redaction reads as an address.
        for text in ["u:pw@10.0.0.1", "u:pw@gitea", "ada:fix@v2", "ada:bump-node@v20.x"] {
            assert!(
                !masked_text(text).contains(":pw@")
                    && !masked_text(text).contains(":fix@")
                    && !masked_text(text).contains(":bump-node@"),
                "{text}"
            );
        }
    }

    /// Bug this prevents: `USER:PASS@HOST/…` with no scheme shown with its password.
    #[test]
    fn a_credentialed_address_is_masked_in_any_shape() {
        for raw in [
            "ada:s3cret@forge.test/o/r",
            "ada:p@ss@forge.test/o/r",
            "ada:s3cret@forge.test",
            "u:s3cret@10.0.0.1/o/r",
            "u:s3cret@host:3000/o/r",
            "u:s3cret@[::1]:3000/o",
            " ada:s3cret@forge.test/o/r ",
        ] {
            let shown = masked(raw);
            assert!(!shown.contains("s3cret") && !shown.contains("p@ss"), "{raw:?}: {shown}");
            assert!(shown.contains('@'), "{raw:?}: {shown}");
        }
        for raw in ["fix@v2", "a:b", "x@y", ""] {
            assert_eq!(masked(raw), raw);
        }
        assert!(!masked("https://ada:s3cret@forge.test/o/r").contains("s3cret"));
    }

    fn host(h: &str) -> HostKey {
        HostKey::parse(h).expect("a host")
    }

    /// Parse and check against `h`, for the tests that are about the path, not the host.
    fn on<'a, T>(
        url: &'a str,
        markers: &[&str],
        read: impl FnMut(&'a str) -> Option<T>,
    ) -> Option<(String, T)> {
        let checked = InstanceUrl::parse(url, markers, read)?.on(&host("h")).ok()?;
        Some((checked.slug.to_string(), checked.page))
    }

    #[test]
    fn web_paths_name_their_repository_and_what_follows_the_marker() {
        let pulls = &["pulls", "pull"][..];
        let runs = &["actions/runs"][..];
        let parse = |url, markers| on(url, markers, Some);
        let hit = |slug: &str, rest: &'static str| Some((slug.to_owned(), rest));
        assert_eq!(parse("https://h/o/r/pulls/42", pulls), hit("o/r", "42"));
        assert_eq!(parse("https://h/o/r/pull/42/files", pulls), hit("o/r", "42/files"));
        assert_eq!(parse("https://h/o/r/pulls/42?x=1#y", pulls), hit("o/r", "42"));
        assert_eq!(parse("https://h/o/r/pulls/42#issuecomment-9", pulls), hit("o/r", "42"));
        assert_eq!(parse("/o/r/actions/runs/6442/jobs/1", runs), hit("o/r", "6442/jobs/1"));
        assert_eq!(parse("https://h:443/o/r/actions/runs/7/", runs), hit("o/r", "7/"));
        assert_eq!(parse("https://h/o/r/actions/runs", runs), hit("o/r", ""));
        assert_eq!(parse("https://h/o/r/actions/runs/7", pulls), None);
        // Path-only means a leading `/`; a bare `owner/name/…` is not a URL.
        assert_eq!(parse("o/r/actions/runs/7", runs), None);
        // The userinfo ends at its last `@`. One the standard reads otherwise than it was typed
        // (a `?` in the password ends the authority, a `/` starts the path) is not a URL this
        // reads; this read `u:P@ss?x` as the userinfo once, by a reading no URL library shares.
        assert_eq!(parse("https://u:P@ss@h/o/r/pulls/42", pulls), hit("o/r", "42"));
        assert_eq!(parse("https://u:P%3Fss@h/o/r/pulls/42", pulls), hit("o/r", "42"));
        for typed in [
            "https://u:P@ss?x@h/o/r/pulls/42",
            "https://u:Ab/Cd@h/o/r/pulls/42",
            "https://u:P@ss/x@h/o/r/pulls/42",
            "https://TOKEN/x@h/o/r/pulls/42",
            "https://ab/cd/ef@h/o/r/pulls/42",
            "//TOKEN/x@h/o/r/pulls/42",
            "/ab/cd@h/o/r/pulls/42",
        ] {
            assert_eq!(parse(typed, pulls), None, "{typed}");
        }
        // After the marker, an `@` is a file's or a query's.
        assert_eq!(parse("https://h/o/r/pulls/42/a@b", pulls), hit("o/r", "42/a@b"));
        assert_eq!(parse("https://h/o/r/pulls/42?next=a@b", pulls), hit("o/r", "42"));
        // The marker needs an owner and a name in front of it.
        assert_eq!(parse("https://h/r/pulls/42", pulls), None);
        assert_eq!(parse("https://h", pulls), None);
    }

    /// Bug this prevents: a marker word that is also an owner's or a repository's name read as
    /// the marker. `/pull/pulls/pulls/3` is pull request 3 of `pull/pulls`, and was no pull
    /// request at all; under a subpath, the first `pulls` after `/gitea/o` is the repository.
    #[test]
    fn a_marker_that_is_also_a_name_is_passed_over_for_a_later_one() {
        let pulls = &["pulls", "pull"][..];
        let number = |rest: &str| rest.split('/').next()?.parse::<u32>().ok();
        let parse = |url, h: &str| {
            let checked = InstanceUrl::parse(url, pulls, number)?.on(&host(h)).ok()?;
            Some((checked.slug.to_string(), checked.page))
        };
        let hit = |slug: &str, n| Some((slug.to_owned(), n));
        assert_eq!(parse("https://h/pull/pulls/pulls/3", "h"), hit("pull/pulls", 3));
        assert_eq!(parse("/pull/pulls/pulls/3", "h"), hit("pull/pulls", 3));
        assert_eq!(parse("https://h/o/pulls/pulls/3/files", "h"), hit("o/pulls", 3));
        assert_eq!(parse("https://h/gitea/o/pulls/pulls/3", "h/gitea"), hit("o/pulls", 3));
        assert_eq!(parse("https://h/pulls/pull/pull/3", "h"), hit("pulls/pull", 3));
        assert_eq!(parse("https://h/o/pulls/pulls", "h"), None);
    }

    /// Bug this prevents: a URL on another instance read as the same `owner/name` on this one.
    /// The instance is compared as a host key, subpath and port included.
    #[test]
    fn a_url_is_usable_only_on_the_instance_it_names() {
        let url = |u| InstanceUrl::parse(u, &["pulls"], Some).expect("a web path");
        for (u, h) in [
            ("https://h/o/r/pulls/1", "h"),
            ("https://H:443/o/r/pulls/1", "h"),
            ("https://u:p@w@h:3000/sub/o/r/pulls/1", "h:3000/sub"),
            ("//h:3000/o/r/pulls/1", "h:3000"),
            ("/o/r/pulls/1", "anything.example"),
        ] {
            let checked = url(u).on(&host(h)).unwrap_or_else(|e| panic!("{u} on {h}: {e}"));
            assert_eq!((checked.host, checked.slug.to_string()), (host(h), "o/r".to_owned()));
        }
        for (u, h, named) in [
            ("https://other/o/r/pulls/1", "h", "other"),
            ("https://h/sub/o/r/pulls/1", "h", "h/sub"),
            ("https://h:3000/o/r/pulls/1", "h", "h:3000"),
            ("https://h/o/r/pulls/1", "h/sub", "h"),
            // A scheme-relative URL names its instance as a full one does.
            ("//other:3000/o/r/pulls/1", "h", "other:3000"),
            ("//u@other/o/r/pulls/1", "h", "other"),
        ] {
            let e = url(u).on(&host(h)).expect_err(u);
            assert_eq!(e.exit_code(), 2, "{u}");
            assert!(e.to_string().contains(&format!("add --host {named}")), "{u}: {e}");
            // Quoted as typed, less any credentials.
            assert!(e.to_string().starts_with(&redact::typed(u)), "{u}: {e}");
            assert!(!e.to_string().contains("u@"), "{u}: {e}");
        }
    }
}
