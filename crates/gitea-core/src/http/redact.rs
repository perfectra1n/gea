//! Scrubbing credentials out of anything we might print.
//!
//! Every debug/trace path in this crate goes through here, because the failure mode is
//! catastrophic and silent: a user pastes `gea --debug` output into a bug report and has now
//! published a token with write access to their repositories. There is no way to un-publish
//! it.
//!
//! Three things carry credentials, and all three are handled: the `Authorization`, `Sudo`, and
//! `X-GITEA-OTP` headers; the `?token=` / `?access_token=` query parameters that Gitea
//! still accepts for compatibility; and `https://user:pass@host` (or `https://TOKEN@host`)
//! credentials embedded in a URL. `Sudo` is included even though it is a username rather than a secret — it names a
//! third party the operator impersonated, which does not belong in a pasted log either.
//!
//! # Masking a value reads nothing
//!
//! A value is masked by two rules that work out nothing about the value's structure, so no
//! parser can read it differently from them. They mask more than a parser would, and never
//! less:
//!
//! 1. **The query.** Everything from the first `?` or `#` is read as `name=value` pairs, split on
//!    `&`, `#` and any further `?`, and the value of every name [`is_sensitive_query`] holds is masked,
//!    whatever its case or percent-encoding. A fragment is read the same way, for an implicit
//!    grant's `#access_token=`. With or without a scheme: `gea api /repos/o/r?token=…` is one.
//! 2. **The userinfo.** When the value holds an `@`, everything from the start of its authority
//!    (after `scheme://`, after a leading `//`, or the value's start) to its **last** `@` is
//!    masked. A password may hold any of `:`, `@`, `/`, `?` and `#`, and from the string alone
//!    no reading of where its userinfo ends is safe: `https://u:a/b?c@h` is a password `a/b?c`.
//!    The last `@` is never in front of the end of a userinfo.
//!
//! The price of rule 2 is that an `@` in a path or a query is masked as though it ended a
//! userinfo: `https://h/o/r/src/a@b` prints as `https://<redacted>@b`, and a value without a
//! scheme, `feature/a@b`, as `<redacted>@b`. A URL the client builds percent-encodes an `@` in its
//! query, so this costs only the middle of a value someone typed with one in it.
//!
//! Neither rule sees a value that was encoded, split or reworded before it was printed. What a
//! command line and its environment hold is looked for besides, in every spelling: see [`Typed`].

use std::borrow::Cow;
use std::ops::Range;

mod typed;

pub use typed::Typed;

/// What replaces a redacted value. Deliberately not `***` — a distinctive marker is easy to
/// grep for in a test that asserts nothing leaked.
pub const MASK: &str = "<redacted>";

/// Header names whose values must never be printed. Compared ASCII-case-insensitively, since
/// HTTP header names are case-insensitive and `http::HeaderName` lowercases while a
/// hand-assembled `Vec<(String, String)>` may not.
pub const SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "sudo",
    "x-gitea-otp",
    "x-gitea-otp",
    "cookie",
    "set-cookie",
    // An HTTP signature authenticates its request until it expires; its digest goes with it.
    "signature",
    "digest",
];

/// Query parameter names masked although the word rule ([`is_sensitive_name`]) does not mask
/// them in a body. Every other sensitive query name is masked by that rule, the same one a body
/// key is masked by, so a credential sent in the query (`gea api --input FILE -f new_password=…`)
/// is masked exactly when it would be in a body.
///
/// `code` is the OAuth2 authorization code: single-use, but until it is spent it is a bearer
/// credential that anyone can exchange for a real token, and `--debug` prints the URL of the very
/// request that spends it. `key` is how storage servers and other forges take an API key. Neither
/// is masked in a body, where `code` is a file's or a snippet's and `key` an SSH or GPG *public*
/// key.
pub const SENSITIVE_QUERY_NAMES: &[&str] = &["code", "key"];

/// Words that mark a name, a JSON or form key or a query parameter, as holding a secret, matched
/// case-insensitively as substrings: `password`, `new_password`, `authorization_header`,
/// `client_secret`, `access_token`, …
///
/// A bare `key` is deliberately absent: an SSH or GPG *public* key is not a secret, and masking
/// it would make the preview of `gea user ssh-key add` useless.
///
/// The list follows Gitea's own form and API field names: the account form's `old_password`,
/// `password` and `retype`; the two-factor forms' `passcode` and scratch `token`; OAuth's
/// `client_secret`, `code_verifier` and `refresh_token`; an authentication source's
/// `bind_password` and `oauth2_secret`; a webhook's `authorization_header`. Other forges' and
/// storage servers' query names (`private_token`, `auth_token`, `api_key`, `apikey`, `passwd`)
/// are covered by the same words.
pub const SENSITIVE_WORDS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "retype",
    "secret",
    "token",
    "credential",
    "private_key",
    "api_key",
    "apikey",
    "authorization",
    "code_verifier",
    "recovery_code",
    "scratch",
];

/// Words too short to match as substrings (`otp` is in `footprint`), so matched only as a whole
/// segment of a name split on `_`, `-` and `.`: `otp`, `totp_code`, `X-Gitea-OTP`.
pub const SENSITIVE_SEGMENTS: &[&str] = &["otp", "totp"];

/// Whether a name, a request-body key or a query parameter, holds a secret: the one rule for
/// both. See [`SENSITIVE_WORDS`] and [`SENSITIVE_SEGMENTS`]; a query also masks
/// [`SENSITIVE_QUERY_NAMES`] ([`is_sensitive_query`]).
///
/// It reads the name alone, never the value or the URL around it, so it masks the same whatever
/// any parser makes of the rest.
pub fn is_sensitive_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SENSITIVE_WORDS.iter().any(|w| name.contains(w))
        || name.split(['_', '-', '.']).any(|segment| SENSITIVE_SEGMENTS.contains(&segment))
}

/// Where a request body is going: what [`body_value`] needs beyond a key and a value.
#[derive(Debug, Clone, Copy, Default)]
pub struct BodyContext<'a> {
    /// The host (and port) the request is sent to. A URL in the body pointing there is the
    /// instance's own and is shown whole; see [`body_value`].
    instance: Option<&'a str>,
    /// An Actions secret, whose payload sits under the innocuous key `data`.
    data_is_secret: bool,
}

impl<'a> BodyContext<'a> {
    /// For a body sent to `request_url`. An Actions secret is recognised from the URL, so no
    /// caller has to remember to say so (see [`is_actions_secret_route`]).
    pub fn for_request(request_url: &'a str) -> Self {
        Self {
            instance: split_authority(request_url).map(|(_, authority, _)| host_part(authority)),
            data_is_secret: is_actions_secret_route(request_url),
        }
    }
}

impl BodyContext<'_> {
    /// `key` as the masking rule should read it: an Actions secret's payload sits under the
    /// innocuous key `data`, in the API's JSON and in the web form alike.
    fn key<'k>(&self, key: &'k str) -> &'k str {
        if self.data_is_secret && key == "data" { "secret" } else { key }
    }
}

/// Whether a URL or path addresses Actions secrets: path segments `actions` and `secrets`
/// adjacent, anywhere in the path. By segment rather than by substring, so the API's
/// `…/actions/secrets/NAME` and the web form's `…/settings/actions/secrets` (no trailing slash,
/// perhaps a query) are both caught, and `…/actions/secrets-backup` is not.
pub fn is_actions_secret_route(url: &str) -> bool {
    let path = match split_authority(url) {
        Some((_, _, rest)) => rest,
        None => url,
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    segments.windows(2).any(|w| w[0] == "actions" && w[1] == "secrets")
}

/// The one rule for a value in a request body, whatever the encoding:
///
/// 1. masked whole when its key looks like a secret (see [`is_sensitive_name`]);
/// 2. when its key names a URL (`url`, `target_url`, a webhook's `config.url`, …) and the URL
///    points anywhere but the instance the request goes to, its path and query are masked and
///    only `scheme://host` is kept. A webhook receiver's URL *is* its credential — Slack's
///    `hooks.slack.com/services/T…/B…/<secret>`, Discord's `/api/webhooks/<id>/<token>`, Teams',
///    Matrix's `?access_token=` — and no list of receivers stays complete, so the rule is about
///    where the URL points rather than whose service it is. The instance's own URLs are exempt
///    because their paths are repositories and users, which the reader needs to check;
/// 3. otherwise any credential shaped like a URL is redacted (`clone_addr=https://bob:tok@…`).
///
/// [`json_body`] applies it at every depth of a JSON document; [`body_pairs`] to form fields,
/// whether `application/x-www-form-urlencoded` or multipart.
pub fn body_value(cx: BodyContext<'_>, key: &str, value: &str) -> String {
    let key = cx.key(key);
    if is_sensitive_name(key) && !value.is_empty() {
        return MASK.to_owned();
    }
    if key.to_ascii_lowercase().ends_with("url")
        && let Some(masked) = foreign_url_path_masked(cx.instance, value)
    {
        return masked;
    }
    url_or_urls_in(value).into_owned()
}

/// Whether `s` is one URL and nothing else: `scheme://…` with no whitespace. A body value that
/// is one (`clone_addr`) is redacted as a URL; anything else (an issue comment) only has the
/// URLs inside it redacted, each on its own ([`urls_in_text`]) — handing prose to [`url()`] would
/// read `https://example.com or email bob@example.com` as having `example.com or email bob`
/// for its userinfo.
pub fn is_single_url(s: &str) -> bool {
    let Some((scheme, rest)) = s.split_once("://") else { return false };
    !scheme.is_empty()
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        && !rest.is_empty()
        && !s.chars().any(char::is_whitespace)
}

fn url_or_urls_in(s: &str) -> Cow<'_, str> {
    if is_single_url(s) { url(s) } else { urls_in_text(s) }
}

/// Redact every address embedded in free text that can carry a credential, leaving the rest
/// byte-for-byte alone:
///
/// - a `scheme://` URL, by [`url()`];
/// - a scheme-relative `//user:pass@host/…` one, by [`url()`] too;
/// - a `user:pass@host` with no scheme at all, including scp-style `user:pass@host:owner/repo`:
///   what stands before the `@` is masked. It must go on like an address, with a path after
///   the host (`…@host/x`, `…@host:o/r`) or a dotted host that ends it, and its user must be
///   no scheme written without `//` (`mailto:`, `npm:`), since `cc:bob@example.com` and
///   `npm:react@18.2.0` are written alike. A commit trailer's or mail header's word
///   (`Signed-off-by:alice@example.com`, `To:bob@example.com`) needs the path.
///
/// A plain login with no password (`git@host:owner/repo.git`, scp's usual form) is left alone:
/// it hides nothing, and rewriting it would only make a remote unrecognisable. So are `a:b` and
/// `x@y`.
pub fn urls_in_text(s: &str) -> Cow<'_, str> {
    let schemed = schemed_urls_in_text(s);
    if !schemed.contains("//") && !schemed.contains('@') {
        return schemed;
    }
    match bare_addresses_in_text(&schemed) {
        Cow::Borrowed(_) => schemed,
        Cow::Owned(masked) => Cow::Owned(masked),
    }
}

