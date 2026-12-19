//! Where a URL's authority, and the userinfo inside it, begin and end.
//!
//! The one reading of `[userinfo@]host[:port]` that every parser of a typed URL or host
//! ([`HostKey::parse`](crate::config::HostKey::parse), [`InstanceUrl::parse`](super::InstanceUrl),
//! [`RepoRef`](super::RepoRef)) and every redactor ([`redact::url`](crate::http::redact::url),
//! [`redact::typed`](crate::http::redact::typed)) shares. Two readings that disagree on where the
//! userinfo ends are a leak: the parser drops what it reads as credentials while the redactor
//! prints what it reads as a host, and a password with a `?`, an `@` or a `/` in it is printed in
//! part.
//!
//! # The rule
//!
//! 1. The authority starts after `scheme://`, after a leading `//` (a scheme-relative URL), or —
//!    for a value written without either, `user:pass@host/owner/name` — at the start. It never
//!    reaches past whitespace.
//! 2. When an `@` comes before the first `/`, the userinfo ends at the **last** such `@`. A `:`,
//!    an `@`, a `?` or a `#` in a password therefore stays in the userinfo
//!    (`u:S3cr?tZq@h`, `u:P@ssW0rdQ@h`), and only after the userinfo do `/`, `?` and `#` end the
//!    host. This departs from RFC 3986, under which a `?` would end the authority inside the
//!    password; the price is that `https://h?next=a@b`, a query holding an `@` with no path in
//!    front of it, reads as userinfo `h?next=a` on host `b`, which masks more than it needs to and
//!    never less.
//! 3. Otherwise the first `/` ends the authority, as RFC 3986 has it, and a `?` or `#` ends the
//!    host. That reading is **doubtful** when an `@` follows and either the `host[:port]` it
//!    leaves is not one (`u:Ab/Cd9Xy@h` leaves `u` with the port `Ab`) or the first path segment
//!    holds the `@` (`https://TOKEN/x@h`; in a URL only, since a value without a scheme is as
//!    often a branch, `feature/a@b`): a `/` was then most likely in a password. A doubtful value is
//!    read with its userinfo ending at the last `@` of the whole value (again masking more, never
//!    less), and is flagged [`Authority::ambiguous`]: every parser refuses it as malformed, since
//!    a `/` in a password must be written `%2F` to be told from a path.
//!
//! The one shape the rule cannot tell from a path is a password that is all digits up to its
//! first `/` and has another `/` before its `@` (`https://u:1234/5/6@h`): RFC 3986 reads it as
//! host `u` on port 1234 with the path `/5/6@h`, and so does this.

/// Which ways of writing a URL a caller accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// `scheme://…` only.
    Absolute,
    /// `scheme://…` or a scheme-relative `//…`.
    Url,
}

/// Why a parser refuses an [`Authority::ambiguous`] value, for the end of its message.
pub const AMBIGUOUS_USERINFO: &str = "a `/` in front of the `@` cannot be told from a path; write \
     a `/` in a password as %2F";

/// A value split around its authority. `lead`, the userinfo with its `@`, `host` and `rest`
/// concatenate back to the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Authority<'a> {
    /// What precedes the authority: `https://`, `//`, or nothing.
    pub lead: &'a str,
    /// The userinfo, without its `@`, when there is one.
    pub userinfo: Option<&'a str>,
    /// `host[:port]`, without the userinfo.
    pub host: &'a str,
    /// Everything after the host: the path, the query, the fragment — and in free text, whatever
    /// follows the URL.
    pub rest: &'a str,
    /// Whether the userinfo was found only by reading past a `/` (rule 3 of the module docs).
    /// A parser refuses such a value; a redactor masks it as [`Authority::userinfo`] says.
    pub ambiguous: bool,
}

impl<'a> Authority<'a> {
    /// Split `value`, written in one of the ways `form` accepts. `None` when it is written in
    /// none of them (no `://` for [`Form::Absolute`]; neither that nor a leading `//` for
    /// [`Form::Url`]).
    ///
    /// The scheme is whatever precedes the first `://`, unchecked: this is also what a redactor
    /// reads a malformed URL with, and a URL that fails to parse is exactly the one an error
    /// message quotes.
    pub fn parse(value: &'a str, form: Form) -> Option<Self> {
        let start = match value.find("://") {
            Some(i) => i + 3,
            None if form == Form::Url && value.starts_with("//") => 2,
            None => return None,
        };
        Some(Self::from(value, start))
    }

    /// Split `value` written in any of the ways: `scheme://…`, `//…`, or without a scheme,
    /// `[userinfo@]host[:port][/…]`, whose authority starts at the start.
    pub fn any(value: &'a str) -> Self {
        Self::parse(value, Form::Url).unwrap_or_else(|| Self::from(value, 0))
    }

    /// The path, without the query or the fragment, and without what follows whitespace.
    pub fn path(&self) -> &'a str {
        let end = self.rest.find(|c: char| c == '?' || c == '#' || c.is_whitespace());
        &self.rest[..end.unwrap_or(self.rest.len())]
    }

    fn from(value: &'a str, start: usize) -> Self {
        let lead = &value[..start];
        let after = &value[start..];
        let run = &after[..after.find(char::is_whitespace).unwrap_or(after.len())];
        let head_end = run.find('/').unwrap_or(run.len());

        let (userinfo_end, ambiguous) = match run[..head_end].rfind('@') {
            Some(at) => (Some(at), false),
            None => {
                let host_end = run[..head_end].find(['?', '#']).unwrap_or(head_end);
                let first_segment = run[head_end..].trim_start_matches('/');
                let first_segment =
                    &first_segment[..first_segment.find('/').unwrap_or(first_segment.len())];
                // The first segment's `@` only in a URL: a value without a scheme is as often a
                // branch or a path (`feature/a@b`) as a host.
                let doubtful =
                    !is_host_port(&run[..host_end]) || (start > 0 && first_segment.contains('@'));
                match run.rfind('@') {
                    Some(at) if doubtful && at > head_end => (Some(at), true),
                    _ => (None, false),
                }
            }
        };

        let (userinfo, host_start) = match userinfo_end {
            Some(at) => (Some(&after[..at]), at + 1),
            None => (None, 0),
        };
        let tail = &after[host_start..];
        let host_end = tail
            .find(|c: char| matches!(c, '/' | '?' | '#') || c.is_whitespace())
            .unwrap_or(tail.len());
        Self { lead, userinfo, host: &tail[..host_end], rest: &tail[host_end..], ambiguous }
    }
}

