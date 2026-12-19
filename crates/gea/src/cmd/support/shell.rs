//! Words for a command line gea prints for someone to paste: a retry, a next step.

use std::borrow::Cow;

/// `s` as one POSIX shell word: unchanged when it holds only characters no shell treats
/// specially, otherwise single-quoted, with each `'` written as `'\''`. The empty string is `''`,
/// so it still counts as an argument.
pub fn shell_quote(s: &str) -> Cow<'_, str> {
    // `~` expands and a leading `=` is an assignment or zsh's `=cmd`, so neither is plain.
    let plain = !s.is_empty()
        && !s.starts_with('=')
        && s.chars().all(|c| {
            c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/' | '@' | ':' | '=')
        });
    if plain { Cow::Borrowed(s) } else { Cow::Owned(format!("'{}'", s.replace('\'', "'\\''"))) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_words_a_shell_would_split_or_expand_are_quoted() {
        assert_eq!(shell_quote("acme/core"), "acme/core");
        assert_eq!(shell_quote("https://h:3000/o/r.git"), "https://h:3000/o/r.git");
        assert_eq!(shell_quote("v1.0.0-rc.1+build"), "v1.0.0-rc.1+build");
        assert_eq!(shell_quote("1.0 beta"), "'1.0 beta'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("$HOME"), "'$HOME'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("=x"), "'=x'");
        assert_eq!(shell_quote("a=b"), "a=b");
        assert_eq!(shell_quote("~/src"), "'~/src'");
    }
}