/// [`urls_in_text`]'s first pass: every `scheme://` URL.
fn schemed_urls_in_text(s: &str) -> Cow<'_, str> {
    if !s.contains("://") {
        return Cow::Borrowed(s);
    }

    let mut out = String::with_capacity(s.len());
    let mut cursor = 0usize;
    let mut rewrote = false;

    while let Some(rel) = s[cursor..].find("://") {
        let sep = cursor + rel;
        // Bounded by `cursor`: two URLs can abut with no delimiter between them, and the second
        // token's start must not rewind into text already emitted.
        let start = token_start(s, cursor, sep);
        let end = token_end(s, sep);
        out.push_str(&s[cursor..start]);
        let token = &s[start..end];
        match url(token) {
            Cow::Borrowed(t) => out.push_str(t),
            Cow::Owned(t) => {
                out.push_str(&t);
                rewrote = true;
            }
        }
        cursor = end;
    }
    out.push_str(&s[cursor..]);

    if rewrote { Cow::Owned(out) } else { Cow::Borrowed(s) }
}

/// [`urls_in_text`]'s second pass, over what the first left: every `@` that ends a credential
/// written with no scheme.
///
/// The userinfo in front of an `@` is read back to whitespace only, never to `=`, `(` or a
/// quote, since a password may hold any of them (base64's `=` padding above all): read back to
/// one of them, the rest of the password was left in the clear. Within a word it starts after
/// the last `/` (the path of an address before it), and the punctuation in front of its user (a
/// bracket, a quote, a `key=`, JSON's `{"key":"`, a list's `,`) is not part of it. Each `@` reads back no further than the one before it, so the text
/// is walked a bounded number of times: linear however many it holds.
fn bare_addresses_in_text(s: &str) -> Cow<'_, str> {
    if !s.contains('@') {
        return Cow::Borrowed(s);
    }
    let mut out = String::new();
    let mut emitted = 0;
    let mut floor = 0;
    // A credential found in front of an `@` that no host followed: the password may hold an
    // `@`, so the next `@` of the word is tried against the same start, as `url()` reads a
    // userinfo to its last `@`.
    let mut pending: Option<usize> = None;
    for (at, c) in s.char_indices() {
        if c.is_whitespace() {
            floor = at + c.len_utf8();
            pending = None;
            continue;
        }
        if c != '@' {
            continue;
        }
        let from = floor.max(emitted);
        floor = at + 1;
        // Right after another `@`, what follows is that address's host.
        let after_at = s[..from].ends_with('@');
        let start = pending.or_else(|| credential_start(&s[from..at], after_at).map(|i| from + i));
        let Some(start) = start else { continue };
        let scheme_relative = s[..start].ends_with("//");
        // A trailer or header in front of an address (`Signed-off-by:alice@example.com`) is
        // no credential unless an address's path follows the host.
        let user = s[start..at].split(':').next().unwrap_or_default();
        let may_end = scheme_relative || !is_header_word(user);
        if host_with_path(&s[at + 1..], scheme_relative, may_end) {
            out.push_str(&s[emitted..start]);
            out.push_str(MASK);
            emitted = at;
            pending = None;
        } else {
            pending = Some(start);
        }
    }
    if emitted == 0 {
        return Cow::Borrowed(s);
    }
    out.push_str(&s[emitted..]);
    Cow::Owned(out)
}

/// Schemes written `name:` with no `//` (`mailto:bob@…`, `npm:react@18`), and a mail header's
/// `cc:`: in front of an `@` they are no user name with a password.
const SCHEME_LIKE: &[&str] =
    &["mailto", "npm", "pkg", "cc", "bcc", "tel", "sip", "sips", "xmpp", "urn", "news", "jar"];

/// Where in `before`, the text from the last whitespace up to an `@`, a credential starts:
/// after a scheme-relative `//`, or at a `user:password` whose user is not [`SCHEME_LIKE`].
/// `None` when what stands there is no credential: a plain login (`git`), or nothing.
fn credential_start(before: &str, after_at: bool) -> Option<usize> {
    // A leading bracket or quote, and a `key=` in front of the address, are not part of it.
    let lead = before.len() - before.trim_start_matches(['(', '[', '<', '"', '\'', '`']).len();
    let mut start = lead;
    let rest = &before[start..];
    if let Some(after) = rest.strip_prefix("//") {
        return (!after.is_empty() && !after.contains('/')).then_some(start + 2);
    }
    rest.find(':')?;
    // Within a word, the address before this one ends at its path's last `/`, when what is
    // before the `/` is an address (a host, dotted or with a port) and a `user:password`
    // follows it. Otherwise the `/` is the password's (`ada:s3/cr:3t`), and the word is read
    // whole.
    if let Some(slash) = before[start..].rfind('/')
        && before[start + slash + 1..].contains(':')
        && names_a_host(&before[start..start + slash], after_at && start == lead)
    {
        start += slash + 1;
    }
    // The user is a word: it starts after the punctuation in front of it (a `key=`, JSON's
    // `{"key":"`, a list's `,`), which no user name holds. Its `:` is the first one with a user
    // in front of it: a password may hold a quote or a `:`, and is masked whole.
    let word = &before[start..];
    let (colon, from) = word.match_indices(':').find_map(|(colon, _)| {
        let from = word[..colon].rfind(USER_ENDS).map_or(0, |d| d + 1);
        (from < colon).then_some((colon, from))
    })?;
    let (user, password) = (&word[from..colon], &word[colon + 1..]);
    let scheme_like = SCHEME_LIKE.iter().any(|s| s.eq_ignore_ascii_case(user));
    // `scheme://`: a URL's, which the first pass masked already, not a user and a password.
    let a_scheme = password.starts_with("//");
    (!password.is_empty() && !scheme_like && !a_scheme).then_some(start + from)
}

/// Whether `prefix`, what is before a `/` within a word, starts with an address's host: after
/// any `user:password@`, a dotted name, or a name with a numeric port after a userinfo (in
/// `prefix`, or just before it: `after_at`). A name
/// and a port with nothing before them reads as a user and a password as well (`ada:2024`), and
/// is no address.
fn names_a_host(prefix: &str, after_at: bool) -> bool {
    let first = prefix.split('/').next().unwrap_or_default();
    let (userinfo, host) = first.rsplit_once('@').map_or((after_at, first), |(_, h)| (true, h));
    let (name, port) = host.split_once(':').unwrap_or((host, ""));
    let named = !name.is_empty()
        && name.chars().all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'));
    let dotted = port.is_empty() && name.contains('.');
    let ported = userinfo && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit());
    named && (dotted || ported)
}

/// What a user name in front of a password never holds, so the user starts after it.
const USER_ENDS: &[char] = &['"', '\'', '`', '{', '}', '[', ']', '(', ')', '<', '>', ',', ';', '='];

/// The commit trailers and mail headers that name an address, written without their space
/// (`Signed-off-by:alice@example.com`, `To:bob@example.com`).
const HEADERS: &[&str] = &[
    "signed-off-by",
    "co-authored-by",
    "reviewed-by",
    "acked-by",
    "tested-by",
    "reported-by",
    "suggested-by",
    "helped-by",
    "cc",
    "reply-to",
    "to",
    "from",
    "bcc",
    "sender",
    "author",
    "committer",
];

/// Whether `user`, what stands before the `:` of a `user:password@`, is one of [`HEADERS`], in
/// any case. Only those: a hyphenated user (`deploy-bot`) is a user like any other.
fn is_header_word(user: &str) -> bool {
    HEADERS.iter().any(|h| h.eq_ignore_ascii_case(user))
}

/// Digest algorithms, which an image reference writes after an `@` (`nginx:1.25@sha256:…`):
/// never a host.
const DIGESTS: &[&str] =
    &["sha1", "sha224", "sha256", "sha384", "sha512", "md5", "blake2b", "blake3"];

/// Whether `after`, what follows an `@`, is a host followed by a path: what an address is.
///
/// After `//` any host will do. With no scheme at all the host must be a real one, a dotted
/// name with a path (`host.example/x`, `host.example:o/r`) or a name and a port with one
/// (`gitea:3000/x`), and no digest algorithm: `x@y`, `react@18.2.0` and an image's
/// `name:tag@sha256:…` are none. A dotted host may also end the address (`…@git.example.org`
/// at the end of a line) when `may_end`: not after a trailer's or header's word.
fn host_with_path(after: &str, scheme_relative: bool, may_end: bool) -> bool {
    // The host ends at the first character a host name cannot hold: a path, a port, another
    // `@` (what follows it is that one's), a space, or closing punctuation.
    let host_len = after
        .find(|c: char| !(c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '[' | ']')))
        .unwrap_or(after.len());
    let host = &after[..host_len];
    if host.is_empty() || DIGESTS.iter().any(|d| d.eq_ignore_ascii_case(host)) {
        return false;
    }
    let path = &after[host_len..];
    let goes_on = |rest: &str| rest.chars().next().is_some_and(|c| !c.is_whitespace());
    // A dotted host that ends the address (the text, a space, a query, a fragment, closing
    // punctuation): `(user:pw@git.example.org)` is a credential in front of a host as much as
    // one with a path is.
    let ends = path.is_empty()
        || path.starts_with(['?', '#', ')', ',', ';', '\'', '"', '>', '!'])
        || path.starts_with(char::is_whitespace);
    if host.contains('.') && ends && may_end {
        return true;
    }
    if scheme_relative || host.contains('.') {
        return path.starts_with(['/', ':']) && goes_on(&path[1..]);
    }
    // `name:port/path`.
    let Some(port_and_path) = path.strip_prefix(':') else { return false };
    let digits = port_and_path.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0 && port_and_path[digits..].starts_with('/') && goes_on(&port_and_path[digits + 1..])
}

/// Where the token containing a `://` at `at` starts: the character after the nearest left
/// delimiter before `at`, or `floor` (where the text not yet emitted begins).
///
/// Scans backward from `at` and stops at the first delimiter, never past `floor`. Each call
/// covers only text after the previous token, so [`urls_in_text`] visits every character a
/// bounded number of times: linear in the body, however many links it holds. (Scanning forward
/// from the start, as this once did, was quadratic in a comment full of links.)
fn token_start(s: &str, floor: usize, at: usize) -> usize {
    s[floor..at]
        .char_indices()
        .rev()
        .find(|(_, c)| is_left_delim(*c))
        .map_or(floor, |(i, c)| floor + i + c.len_utf8())
}

/// Where that token ends.
fn token_end(s: &str, at: usize) -> usize {
    s[at..].char_indices().find(|(_, c)| is_right_delim(*c)).map_or(s.len(), |(i, _)| at + i)
}

fn is_left_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '(' | '[' | '=')
}

fn is_right_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\'' | '"' | '>' | ')' | ']')
}

/// `scheme://host/<redacted>` for an http(s) URL with a path or query that points somewhere other
/// than `instance`; `None` for anything else (not a URL, the instance's own, nothing to hide).
///
/// Read off the value as [`url()`] leaves it, so the host it keeps is one the masking has already
/// been through: whatever stood in front of the last `@` is masked before the host is looked for.
///
/// The one rule for "a URL elsewhere may carry its credential in its path" (a Slack or Discord
/// webhook, an n8n trigger): request bodies are masked by it, and so is a webhook's delivery URL
/// in human output. `instance` is the instance's `host[:port]`, as [`authority`] reads it.
pub fn foreign_url_path_masked(instance: Option<&str>, value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    if !is_single_url(value) || !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return None;
    }
    let masked = url(value);
    let (lead, authority, rest) = split_authority(&masked)?;
    let host = host_part(authority);
    if host.is_empty() || rest.is_empty() || rest == "/" {
        return None;
    }
    if instance.is_some_and(|i| i.eq_ignore_ascii_case(host)) {
        return None;
    }
    Some(format!("{lead}{authority}/{MASK}"))
}