/// Whether `s` reads as `host[:port]`: a host, and a port that is a number when there is one.
fn is_host_port(s: &str) -> bool {
    matches!(crate::config::hosts::split_port(s), Ok((host, _)) if !host.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(value: &str, form: Option<Form>) -> (Option<&str>, &str, &str, bool) {
        let a = match form {
            Some(form) => Authority::parse(value, form).unwrap_or_else(|| panic!("{value} parses")),
            None => Authority::any(value),
        };
        let userinfo = a.userinfo.map(|u| format!("{u}@")).unwrap_or_default();
        assert_eq!(format!("{}{userinfo}{}{}", a.lead, a.host, a.rest), value, "lossless");
        (a.userinfo, a.host, a.rest, a.ambiguous)
    }

    /// Bug this prevents: a password with a `?`, an `@` or a `:` in it split in two because the
    /// masking read the userinfo as ending at its first `@`, or at a `?` taken for the query,
    /// while the parsers read it as ending at the last `@` — so part of the password was printed
    /// as the host or the query.
    #[test]
    fn the_userinfo_ends_at_the_last_at_before_the_path() {
        for (value, userinfo, host, rest) in [
            ("https://u:S3cr?tZq@h/o/r", "u:S3cr?tZq", "h", "/o/r"),
            ("https://u:P@ssW0rdQ@h:3000/o", "u:P@ssW0rdQ", "h:3000", "/o"),
            ("https://u:Kx3v:Lm8Ty@h?x=1", "u:Kx3v:Lm8Ty", "h", "?x=1"),
            ("https://u:Hj4m#Kp2Wz@h#f", "u:Hj4m#Kp2Wz", "h", "#f"),
            ("https://TOKEN@[::1]:3000/o", "TOKEN", "[::1]:3000", "/o"),
            ("https://u:S3cr?tZq@", "u:S3cr?tZq", "", ""),
            ("https://u:p@h or bob@example.com", "u:p", "h", " or bob@example.com"),
        ] {
            assert_eq!(
                parts(value, Some(Form::Absolute)),
                (Some(userinfo), host, rest, false),
                "{value}"
            );
        }
        assert_eq!(parts("//u:P@ss@h/o", Some(Form::Url)), (Some("u:P@ss"), "h", "/o", false));
        assert_eq!(parts("u:P@ssW0rdQ@:99999", None), (Some("u:P@ssW0rdQ"), ":99999", "", false));
    }

    /// An `@` after the authority is the path's, and a `?` with no `@` before it is the query.
    #[test]
    fn an_at_in_the_path_or_the_query_is_not_userinfo() {
        for (value, host, rest) in [
            ("https://h/o/r/contents/mail@example.txt", "h", "/o/r/contents/mail@example.txt"),
            ("https://h:3000/o/r/src/a@b", "h:3000", "/o/r/src/a@b"),
            ("https://h/o/r?next=a@b", "h", "/o/r?next=a@b"),
            ("https://h?token=x", "h", "?token=x"),
            ("https://[::1]/o/a@b", "[::1]", "/o/a@b"),
        ] {
            assert_eq!(parts(value, Some(Form::Absolute)), (None, host, rest, false), "{value}");
        }
        assert_eq!(parts("feature/a@b", None), (None, "feature", "/a@b", false));
        assert_eq!(parts("o/r", None), (None, "o", "/r", false));
    }

    /// Bug this prevents: a password with a `/` in it read as a host and a path, so the half
    /// after the `/` was printed. Such a value is doubtful, masked up to its last `@`, and flagged
    /// for the parsers to refuse.
    #[test]
    fn a_slash_before_the_at_is_doubtful_and_masked_whole() {
        for (value, form, userinfo, host, rest) in [
            ("https://u:Ab7k/Cd9Xy@h/o/r", Some(Form::Absolute), "u:Ab7k/Cd9Xy", "h", "/o/r"),
            ("https://TOKEN/x@h/o/r", Some(Form::Absolute), "TOKEN/x", "h", "/o/r"),
            ("//u:Ab7k/Cd9Xy@h/o", Some(Form::Url), "u:Ab7k/Cd9Xy", "h", "/o"),
            ("u:Ab7k/Cd9Xy@h/o/r", None, "u:Ab7k/Cd9Xy", "h", "/o/r"),
            ("https://u:a/b?c@h/o", Some(Form::Absolute), "u:a/b?c", "h", "/o"),
        ] {
            assert_eq!(parts(value, form), (Some(userinfo), host, rest, true), "{value}");
        }
    }

    #[test]
    fn a_value_in_none_of_the_forms_is_none() {
        assert_eq!(Authority::parse("o/r", Form::Absolute), None);
        assert_eq!(Authority::parse("o/r", Form::Url), None);
        assert_eq!(Authority::parse("//h/o", Form::Absolute), None);
        let a = Authority::parse("https://h/o/r?x#y", Form::Url).expect("a URL");
        assert_eq!(a.path(), "/o/r");
    }
}