/// A `scheme://` or `//` value split in front of the first `/`, `?` or `#` after its lead:
/// `(lead, authority, rest)`. For telling a host apart and finding a path in a value the
/// masking has been through (or one the client built), never for deciding what to mask.
fn split_authority(value: &str) -> Option<(&str, &str, &str)> {
    let start = authority_start(value);
    if start == 0 {
        return None;
    }
    let (lead, after) = value.split_at(start);
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    Some((lead, &after[..end], &after[end..]))
}

/// `host[:port]`: an authority after its last `@`.
fn host_part(authority: &str) -> &str {
    authority.rsplit('@').next().unwrap_or(authority)
}

/// The `host[:port]` of a `scheme://` URL, without any userinfo; `None` when it names no host.
pub fn authority(u: &str) -> Option<&str> {
    split_authority(u).map(|(_, authority, _)| host_part(authority)).filter(|h| !h.is_empty())
}

/// [`body_value`] over a body's `(key, value)` fields.
pub fn body_pairs<'a>(
    cx: BodyContext<'_>,
    pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<(String, String)> {
    pairs.into_iter().map(|(k, v)| (k.to_owned(), body_value(cx, k, v))).collect()
}

/// [`body_value`] at every depth of a JSON request body, in place.
///
/// A boolean, a null and an empty string are left alone: `must_change_password: true` is a
/// setting, not a secret, and masking it would hide the one thing the reader wanted to check.
pub fn json_body(cx: BodyContext<'_>, value: &mut serde_json::Value) {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                let key = cx.key(key);
                match item {
                    Value::String(s) => *s = body_value(cx, key, s),
                    // A non-string under a secret key (a number PIN, a nested credential object)
                    // is a secret too; a boolean or null is a setting, not a secret.
                    Value::Number(_) | Value::Array(_) | Value::Object(_)
                        if is_sensitive_name(key) =>
                    {
                        *item = Value::String(MASK.to_owned());
                    }
                    other => json_body(cx, other),
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| json_body(cx, v)),
        Value::String(s) => {
            if let Cow::Owned(scrubbed) = url_or_urls_in(s) {
                *s = scrubbed;
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

pub fn is_sensitive_header(name: &str) -> bool {
    SENSITIVE_HEADERS.iter().any(|h| h.eq_ignore_ascii_case(name))
}

/// The exact names a credential is passed by in a query, for refusing an address that carries
/// one: Gitea's own (`token`, `access_token`), the OAuth2 flow's, and the names other forges and
/// storage servers take a secret by. Narrower than the masking on purpose ([`is_sensitive_query`]
/// masks any name holding a credential word): a refusal stops a command, so it must not fire on
/// a benign name such as `tokenizer`, while masking a benign value costs nothing.
pub const CREDENTIAL_QUERY_NAMES: &[&str] = &[
    "token",
    "access_token",
    "private_token",
    "code",
    "refresh_token",
    "client_secret",
    "code_verifier",
    "auth_token",
    "oauth_token",
    "password",
    "passwd",
    "secret",
    "key",
    "api_key",
    "apikey",
];

/// Whether a query parameter is, by its exact name, a credential: the refusal's rule
/// ([`CREDENTIAL_QUERY_NAMES`]), compared ASCII-case-insensitively. Masking uses the broader
/// [`is_sensitive_query`].
pub fn is_credential_query_name(name: &str) -> bool {
    CREDENTIAL_QUERY_NAMES.iter().any(|q| q.eq_ignore_ascii_case(name))
}

/// Whether a query parameter's value is masked: [`is_sensitive_name`], the rule a body key is
/// masked by, or one of [`SENSITIVE_QUERY_NAMES`].
pub fn is_sensitive_query(name: &str) -> bool {
    is_sensitive_name(name) || SENSITIVE_QUERY_NAMES.iter().any(|q| q.eq_ignore_ascii_case(name))
}

/// Redact a header value if the header is sensitive, or the URLs in one that carries URLs
/// (`Location`, `Link`), otherwise pass it through.
///
/// The auth *scheme* is preserved (`token <redacted>`, `Basic <redacted>`) because it is
/// diagnostically load-bearing and not itself a secret: the single most common auth bug
/// against this API is sending a bare token with no `token ` prefix, and a log line that says
/// `Authorization: <redacted>` cannot tell you whether that happened.
pub fn header_value<'a>(name: &str, value: &'a str) -> Cow<'a, str> {
    // A header whose value is a URL (a redirect's `Location`), or that holds some (`Link`,
    // `Refresh`): the URLs' userinfo and secret query parameters are masked, the rest kept.
    const ONE_URL: &[&str] = &["location", "content-location", "referer", "origin"];
    const URLS: &[&str] = &["link", "refresh"];
    if ONE_URL.iter().any(|h| h.eq_ignore_ascii_case(name)) {
        return url(value);
    }
    if URLS.iter().any(|h| h.eq_ignore_ascii_case(name)) {
        return urls_in_text(value);
    }
    if !is_sensitive_header(name) {
        return Cow::Borrowed(value);
    }
    // An HTTP signature has no scheme word: its first space falls inside the parameters.
    if name.eq_ignore_ascii_case("signature") {
        return Cow::Borrowed(MASK);
    }
    // A cookie has no scheme word either: its value runs from the `=` after its name. Each
    // cookie's name is kept, and a `Set-Cookie`'s attributes after the first `;`, which say
    // where and how long it applies and are no secret.
    if name.eq_ignore_ascii_case("set-cookie") {
        let (cookie, attrs) = value.split_once(';').map_or((value, None), |(c, a)| (c, Some(a)));
        let masked = cookie_masked(cookie);
        return Cow::Owned(attrs.map_or_else(|| masked.clone(), |a| format!("{masked};{a}")));
    }
    if name.eq_ignore_ascii_case("cookie") {
        return Cow::Owned(value.split(';').map(cookie_masked).collect::<Vec<_>>().join(";"));
    }
    match value.split_once(' ') {
        Some((scheme, _)) if !scheme.is_empty() => Cow::Owned(format!("{scheme} {MASK}")),
        _ => Cow::Borrowed(MASK),
    }
}

/// One `name=value` cookie with its value masked, the space in front of it kept; a cookie with
/// no `=` is masked whole.
fn cookie_masked(cookie: &str) -> String {
    let lead = &cookie[..cookie.len() - cookie.trim_start().len()];
    match cookie.trim_start().split_once('=') {
        Some((name, _)) => format!("{lead}{name}={MASK}"),
        None => format!("{lead}{MASK}"),
    }
}

/// Redact an iterator of headers, preserving order.
pub fn headers<'a, I>(hs: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    hs.into_iter().map(|(n, v)| (n.to_owned(), header_value(n, v).into_owned())).collect()
}

/// Redact a `http::HeaderMap`, preserving order and repeated headers.
///
/// Values that are not valid UTF-8 render as `<non-utf8>` rather than being lossily decoded:
/// a lossy decode of a binary value could in principle expose bytes we meant to hide. A value
/// marked sensitive where it was made (`HeaderValue::set_sensitive`, as every configured header
/// is) is masked whatever its name.
pub fn header_map(map: &http::HeaderMap) -> Vec<(String, String)> {
    map.iter()
        .map(|(n, v)| {
            let name = n.as_str();
            let value = if v.is_sensitive() && !is_sensitive_header(name) {
                Cow::Borrowed(MASK)
            } else {
                v.to_str().map_or(Cow::Borrowed("<non-utf8>"), |s| header_value(name, s))
            };
            (name.to_owned(), value.into_owned())
        })
        .collect()
}

/// Redact a URL, or any value that may be one: its userinfo and every sensitive query parameter,
/// by the two rules of the [module docs](self), which read nothing of the value's structure.
///
/// Done on the string rather than through a URL type, because this must also work on malformed
/// input: an error message printing the URL that failed to parse is exactly the case where a
/// leak would happen. A value without a scheme is masked too (`/repos/o/r?token=…`,
/// `user:pass@host/owner/name`); free text belongs to [`urls_in_text`].
pub fn url(u: &str) -> Cow<'_, str> {
    let mut spans = secret_query_spans(u);
    if let Some(span) = userinfo_span(u)
        && !is_ssh_login(u, &span)
    {
        spans.push(span);
    }
    spans.extend(encoded_userinfo_spans(u));
    masked(u, spans)
}

/// The userinfo of every URL written percent-encoded in `value`, as it is when a name that is a
/// URL is one segment of a request's path (`/repos/o/https%3A%2F%2Fme%3Apw%40h%2Fr`) or the
/// value of a query parameter.
///
/// Each is read decoded, by rule 2 like any other, within the stretch up to the next `/`, `?` or
/// `#` that is not encoded (and in a query the next `&`). A URL whose own `/` were left as they
/// are is split at them, so the stretch after an encoded `%3A//` is that URL's authority.
fn encoded_userinfo_spans(value: &str) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    if !value.contains('%') {
        return spans;
    }
    let query = value.find('?').unwrap_or(value.len());
    let mut start = 0;
    let mut at = 0;
    // An `&` ends a stretch only in the query: in a path it is the path's own character.
    let ends = |c: char| {
        let here = at;
        at += c.len_utf8();
        matches!(c, '/' | '?' | '#') || (c == '&' && here > query)
    };
    for part in value.split_inclusive(ends) {
        let end = start + part.len();
        let opened = value[..start].strip_suffix("//").is_some_and(|before| {
            before.as_bytes().last_chunk::<3>().is_some_and(|b| b.eq_ignore_ascii_case(b"%3A"))
        });
        let stretch = part.trim_end_matches(['/', '?', '&', '#']);
        let (text, from) = decoded(stretch);
        let authority = if opened { Some(0) } else { text.find("://").map(|i| i + 3) };
        // The authority ends at its first decoded `/`, `?` or `#`: an `@` past it is the path's
        // (`https%3A%2F%2Fexample.com%2F%40scope`).
        if let Some(a) = authority
            && let Some(end) = Some(text[a..].find(['/', '?', '#']).map_or(text.len(), |i| a + i))
            && let Some(at) = text[a..end].rfind('@').map(|i| a + i)
            && at > a
            && let (Some(first), Some(last)) = (from.get(a), from.get(at))
        {
            spans.push(start + first..start + last);
        }
        start = end;
    }
    spans
}

/// `s` percent-decoded, and where in `s` each byte of that came from. Only ASCII is decoded;
/// anything else stays one byte, so the text stays UTF-8 whatever is encoded in it.
fn decoded(s: &str) -> (String, Vec<usize>) {
    let bytes = s.as_bytes();
    let (mut out, mut from) = (Vec::with_capacity(s.len()), Vec::with_capacity(s.len()));
    let mut i = 0;
    while i < bytes.len() {
        let hex = |at: usize| bytes.get(at).and_then(|b| char::from(*b).to_digit(16));
        let (byte, len) = match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(hi), Some(lo)) => {
                let byte = u8::try_from(hi * 16 + lo).unwrap_or(b'x');
                (if byte.is_ascii() { byte } else { b'x' }, 3)
            }
            (byte, ..) => (byte, 1),
        };
        out.push(byte);
        from.push(i);
        i += len;
    }
    (String::from_utf8_lossy(&out).into_owned(), from)
}

/// `u` with each of `spans` replaced by [`MASK`], spans that overlap or abut written as one.
fn masked(u: &str, mut spans: Vec<Range<usize>>) -> Cow<'_, str> {
    if spans.is_empty() {
        return Cow::Borrowed(u);
    }
    spans.sort_by_key(|r| r.start);
    let mut out = String::with_capacity(u.len());
    // The end of the mask written last; a span that overlaps or abuts it extends it.
    let mut masked_to: Option<usize> = None;
    for span in spans {
        match masked_to {
            Some(end) if span.start <= end => masked_to = Some(end.max(span.end)),
            _ => {
                out.push_str(&u[masked_to.unwrap_or(0)..span.start]);
                out.push_str(MASK);
                masked_to = Some(span.end);
            }
        }
    }
    out.push_str(&u[masked_to.unwrap_or(0)..]);
    Cow::Owned(out)
}

/// A value someone typed that may be a URL, for keeping in a message, an error or a refusal:
/// [`url()`] over the value inside any whitespace around it, which is kept as typed.
///
/// Called where a typed value is stored, so the credentials never sit in the type at all and
/// every message that quotes it, now or later, quotes it masked.
pub fn typed(value: &str) -> String {
    let core = value.trim();
    let start = value.len() - value.trim_start().len();
    let (lead, trail) = (&value[..start], &value[start + core.len()..]);
    format!("{lead}{}{trail}", url(core))
}

/// A URL with every secret left out rather than masked, for a command meant to be pasted: no
/// userinfo, and no query or fragment pair the masking would mask ([`is_sensitive_query`]). The
/// rule for every pasteable output but one: a hint, a follow-up command, a completion. A hint
/// that printed [`MASK`] into a command would hand the reader one that cannot run.
///
/// The userinfo is left out only when [`TypedUrl`](crate::types::TypedUrl) reads the value as
/// having one, so a command never names another host than the value did: the `@` of
/// `https://h/o/r/src/branch/a@b` is in a path, and the value keeps its host `h`. A value
/// `TypedUrl` refuses is [`url()`]'s, masks and all: no reading of it can say which host it names.
pub fn without_sensitive_params(u: &str) -> String {
    without_params(u, is_sensitive_query)
}

/// [`without_sensitive_params`], leaving out only the pairs named for a credential
/// ([`is_credential_query_name`]), the narrow rule an import address is refused by: for printing
/// an address gea accepted (`CloneUrl`), which then prints whole. Nothing else pasteable uses it.
pub fn without_credential_params(u: &str) -> String {
    without_params(u, is_credential_query_name)
}

/// The two printers above: no userinfo, and no query or fragment pair whose name `drops`.
fn without_params(u: &str, drops: fn(&str) -> bool) -> String {
    let u = u.trim();
    let Ok(typed) = crate::types::TypedUrl::parse(u) else {
        return url(u).into_owned();
    };
    let (lead, mut after) = u.split_at(authority_start(u));
    if typed.has_credentials() {
        let authority = &after[..after.find(['/', '?', '#']).unwrap_or(after.len())];
        if let Some(at) = authority.rfind('@') {
            after = &after[at + 1..];
        }
    }
    // What is left of the value has been read, and an `@` in it is no userinfo. Its query and
    // fragment lose the pairs that name a credential, and keep every other pair as typed.
    let mut out = lead.to_owned();
    let Some(cut) = after.find(['?', '#']) else {
        out.push_str(after);
        return out;
    };
    out.push_str(&after[..cut]);
    let rest = &after[cut..];
    let (query, fragment) = match rest.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (rest, None),
    };
    let query = without_pairs(query.strip_prefix('?').unwrap_or(query), drops);
    if !query.is_empty() {
        out.push('?');
        out.push_str(&query);
    }
    if let Some(fragment) = fragment.map(|f| without_pairs(f, drops)).filter(|f| !f.is_empty()) {
        out.push('#');
        out.push_str(&fragment);
    }
    out
}

/// A query or a fragment without the `name=value` pairs whose name `drops` reads as a secret,
/// every other piece, a bare word with no `=` included, kept as typed. Pairs are split on `&` and on any further `?`, as the masking splits them; a
/// dropped pair's value runs to the next `&`, as a server reads it, so `token=Ab12?Cd34` goes
/// whole.
fn without_pairs(pairs: &str, drops: fn(&str) -> bool) -> String {
    let mut kept = Vec::new();
    for piece in pairs.split('&') {
        let mut subs = Vec::new();
        for sub in piece.split('?') {
            // Only a `name=value` pair carries a value to leave out; a bare word (`#token`,
            // `?key`) is kept as typed.
            if sub.split_once('=').is_some_and(|(name, _)| drops(&percent_decoded(name))) {
                break;
            }
            subs.push(sub);
        }
        if !subs.is_empty() && !(subs.len() == 1 && subs[0].is_empty()) {
            kept.push(subs.join("?"));
        }
    }
    kept.join("&")
}

/// What the masking reads as `value`'s userinfo, `@` excluded: from the start of its authority to
/// its last `@` ([module docs](self), rule 2). `None` when the value holds no `@` after that
/// start. For deciding whether a value carries a password; it is all [`url()`] masks.
pub fn userinfo(value: &str) -> Option<&str> {
    userinfo_span(value).map(|r| &value[r])
}

/// Where a value's authority starts: after a `scheme://`, after a leading `//`, or at the start.
fn authority_start(value: &str) -> usize {
    match value.split_once("://") {
        Some((scheme, _)) if is_scheme(scheme) => scheme.len() + 3,
        _ if value.starts_with("//") => 2,
        _ => 0,
    }
}

/// RFC 3986's `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`.
pub fn is_scheme(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Rule 2: from the authority's start to the last `@`. `None` when nothing stands there.
fn userinfo_span(value: &str) -> Option<Range<usize>> {
    let start = authority_start(value);
    let at = value.rfind('@')?;
    (at > start).then_some(start..at)
}

/// Rule 1: the value of each sensitive parameter, from the first `?` or `#` on.
///
/// A pair starts after any `?`, `&` or `#`, so `?a=1?token=x` still masks `x`. A sensitive value
/// ends only at `&`, `#` or the end: a server reads a `?` inside a value as part of it, so
/// `token=Ab12?Cd34` masks `Ab12?Cd34` whole.
fn secret_query_spans(value: &str) -> Vec<Range<usize>> {
    let Some(q) = value.find(['?', '#']) else { return Vec::new() };
    let mut spans = Vec::new();
    let mut piece = q + 1;
    // Where the last sensitive value found ends, at the next `&` or `#`. Looked for again only
    // once passed: in a long list of URLs with neither, that is the end of the text, and
    // looking for it once per value made masking the list quadratic.
    let mut value_end = 0;
    let ends = value[piece..]
        .char_indices()
        .filter(|(_, c)| matches!(c, '&' | '#' | '?'))
        .map(|(i, _)| q + 1 + i)
        .chain(std::iter::once(value.len()));
    for end in ends {
        if let Some((name, v)) = value[piece..end].split_once('=')
            && !v.is_empty()
            && is_sensitive_query(&percent_decoded(name))
        {
            let start = piece + name.len() + 1;
            if value_end < start {
                value_end = value[start..].find(['&', '#']).map_or(value.len(), |i| start + i);
            }
            spans.push(start..value_end);
        }
        piece = end + 1;
    }
    spans
}

/// `%XX` decoded, as a server decodes a parameter's name before it looks it up. Bytes that do not
/// decode to UTF-8 come out replaced, which no sensitive name contains.
pub fn percent_decoded(s: &str) -> Cow<'_, str> {
    if !s.contains('%') {
        return Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
        match (bytes[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// Whether the userinfo `span` of `value` is an ssh login name, left alone: under an ssh scheme,
/// the user part is a login (`git`) and never a credential, and hiding it would make a remote
/// unrecognisable. Only a plain name is one; anything a password could hold is masked.
fn is_ssh_login(value: &str, span: &Range<usize>) -> bool {
    let lower = value[..span.start].to_ascii_lowercase();
    let ssh = ["ssh://", "git+ssh://", "ssh+git://"].contains(&lower.as_str());
    ssh && !value[span.clone()].contains([':', '@', '/', '?', '#'])
}

/// Last-resort scrub of free text that may embed a known secret.
///
/// Used for messages that came from somewhere we do not control (a transport error string can
/// quote the URL it was given). Pass the secrets we hold; each is replaced wherever it
/// appears. Empty and very short secrets are ignored, because replacing every occurrence of a
/// 3-character string would mangle the message without protecting anything.
pub fn text<'a>(s: &'a str, secrets: &[&str]) -> Cow<'a, str> {
    let mut out: Cow<'a, str> = Cow::Borrowed(s);
    for secret in secrets.iter().filter(|s| s.len() >= 8) {
        if out.contains(secret) {
            out = Cow::Owned(out.replace(secret, MASK));
        }
    }
    // A URL inside the message may still carry `?token=` or a password, each found on its own.
    match urls_in_text(&out) {
        Cow::Borrowed(_) => out,
        Cow::Owned(scrubbed) => Cow::Owned(scrubbed),
    }
}

/// `s` with every string masked that JSON in it holds under a secret's key, for an error that
/// quotes an answer it could not read: Gitea answers with secrets too, such as a runner
/// registration `token` or a new access token's `sha1`.
///
/// Read as text rather than parsed, since what is quoted is often not whole: the value of a body
/// that was cut short is masked up to where it ends.
pub fn secrets_in_json_text(s: &str) -> Cow<'_, str> {
    let mut spans = Vec::new();
    // One frame a nesting level: the key its next value is under, and whether it is a list,
    // whose items are all under the key the list is (`"tokens": ["…", {…}, "…"]`).
    // The first is the text around any braces (a fragment of a body), and is never closed.
    let mut frames: Vec<(&str, bool)> = vec![("", false)];
    let mut at = 0;
    while let Some(open) = s[at..].find('"').map(|i| at + i) {
        for b in s[at..open].bytes() {
            match b {
                b'[' => {
                    let key = frames.last().map_or("", |f| f.0);
                    frames.push((key, true));
                }
                b'{' => frames.push(("", false)),
                b'}' | b']' => {
                    if frames.len() > 1 {
                        frames.pop();
                    }
                    // The value the closed one was is done: an object's next key is to come.
                    if let Some(top) = frames.last_mut().filter(|f| !f.1) {
                        top.0 = "";
                    }
                }
                b',' => {
                    if let Some(top) = frames.last_mut().filter(|f| !f.1) {
                        top.0 = "";
                    }
                }
                _ => {}
            }
        }
        let start = open + 1;
        let end = json_string_end(s, start);
        let text = &s[start..end];
        at = (end + 1).min(s.len());
        let key = frames.last().map_or("", |f| f.0);
        if s[at..].trim_start().starts_with(':') {
            if let Some(top) = frames.last_mut() {
                top.0 = text;
            }
        } else if !text.is_empty() && (key.eq_ignore_ascii_case("sha1") || is_sensitive_name(key)) {
            spans.push(start..end);
        }
    }
    masked(s, spans)
}

/// Where the JSON string that starts at `start` ends: its closing quote, or the end of `s`.
fn json_string_end(s: &str, start: usize) -> usize {
    let mut escaped = false;
    let end = s[start..].bytes().position(|b| {
        let closes = b == b'"' && !escaped;
        escaped = b == b'\\' && !escaped;
        closes
    });
    end.map_or(s.len(), |i| start + i)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: the token of a runner just registered printed in the error about its
    /// answer, which is what gets pasted into an issue.
    #[test]
    fn a_quoted_answer_loses_the_secrets_in_it() {
        for (body, want) in [
            (r#"{"id":"x","token":"abc"}"#, r#"{"id":"x","token":"<redacted>"}"#),
            (r#"{"token" : "a\"b", "name":"n"}"#, r#"{"token" : "<redacted>", "name":"n"}"#),
            (r#"[{"sha1":"abc","sha":"def"}]"#, r#"[{"sha1":"<redacted>","sha":"def"}]"#),
            (
                r#"{"tokens":["a","b"],"n":"c"}"#,
                r#"{"tokens":["<redacted>","<redacted>"],"n":"c"}"#,
            ),
            // Cut short in the middle of it.
            (r#"{"token":"abc"#, r#"{"token":"<redacted>"#),
            // Bug this prevents: a secret in a list after an object in it printed, as the
            // object's end forgot the list's key.
            (
                r#"{"tokens":["a",{"id":1},"SECRET"],"n":"c"}"#,
                r#"{"tokens":["<redacted>",{"id":1},"<redacted>"],"n":"c"}"#,
            ),
            (r#"{"a":{"token":"t"},"b":"x"}"#, r#"{"a":{"token":"<redacted>"},"b":"x"}"#),
            // Bug this prevents: a key and its value quoted outside any braces (a fragment of a
            // body, or text around it) left unmasked once the masking kept a frame per level.
            (r#""token":"abc", "n":"x""#, r#""token":"<redacted>", "n":"x""#),
            (r#"cut: "sha1": "abc"#, r#"cut: "sha1": "<redacted>"#),
            (
                r#"{"token":["x",["y"]],"z":"q"}"#,
                r#"{"token":["<redacted>",["<redacted>"]],"z":"q"}"#,
            ),
            (r#"{"token":null,"name":"n","code":404}"#, r#"{"token":null,"name":"n","code":404}"#),
            (r#"{"message":"token is \"expired\""}"#, r#"{"message":"token is \"expired\""}"#),
            ("say \"token\" or \"x\"", "say \"token\" or \"x\""),
            (
                "{\"token\":\"\u{e9}\u{e9}\", \"é\":\"\u{e9}",
                "{\"token\":\"<redacted>\", \"é\":\"\u{e9}",
            ),
            ("\"", "\""),
            ("\"a\\", "\"a\\"),
        ] {
            assert_eq!(secrets_in_json_text(body), want, "{body}");
        }
    }

    /// Every shape a password has been printed in part from: one with a `?`, an `@`, a `/`, a `#`
    /// or a `:` in it, a token with a `/` in it, a `/`-split secret, and a schemeless one in front
    /// of `owner/name`. Each with the fragments of it that must never be printed.
    const LEAKY: &[(&str, &[&str])] = &[
        ("https://u:S3cr?tZq9@h/o/r", &["S3cr", "tZq9"]),
        ("https://u:Pq8x@ssW0rdQ@h/o/r", &["Pq8x", "ssW0rdQ"]),
        ("https://u:Ab7k/Cd9Xy@h/o/r", &["Ab7k", "Cd9Xy"]),
        ("https://u:Hj4m#Kp2Wz@h/o/r", &["Hj4m", "Kp2Wz"]),
        ("https://u:Kx3v:Lm8Ty@h/o/r", &["Kx3v", "Lm8Ty"]),
        ("https://u:Pw3d@Qs5x/Ry7z@h/o", &["Pw3d", "Qs5x", "Ry7z"]),
        ("https://Tk9Qm2/Xv7Lp@h/o/r", &["Tk9Qm2", "Xv7Lp"]),
        ("https://Ab3q/Cd4w/Ef5z@h", &["Ab3q", "Cd4w", "Ef5z"]),
        ("//u:S3cr?tZq9@h/o/r", &["S3cr", "tZq9"]),
        ("//Tk9Qm2/Xv7Lp@h/o/r", &["Tk9Qm2", "Xv7Lp"]),
        ("u:S3cr?tZq9@h/o/r", &["S3cr", "tZq9"]),
        ("u:Hj4m#Kp2Wz@h/o/r", &["Hj4m", "Kp2Wz"]),
        ("u:Pw3d@Qs5x/Ry7z@h", &["Pw3d", "Qs5x", "Ry7z"]),
        ("Tk9Qm2/Xv7Lp@h/o/r", &["Tk9Qm2", "Xv7Lp"]),
        ("Ab3q/Cd4w/Ef5z@h", &["Ab3q", "Cd4w", "Ef5z"]),
        ("u:Pw7Rk3@o/r", &["Pw7Rk3"]),
        ("https://h/x?token=a@Qz8Vt4", &["Qz8Vt4"]),
        ("https://h/x?token=Ab12?Cd34", &["Ab12", "Cd34"]),
        ("o/r?token=Ab12?Cd34", &["Ab12", "Cd34"]),
    ];

    /// Bug this prevents: a password printed in part because the masking first worked out where
    /// the userinfo ends, and a parser read it as ending somewhere else. The userinfo rule reads
    /// nothing: from the authority's start to the last `@`, so it covers every one of these
    /// passwords, however a parser would split it.
    #[test]
    fn the_userinfo_rule_covers_every_password() {
        for (value, fragments) in LEAKY {
            let span = userinfo_span(value);
            let covered = span.clone().map_or("", |r| &value[r]);
            let query: Vec<&str> =
                secret_query_spans(value).into_iter().map(|r| &value[r]).collect();
            for fragment in *fragments {
                assert!(
                    covered.contains(fragment) || query.iter().any(|q| q.contains(fragment)),
                    "{value}: {fragment} outside {span:?} and {query:?}"
                );
            }
        }
    }

    /// Bug this prevents: a token in a query printed by `gea api … --dry-run`, because the query
    /// was masked only behind a `scheme://`. Every sensitive parameter's value is masked, whatever
    /// the case of its name, wherever in the query it sits, with or without a scheme, and in a
    /// fragment too (an implicit grant's `#access_token=`); the rest is kept.
    #[test]
    fn the_query_rule_masks_every_sensitive_value_and_keeps_the_rest() {
        for (value, kept) in [
            ("https://h/x?token=Qz8Vt4", "https://h/x?token=<redacted>"),
            (
                "https://h/x?page=1&access_token=Qz8Vt4",
                "https://h/x?page=1&access_token=<redacted>",
            ),
            ("/repos/o/r/x?private_token=Qz8Vt4", "/repos/o/r/x?private_token=<redacted>"),
            ("repos/o/r?ToKeN=Qz8Vt4#frag", "repos/o/r?ToKeN=<redacted>#frag"),
            (
                "https://h/x?Access_Token=Qz8Vt4&page=2#f",
                "https://h/x?Access_Token=<redacted>&page=2#f",
            ),
            (
                "https://h/x#access_token=Qz8Vt4&state=s",
                "https://h/x#access_token=<redacted>&state=s",
            ),
            ("https://h/x?%74oken=Qz8Vt4", "https://h/x?%74oken=<redacted>"),
            ("https://h/x?a=1?token=Qz8Vt4", "https://h/x?a=1?token=<redacted>"),
            ("?a=1?token=Qz8Vt4", "?a=1?token=<redacted>"),
            ("https://h/x?token=Qz8Vt4?Cd34", "https://h/x?token=<redacted>"),
            ("https://h/x?token=Qz8Vt4?Cd34&page=2", "https://h/x?token=<redacted>&page=2"),
            ("https://h/x?token=Ab12?Qz8Vt4#f", "https://h/x?token=<redacted>#f"),
            ("https://h/x?token=", "https://h/x?token="),
            ("https://h/x?page=2", "https://h/x?page=2"),
        ] {
            assert_eq!(url(value), kept, "{value}");
            assert_eq!(typed(value), kept, "{value}");
            assert!(!without_sensitive_params(value).contains("Qz8Vt4"), "{value}");
        }
    }

    /// Bug this prevents: `gea api -X POST x --input b.json -f new_password=… --dry-run` printing
    /// the field in clear, because a query name was masked only when it was one of a short exact
    /// list while the same name in a body was masked by the word rule. One predicate decides both,
    /// so a name is masked in a query whenever it would be in a body, and the query's own
    /// OAuth names (`code`, `key`) stay masked.
    #[test]
    fn a_query_name_is_masked_whenever_a_body_key_would_be() {
        for name in [
            "new_password",
            "old_password",
            "retype",
            "passcode",
            "otp",
            "totp_code",
            "user_token",
            "bind_password",
            "oauth2_secret",
            "recovery_code",
            "authorization_header",
            "code",
            "key",
            "token",
            "Access_Token",
        ] {
            assert!(is_sensitive_query(name), "{name}");
            let value = format!("https://h/x?page=1&{name}=Qz8Vt4");
            assert!(!url(&value).contains("Qz8Vt4"), "{name}: {}", url(&value));
        }
        for name in ["page", "limit", "type", "state", "sort", "q", "footprint", "keyword"] {
            assert!(!is_sensitive_query(name), "{name}");
        }
        // Every name the body rule masks, the query rule masks.
        for word in SENSITIVE_WORDS.iter().chain(SENSITIVE_SEGMENTS) {
            assert!(is_sensitive_name(word) && is_sensitive_query(word), "{word}");
        }
    }

    /// Bug this prevents: a command built for a URL with an `@` in its path aimed at another
    /// host: `https://h/o/r/src/branch/a@b` lost what the masking took for a userinfo and came
    /// out `https://b`. Only credentials the URL is read as having are left out; a URL with
    /// none is kept as it is, apart from a sensitive query parameter.
    #[test]
    fn leaving_out_credentials_never_changes_the_host() {
        for (value, kept) in [
            ("https://h/o/r/src/branch/a@b", "https://h/o/r/src/branch/a@b"),
            ("https://h/o/r/src/branch/a@b?token=Qz8Vt4&x=1", "https://h/o/r/src/branch/a@b?x=1"),
            ("https://h/o/r/pulls/1#a@b", "https://h/o/r/pulls/1#a@b"),
            ("https://u:P@ssW0rdQ@h/o/r/pulls/1", "https://h/o/r/pulls/1"),
            ("//TOKEN@h:3000/o/r", "//h:3000/o/r"),
            ("u:p@h/o/r?token=Qz8Vt4", "h/o/r"),
            ("https://h/o/r?a=1?token=Qz8Vt4#f", "https://h/o/r?a=1#f"),
            ("https://h/o/r?next=a@b&token=Qz8Vt4", "https://h/o/r?next=a@b"),
        ] {
            assert_eq!(without_sensitive_params(value), kept, "{value}");
        }
        // Read as no URL at all, a value keeps its masks rather than lose a host.
        assert_eq!(without_sensitive_params("https://u:S3cr?tZq9@h/o"), "https://<redacted>@h/o");
    }

    /// Bug this prevents: an accepted address printed short of a parameter that merely sounds like
    /// a secret (`?tokenizer=`). The pasteable form leaves out exactly the pairs an address is
    /// refused for carrying ([`is_credential_query_name`]) and prints the rest whole; masking,
    /// for display, stays broad.
    #[test]
    fn leaving_out_credentials_drops_only_credential_parameters() {
        assert_eq!(
            without_credential_params("https://h/o/r?tokenizer=x&token=Qz8Vt4&page=2"),
            "https://h/o/r?tokenizer=x&page=2"
        );
        assert_eq!(url("https://h/o/r?tokenizer=x"), "https://h/o/r?tokenizer=<redacted>");
    }

    /// Bug this prevents: a pasteable command printing a secret under a name that is not an exact
    /// credential name (`?new_password=`), because every pasteable output shared the narrow rule
    /// meant for an accepted import address. Two printers, by the rule each applies: an accepted
    /// address prints whole but for credential names; everything else pasteable leaves out
    /// every pair the masking would mask.
    #[test]
    fn each_pasteable_printer_applies_its_own_rule() {
        let u = "https://u:p@h/o/r?new_password=Qz8np&tokenizer=t&token=Qz8tk&page=2";
        assert_eq!(without_sensitive_params(u), "https://h/o/r?page=2");
        assert_eq!(
            without_credential_params(u),
            "https://h/o/r?new_password=Qz8np&tokenizer=t&page=2"
        );
        let ci = crate::error::render::ci_command(
            "status",
            Some("https://h/o/r/pulls/1?new_password=Qz8np"),
            None,
            None,
        )
        .to_string();
        assert!(!ci.contains("Qz8np"), "{ci}");
    }

    /// Bug this prevents: a query piece or a fragment with no `=` left out because its bare word
    /// reads as a secret's name (`#token`, `?key`): there is no value to leave out. Only
    /// `name=value` pairs are dropped.
    #[test]
    fn a_piece_with_no_value_is_kept() {
        assert_eq!(without_sensitive_params("https://h/o/r#token"), "https://h/o/r#token");
        assert_eq!(
            without_sensitive_params("https://h/o/r?key&page=2"),
            "https://h/o/r?key&page=2"
        );
        assert_eq!(
            without_credential_params("https://h/o/r?token#secret"),
            "https://h/o/r?token#secret"
        );
        assert_eq!(without_sensitive_params("https://h/o/r?token=x#key=y"), "https://h/o/r");
    }

    /// Every masker, every shape: no fragment of any password survives.
    #[test]
    fn no_masker_prints_a_fragment_of_any_shape() {
        for (value, fragments) in LEAKY {
            let mut said =
                vec![url(value).into_owned(), typed(value), typed(&format!(" {value}\n"))];
            // A command is built for a value read as a host and a path, and names that host: a
            // value `TypedUrl` reads with no userinfo comes back as it is (see
            // `leaving_out_credentials_never_changes_the_host`). Every other one loses them.
            //
            // The exemption is deliberate, and it is why `https://Ab3q/Cd4w/Ef5z@h` comes back
            // whole from `without_sensitive_params` alone: the standard reads it as host `ab3q` with
            // path `/Cd4w/Ef5z@h`, so stripping a "userinfo" there would aim the command at a
            // different host than the one the command used. It cannot leak in practice: every
            // argument that takes a host refuses an `@` after the authority before any parse, so
            // such a value reaches a hint only after the command accepted `ab3q` as its host; and
            // every other masker (`url`, `typed`, `text`, `urls_in_text`, `body_value`,
            // `json_body`) still hides it, as this loop checks.
            let bare = crate::types::TypedUrl::parse(value).is_ok_and(|t| !t.has_credentials());
            if !bare {
                said.push(without_sensitive_params(value));
            }
            if value.contains("://") {
                said.push(text(value, &[]).into_owned());
                said.push(urls_in_text(&format!("see {value} now")).into_owned());
                said.push(body_value(BodyContext::default(), "clone_addr", value));
                said.push(body_value(BodyContext::default(), "target_url", value));
                let mut json = serde_json::json!({ "url": value, "body": format!("({value})") });
                json_body(BodyContext::for_request("https://h/api/v1/x"), &mut json);
                said.push(json.to_string());
            }
            for out in said {
                for fragment in *fragments {
                    assert!(!out.contains(fragment), "{value:?} kept {fragment:?}: {out}");
                }
            }
        }
    }

    /// The price of a rule that reads nothing: an `@` in a path or a query is masked as if it
    /// ended a userinfo, since `https://h/o/r@x` cannot be told from a password `h/o/r` on host
    /// `x`. Masking more is safe; a URL the client builds itself percent-encodes the `@` in a
    /// query, so it is a value someone typed that loses its middle.
    #[test]
    fn an_at_in_a_path_or_a_query_is_masked_as_userinfo() {
        assert_eq!(
            url("https://h/o/r/contents/mail@example.txt"),
            "https://<redacted>@example.txt"
        );
        assert_eq!(url("https://h/o/r?next=a@b"), "https://<redacted>@b");
        assert_eq!(typed("feature/a@b"), "<redacted>@b");
        assert_eq!(url("https://h/o/r?q=a%40b"), "https://h/o/r?q=a%40b");
    }

    /// Bug this prevents: a typed URL's credentials kept in an error, a refusal or a selector,
    /// in every shape a value is typed in, a scheme-relative or schemeless one included.
    #[test]
    fn a_typed_value_loses_its_credentials_in_every_shape() {
        for (value, kept) in [
            ("https://user:pass@h/o/r/pulls/1", "https://<redacted>@h/o/r/pulls/1"),
            ("//user:pass@h/o/r/pulls/1", "//<redacted>@h/o/r/pulls/1"),
            ("user:pass@h/o/r", "<redacted>@h/o/r"),
            ("TOKEN@h/o/r", "<redacted>@h/o/r"),
            ("https://h/o/r/pulls/1?token=pass", "https://h/o/r/pulls/1?token=<redacted>"),
            ("o/r", "o/r"),
            // An `@` in a value without a scheme is masked as a userinfo's end, a branch's included.
            ("feature/a@b", "<redacted>@b"),
            ("42", "42"),
        ] {
            assert_eq!(typed(value), kept, "{value}");
        }
    }

    /// Bug this prevents: a password with a `?`, an `@`, a `:`, a `#` or a `/` in it printed in
    /// part, because the masking read the userinfo as ending at its first `@`, or took the `?`
    /// for the start of the query, while the parsers read it as ending at the last `@`. Every
    /// shape of URL, every redactor: no fragment of the password survives.
    #[test]
    fn no_fragment_of_a_password_survives_any_redactor() {
        for (password, fragments) in [
            ("S3cr?tZq9", &["S3cr", "tZq9"][..]),
            ("Pq8x@ssW0rdQ", &["Pq8x", "ssW0rdQ"]),
            ("Ab7k/Cd9Xy", &["Ab7k", "Cd9Xy"]),
            ("Hj4m#Kp2Wz", &["Hj4m", "Kp2Wz"]),
            ("Kx3v:Lm8Ty", &["Kx3v", "Lm8Ty"]),
        ] {
            for shape in [
                "https://u:{}@h/o/r/pulls/1",
                "https://u:{}@h:3000",
                "https://u:{}@h?x=1",
                "https://u:{}@",
                "//u:{}@h/o/r",
                "u:{}@h/o/r",
                "u:{}@:99999",
                " https://u:{}@h/o/r ",
            ] {
                let value = shape.replace("{}", password);
                let mut said = vec![typed(&value)];
                // Free text is scrubbed of what reads as a URL in it: `scheme://…`.
                if value.trim().contains("://") {
                    said.push(text(&value, &[]).into_owned());
                    said.push(url(value.trim()).into_owned());
                    said.push(urls_in_text(&format!("see {value} now")).into_owned());
                    said.push(body_value(BodyContext::default(), "clone_addr", value.trim()));
                }
                for out in said {
                    for fragment in fragments {
                        assert!(!out.contains(fragment), "{value:?} kept {fragment:?}: {out}");
                    }
                }
            }
        }
    }

    /// Bug this prevents: a space or a newline in front of a scheme-relative or a bare
    /// `user:pass@host/…` value (a paste, a quoted shell word) hiding its credentials from the
    /// masking, because the authority was read from the first character on. The whitespace is
    /// kept as typed; only what it surrounds is read.
    #[test]
    fn whitespace_around_a_typed_value_does_not_defeat_the_masking() {
        for (value, kept) in [
            (" //user:pass@h/o/r/pulls/1", " //<redacted>@h/o/r/pulls/1"),
            ("\t user:pass@h/o/r\n", "\t <redacted>@h/o/r\n"),
            ("  https://user:pass@h/o/r  ", "  https://<redacted>@h/o/r  "),
            (" o/r ", " o/r "),
        ] {
            assert_eq!(typed(value), kept, "{value:?}");
        }
    }

    /// Bug this prevents: a URL given as a name and so percent-encoded in a request's path or
    /// query printed with its password: `--debug`, the request line and a connection failure's
    /// cause all quote the path.
    #[test]
    fn a_url_percent_encoded_in_a_path_or_query_loses_its_userinfo() {
        for (value, want) in [
            (
                "/api/v1/repos/o/https%3A%2F%2Fme%3As3cret%40h.test%2Fr",
                "/api/v1/repos/o/https%3A%2F%2F<redacted>%40h.test%2Fr",
            ),
            (
                "/repos/o/https%3A//me%3As3cret%40h.test/r",
                "/repos/o/https%3A//<redacted>%40h.test/r",
            ),
            (
                "/x?next=https%3A%2F%2Fme%3As3cret%40h&y=1",
                "/x?next=https%3A%2F%2F<redacted>%40h&y=1",
            ),
            ("/repos/o/a%2Fb%40c", "/repos/o/a%2Fb%40c"),
            // An `@` in the encoded URL's path is no userinfo.
            ("/x/https%3A%2F%2Fexample.com%2F%40scope", "/x/https%3A%2F%2Fexample.com%2F%40scope"),
            ("/repos/o/%E6%97%A5%2F%2Fx", "/repos/o/%E6%97%A5%2F%2Fx"),
        ] {
            assert_eq!(url(value), want, "{value}");
        }
    }

    /// Bug this prevents: an address with a credential and no scheme passed over by the text
    /// masking, so a scheme-relative `//user:pass@host/…`, or a `user:pass@host:o/r` remote,
    /// printed its password wherever text is masked. A plain login and look-alikes are left be.
    /// Bug this prevents: `gea web -i` and `gea api -i` printing a redirect's `Location` (and
    /// the other headers that carry a URL) as sent, a token in its query or a password in its
    /// userinfo included. The URLs in them are masked; the rest of the header is kept.
    #[test]
    fn a_header_holding_a_url_is_masked() {
        for (name, value) in [
            ("Location", "https://h.test/o/r?token=s3cret"),
            ("location", "https://me:s3cret@h.test/o/r"),
            ("Content-Location", "/o/r?access_token=s3cret"),
            ("Link", "<https://h.test/x?page=2&token=s3cret>; rel=\"next\""),
            ("Refresh", "0; url=https://me:s3cret@h.test/"),
            ("Referer", "https://h.test/?token=s3cret"),
        ] {
            let shown = header_value(name, value);
            assert!(!shown.contains("s3cret"), "{name}: {shown}");
            assert!(shown.contains("h.test") || shown.contains("/o/r"), "{name}: {shown}");
        }
        assert_eq!(header_value("Location", "/o/r/projects/3"), "/o/r/projects/3");
        assert_eq!(header_value("Content-Type", "text/html"), "text/html");
    }

    #[test]
    fn addresses_without_a_scheme_lose_their_credentials_in_text() {
        for (text, want) in [
            ("clone //ada:s3cret@forge.test/o/r now", "clone //<redacted>@forge.test/o/r now"),
            ("(//tok@forge.test/x)", "(//<redacted>@forge.test/x)"),
            ("push ada:s3cret@forge.test:o/r.git", "push <redacted>@forge.test:o/r.git"),
            ("push ada:s3cret@forge.test/o/r", "push <redacted>@forge.test/o/r"),
            ("url=ada:s3cret@h.test/x", "url=<redacted>@h.test/x"),
            ("'//a:b@h/x' and 'c:d@h.test/y'", "'//<redacted>@h/x' and '<redacted>@h.test/y'"),
            // A password holds what a word is otherwise split at: base64's `=` padding, a
            // parenthesis, a quote.
            ("push alice:cGFzcw==@h.test/o/r", "push <redacted>@h.test/o/r"),
            ("auth=alice:cGFzcw==@h.test/o/r", "auth=<redacted>@h.test/o/r"),
            ("(alice:pa(ss)@h.test/o/r)", "(<redacted>@h.test/o/r)"),
            ("alice:pa\"ss@h.test/o/r", "<redacted>@h.test/o/r"),
            ("u:p@h.test/x,v:q@h.test/y", "<redacted>@h.test/x,<redacted>@h.test/y"),
            ("push u:p@gitea:3000/o/r.git", "push <redacted>@gitea:3000/o/r.git"),
            // A dotted host with nothing after it is an address too.
            ("ada:s3cret@forge.test", "<redacted>@forge.test"),
            ("log in as ada:s3cret@forge.test now", "log in as <redacted>@forge.test now"),
            ("ada:s3cret@forge.test?x=1", "<redacted>@forge.test?x=1"),
            // Closing punctuation after a dotted host ends the address, as the text's end does.
            ("(ada:s3cret@forge.test)", "(<redacted>@forge.test)"),
            ("'ada:s3cret@forge.test'", "'<redacted>@forge.test'"),
            ("\"ada:s3cret@forge.test\"", "\"<redacted>@forge.test\""),
            ("ada:s3cret@forge.test, then", "<redacted>@forge.test, then"),
            ("ada:s3cret@forge.test; then", "<redacted>@forge.test; then"),
            ("<ada:s3cret@forge.test>", "<<redacted>@forge.test>"),
            ("ada:s3cret@forge.test!", "<redacted>@forge.test!"),
            // A hyphenated user is a user, not a trailer, unless it is a trailer's name.
            ("deploy-bot:ghp_abc@git.example.org", "<redacted>@git.example.org"),
            ("as my-user:pw@host.tld now", "as <redacted>@host.tld now"),
            // In JSON the credential starts after the quote that opens its string.
            ("{\"url\":\"ada:s3cret@forge.test/x\"}", "{\"url\":\"<redacted>@forge.test/x\"}"),
            ("[\"a\",\"ada:s3cret@forge.test\"]", "[\"a\",\"<redacted>@forge.test\"]"),
            // A password holding a `/`, with no address before it in the word.
            ("push ada:s3/cr3t@forge.test/o/r", "push <redacted>@forge.test/o/r"),
            ("ada:a/b/c@forge.test:o/r.git", "<redacted>@forge.test:o/r.git"),
            // A `:` after the `/` too: what is before the `/` is no address, so still one word.
            ("push ada:s3/cr:3t@forge.test/o/r", "push <redacted>@forge.test/o/r"),
            // A password of digits before the `/` reads as a port too: the word is still one.
            ("push ada:2024/pa:ss@forge.test/o/r", "push <redacted>@forge.test/o/r"),
            // After an address with a port, a credential starts after its path.
            (
                "u:p@gitea:3000/x/v:q@forge.test/y",
                "<redacted>@gitea:3000/x/<redacted>@forge.test/y",
            ),
            // After an address, a credential starts after its path.
            ("h.test/x/u:p@forge.test/o/r", "h.test/x/<redacted>@forge.test/o/r"),
            // A password holding a quote and a `:` is masked whole.
            ("ada:p\"a:ss@forge.test/x", "<redacted>@forge.test/x"),
            // A password with an `@` in it: the userinfo runs to the last `@` before the host.
            ("push ada:p@ss@forge.test:o/r.git", "push <redacted>@forge.test:o/r.git"),
            ("//user:p@ss@forge.test/x", "//<redacted>@forge.test/x"),
            (
                "ada:p@s@s@forge.test/x and u:q@h.test/y",
                "<redacted>@forge.test/x and <redacted>@h.test/y",
            ),
        ] {
            assert_eq!(urls_in_text(text), want, "{text}");
        }
        for text in [
            "a:b",
            "x@y",
            "git@forge.test:o/r.git",
            "cc:bob@example.com said so",
            "npm:react@18.2.0 is pinned",
            "npm:left-pad@registry.example/x.tgz",
            "mailto:bob@example.org/x",
            "meet at 10:30@home tomorrow",
            "see // a comment",
            "// TODO: x@y",
            "o/r:main@abc",
            // An image digest is no host, and a bare name with a path is no address.
            "docker pull nginx:1.25@sha256:4c0f1e5b0c3d9e8f7a6b5c4d3e2f1a0b/x",
            "image registry.test/app:1.0@sha256:4c0f1e5b0c3d",
            "pin app:1.0@sha512:ab12/cd",
            "u:p@h/x",
            // A commit trailer or mail header written without its space names an address, and
            // no host follows it: no credential.
            // A URL masked already is left as it is, its scheme included.
            "\"https://<redacted>@forge.test/o/r/pulls/42\"",
            "Signed-off-by:alice@example.com",
            "Co-authored-by:bob@example.org and more",
            "Reviewed-by:carol@example.org",
            "reply-to:dave@example.org",
            // JSON punctuation is no part of a user name.
            "{\"website\":\"bob@example.com/page\"}",
            "{\"a\":1,\"mail\":\"bob@example.com\"}",
            "To:bob@example.com",
            "From:alice@example.com?",
        ] {
            assert_eq!(urls_in_text(text), text, "{text}");
        }
        // A scheme's URL is still masked as before, beside one without.
        assert_eq!(
            urls_in_text("https://a:x@h/1 and b:y@h.test/2"),
            "https://<redacted>@h/1 and <redacted>@h.test/2"
        );
        let body = |n| "see //u:pw@h/x and u:pw@h.test:o/r ".repeat(n);
        assert_linear("bare addresses", 2_500, body, |s| assert!(!urls_in_text(s).contains("pw")));
        let word = |n| "u:pw@h.test/x,".repeat(n);
        assert_linear("one word", 2_500, word, |s| assert!(!urls_in_text(s).contains("pw")));
        let ats = |n| format!("u:p{}@h.test/x", "@".repeat(n));
        assert_linear("many @", 10_000, ats, |s| drop(urls_in_text(s)));
        let word = |n| "u:pw@h.test/x,".repeat(n);
        assert_linear("one word", 2_500, word, |s| assert!(!urls_in_text(s).contains("pw")));
    }

    /// Bug this prevents: a crash on a path with a character of several bytes next to what the
    /// masking looks for, as in `gea api 'repos/o/r/contents/日本a//b%20c'`. Everything here
    /// cuts strings at places it found, so every mix of what it looks for with what is several
    /// bytes wide is tried.
    #[test]
    fn no_masking_function_panics_on_any_text() {
        const PARTS: [&str; 16] = [
            "日", "é", "🦀", "a", "%", "%3A", "%2F", "%e6", "//", "/", "@", ":", "https://", "?",
            "token=", " ",
        ];
        let try_all = |s: &str| {
            let cx = BodyContext::for_request("https://h.example/");
            let _ = (url(s), typed(s), userinfo(s), urls_in_text(s), text(s, &["é"]));
            let _ = (without_sensitive_params(s), without_credential_params(s), authority(s));
            let _ = (body_value(cx, "clone_url", s), body_value(cx, s, s));
            let _ = (foreign_url_path_masked(Some("h.example"), s), percent_decoded(s));
            let _ = (header_value("set-cookie", s), header_value("authorization", s));
            let _ = (is_actions_secret_route(s), is_single_url(s), is_sensitive_query(s));
        };
        try_all("repos/o/r/contents/日本a//b%20c");
        let n = PARTS.len();
        for i in 0..n.pow(4) {
            let part = |power: u32| PARTS[i / n.pow(power) % n];
            try_all(&[part(0), part(1), part(2), part(3)].concat());
        }
        let mut state = 1u32;
        for _ in 0..20_000 {
            let mut next = || {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                PARTS[(state >> 24) as usize % n]
            };
            try_all(&(0..12).map(|_| next()).collect::<String>());
        }
    }

    /// Checks that sixteen times the input takes about sixteen times the work, where quadratic
    /// code takes two hundred and fifty-six: the bound (sixty-four) sits four times from each.
    ///
    /// The work is the CPU time of this thread, not the wall clock, so time the thread spends
    /// waiting for a core on a loaded machine (the flake this replaced: other tests and builds
    /// running beside it) counts for neither input. What is left (caches, frequency) moves both
    /// alike and by far less than four times, and the best of several interleaved runs of each
    /// is compared, so one unlucky run does not decide.
    fn assert_linear(what: &str, n: usize, input: impl Fn(usize) -> String, work: impl Fn(&str)) {
        let inputs = [input(n), input(16 * n)];
        let mut best = [std::time::Duration::MAX; 2];
        for _ in 0..5 {
            for (input, best) in inputs.iter().zip(&mut best) {
                let started = thread_cpu_time();
                work(input);
                *best = thread_cpu_time().saturating_sub(started).min(*best);
            }
        }
        let [small, large] = best;
        let small = small.max(CLOCK_FLOOR);
        assert!(
            large < small * 64,
            "{what}: {small:?} for {n}, {large:?} for sixteen times as many"
        );
    }

    /// The least the small input's time is taken to be. None on Linux, whose clock of a thread
    /// counts nanoseconds and where the small input takes milliseconds.
    #[cfg(target_os = "linux")]
    const CLOCK_FLOOR: std::time::Duration = std::time::Duration::ZERO;

    /// The least the small input's time is taken to be where the wall clock stands in: one too
    /// coarse to see the small input at all says nothing either way.
    #[cfg(not(target_os = "linux"))]
    const CLOCK_FLOOR: std::time::Duration = std::time::Duration::from_micros(50);

    /// The CPU time this thread has used.
    #[cfg(target_os = "linux")]
    fn thread_cpu_time() -> std::time::Duration {
        let t = rustix::time::clock_gettime(rustix::time::ClockId::ThreadCPUTime);
        let secs = u64::try_from(t.tv_sec).unwrap_or(0);
        let nanos = u32::try_from(t.tv_nsec).unwrap_or(0);
        std::time::Duration::new(secs, nanos)
    }

    /// Where there is no clock of a thread's own, the time since a fixed instant: only the
    /// differences are used.
    #[cfg(not(target_os = "linux"))]
    fn thread_cpu_time() -> std::time::Duration {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed()
    }

    /// Bug this prevents: a long list of URLs with a credential in each query and no `&`
    /// anywhere taking quadratic time to mask, because the end of each sensitive value was
    /// looked for to the end of the text, once per value.
    #[test]
    fn masking_a_long_list_of_urls_without_an_ampersand_is_linear() {
        let list = |n| "https://b:tok@h/x?token=s3cret,".repeat(n);
        let cx = BodyContext::for_request("https://h/");
        assert_linear("url", 2_500, list, |s| assert!(!url(s).contains("s3cret")));
        assert_linear("typed", 2_500, list, |s| assert!(!typed(s).contains("s3cret")));
        for key in ["clone_addr", "urls"] {
            assert_linear(key, 2_500, list, |s| {
                assert!(!body_value(cx, key, s).contains("s3cret"));
            });
        }
        let spaced = |n| "see https://h/x?token=s3cret and ".repeat(n);
        assert_linear("text", 2_500, spaced, |s| assert!(!text(s, &[]).contains("s3cret")));
        let fragments = |n| "#access_token=s3cret?".repeat(n);
        assert_linear("fragments", 2_500, fragments, |s| assert!(!url(s).contains("s3cret")));
    }

    /// Bug this prevents: an issue body pasted full of links taking quadratic time to scrub,
    /// because each URL's start was found by scanning from the beginning of the text. A body of
    /// twenty thousand links is scrubbed in linear time, and correctly.
    #[test]
    fn scrubbing_a_body_full_of_links_is_linear() {
        let link = "see https://bob:tok@h/o/r.git and ";
        let links = |n| link.repeat(n);
        assert_linear("links", 2_000, links, |s| assert!(!urls_in_text(s).contains("tok@")));
        let body = link.repeat(20_000);
        let out = urls_in_text(&body);
        assert!(!out.contains("tok@"));
        assert_eq!(out.matches("https://<redacted>@h/o/r.git").count(), 20_000);
        // Separated by any delimiter, adjacent URLs are separate tokens.
        assert_eq!(
            urls_in_text("(https://a:x@h/1)(https://b:y@h/2)"),
            "(https://<redacted>@h/1)(https://<redacted>@h/2)"
        );
    }

    /// Bug this prevents: an issue comment's prose handed to the URL redactor whole, which took
    /// everything from `https://` to the next `@` for a URL's userinfo and masked a sentence.
    /// A value that is not one URL has only the URLs inside it redacted, each on its own.
    #[test]
    fn a_sentence_is_not_a_url_but_the_urls_in_it_are_redacted() {
        let comment = "Ping me at https://example.com or email bob@example.com please";
        let cx =
            BodyContext::for_request("https://git.example.org/api/v1/repos/o/r/issues/1/comments");
        assert_eq!(body_value(cx, "body", comment), comment, "untouched");
        let mut json = serde_json::json!({ "body": comment });
        json_body(cx, &mut json);
        assert_eq!(json["body"], comment);

        let leaky = "clone from https://bob:tok123secret@h/o/r.git then build";
        let out = body_value(cx, "body", leaky);
        assert_eq!(out, "clone from https://<redacted>@h/o/r.git then build");

        assert!(is_single_url("https://bob:tok@h/o/r.git"));
        assert!(!is_single_url("see https://h/o/r"));
        assert!(!is_single_url("://nothing"));
        // Prose is for `urls_in_text`, which hands `url` one URL at a time; `url` handed prose
        // reads it as one value, and masks up to its last `@`.
        assert_eq!(
            urls_in_text("https://example.com or bob@example.com"),
            "https://example.com or bob@example.com"
        );
        assert_eq!(url("https://example.com or bob@example.com"), "https://<redacted>@example.com");
        // The free-text scrubber, which error messages use, follows the same rule.
        assert_eq!(text(comment, &[]), comment);
        assert_eq!(text(leaky, &[]), "clone from https://<redacted>@h/o/r.git then build");
    }

    /// Bug this prevents: the secret's value printed by a dry run of the web form, which posts
    /// to `…/settings/actions/secrets` with no trailing slash, because only the API's
    /// `…/actions/secrets/NAME` was recognised.
    #[test]
    fn an_actions_secret_is_recognised_on_every_route() {
        for url in [
            "https://h/api/v1/repos/o/r/actions/secrets/TOKEN",
            "https://h/api/v1/orgs/acme/actions/secrets/TOKEN?x=1",
            "https://h/o/r/settings/actions/secrets",
            "https://h/o/r/settings/actions/secrets/",
            "https://h/org/acme/settings/actions/secrets?tab=1",
            "/repos/o/r/actions/secrets/TOKEN",
        ] {
            assert!(is_actions_secret_route(url), "{url}");
        }
        for url in [
            "https://h/o/r/settings/actions/variables",
            "https://h/o/r/actions/secrets-backup",
            "https://actions/secrets",
        ] {
            assert!(!is_actions_secret_route(url), "{url}");
        }
        let web = BodyContext::for_request("https://h/o/r/settings/actions/secrets");
        let form = body_pairs(web, [("name", "TOKEN"), ("data", "the-secret")]);
        assert_eq!(form[1].1, MASK, "the web form's value");
        let mut api = serde_json::json!({"data": "the-secret"});
        json_body(
            BodyContext::for_request("https://h/api/v1/repos/o/r/actions/secrets/TOKEN"),
            &mut api,
        );
        assert_eq!(api["data"], MASK, "the API PUT's value");
    }

    /// Bug this prevents: `gea web POST user/settings/account -f old_password=… -f password=… -f
    /// retype=… --dry-run` printing all three, because only `password` was a known word and
    /// `retype` names none. Every credential-ish field Gitea's forms and API use is masked; the
    /// ordinary fields beside them, and a key merely containing `otp`, are not.
    #[test]
    fn gitea_credential_fields_are_masked_and_ordinary_ones_are_not() {
        let cx = BodyContext::for_request("https://git.example.org/user/settings/account");
        let form = body_pairs(
            cx,
            [
                ("_csrf", "abc"),
                ("old_password", "hunter1"),
                ("password", "hunter2"),
                ("retype", "hunter2"),
                ("passcode", "123456"),
                ("otp", "654321"),
                ("client_secret", "s"),
                ("access_token", "t"),
                ("code_verifier", "v"),
                ("bind_password", "b"),
                ("email", "a@example.org"),
                ("full_name", "Alice"),
                ("footprint", "kept"),
            ],
        );
        for (key, value) in &form {
            let secret = !matches!(key.as_str(), "_csrf" | "email" | "full_name" | "footprint");
            assert_eq!(value == MASK, secret, "{key}={value}");
        }
    }

    /// The bug: `gea --debug` printing the full `Authorization` header, which is then pasted
    /// verbatim into a public issue.
    #[test]
    fn authorization_value_never_survives() {
        let v = header_value("Authorization", "token abcdef0123456789");
        assert_eq!(v, "token <redacted>");
        assert!(!v.contains("abcdef"));
    }

    /// Header names are case-insensitive on the wire, so a hand-built `AUTHORIZATION` must be
    /// caught too.
    #[test]
    fn header_matching_ignores_case() {
        assert_eq!(header_value("AUTHORIZATION", "Basic Zm9vOmJhcg=="), "Basic <redacted>");
        assert_eq!(header_value("X-Gitea-OTP", "123456"), MASK);
        assert_eq!(header_value("SUDO", "root"), MASK);
    }

    /// Bug this prevents: a cookie masked as though its first word were an auth scheme, so a
    /// `Set-Cookie` printed by `-i` kept its session (`i_like_gitea=SECRET; <redacted>`).
    #[test]
    fn a_cookie_keeps_its_name_and_attributes_and_loses_its_value() {
        assert_eq!(
            header_value("Set-Cookie", "i_like_gitea=s3cret; Path=/; HttpOnly"),
            "i_like_gitea=<redacted>; Path=/; HttpOnly"
        );
        assert_eq!(
            header_value("set-cookie", "gitea_incredible=s3cret"),
            "gitea_incredible=<redacted>"
        );
        assert_eq!(header_value("Set-Cookie", "s3cret"), MASK);
        assert_eq!(header_value("Cookie", "a=s3cret; b=s3cret2"), "a=<redacted>; b=<redacted>");
        assert_eq!(header_value("cookie", "s3cret two"), MASK);
    }

    #[test]
    fn non_sensitive_headers_pass_through_unchanged() {
        assert_eq!(header_value("Accept", "application/json"), "application/json");
        assert_eq!(
            header_value("Link", "<https://x/?page=2>; rel=\"next\""),
            "<https://x/?page=2>; rel=\"next\""
        );
    }

    /// Gitea still accepts `?token=`; a URL logged with one is just as leaky as a header.
    #[test]
    fn query_token_is_scrubbed_but_other_params_are_kept() {
        let out = url("https://git.example.org/api/v1/user?token=abcdef0123456789&page=2");
        assert_eq!(out, "https://git.example.org/api/v1/user?token=<redacted>&page=2");
        assert_eq!(url("https://x/y?access_token=s3cret"), "https://x/y?access_token=<redacted>");
    }

    #[test]
    fn embedded_userinfo_is_scrubbed_whole() {
        let out = url("https://alice:hunter2@git.example.org/api/v1/user");
        assert_eq!(out, "https://<redacted>@git.example.org/api/v1/user");
        // Bug this prevents: `https://TOKEN@host`, the common way to embed a token, printed in
        // clear because there was no `:` to find a password after.
        let out = url("https://ghp_aTokenWithNoColon@git.example.org/o/r.git");
        assert_eq!(out, "https://<redacted>@git.example.org/o/r.git");
        // An ssh login name is not a credential, and hiding it would hide the remote.
        assert_eq!(url("ssh://git@git.example.org/o/r.git"), "ssh://git@git.example.org/o/r.git");
        assert_eq!(url("ssh://git:pw@h/o/r.git"), "ssh://<redacted>@h/o/r.git");
        // Under https any user may be a token, `git` included: masked, as the credential
        // checks read it.
        assert_eq!(url("https://git@github.com/acme/x"), "https://<redacted>@github.com/acme/x");
        assert_eq!(url("https://gitbot@h/o/r.git"), "https://<redacted>@h/o/r.git");
        assert_eq!(url("https://git:pw@h/o/r.git"), "https://<redacted>@h/o/r.git");
    }

    #[test]
    fn clean_urls_are_borrowed_not_reallocated() {
        assert!(matches!(url("https://git.example.org/api/v1/user?page=2"), Cow::Borrowed(_)));
    }

    #[test]
    fn text_replaces_a_known_secret_anywhere_it_appears() {
        let s = "connection refused while sending abcdef0123456789 to host";
        assert_eq!(
            text(s, &["abcdef0123456789"]),
            "connection refused while sending <redacted> to host"
        );
        // Too short to replace safely; would mangle unrelated text.
        assert_eq!(text("abc happened", &["abc"]), "abc happened");
    }

    /// Bug this prevents: a configured header's value (an access proxy's secret) printed by
    /// `--debug` because its name is not one gea knows to be sensitive.
    #[test]
    fn a_value_marked_sensitive_is_masked_whatever_its_name() {
        let mut map = http::HeaderMap::new();
        let mut secret = http::HeaderValue::from_static("hunter2");
        secret.set_sensitive(true);
        map.insert("cf-access-client-secret", secret);
        map.insert("x-plain", http::HeaderValue::from_static("visible"));
        let shown = header_map(&map);
        assert!(
            shown.contains(&("cf-access-client-secret".to_owned(), MASK.to_owned())),
            "{shown:?}"
        );
        assert!(shown.contains(&("x-plain".to_owned(), "visible".to_owned())), "{shown:?}");
    }
}
