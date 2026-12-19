//! Words printed for a reader to paste into a shell.

use std::borrow::Cow;

/// `s` as one POSIX shell word, for a command printed in a hint or a note that the reader may
/// paste: unchanged when every character is one the shell leaves alone, otherwise in single
/// quotes, with each `'` written `'\''`. A login, team or package name can hold `$`, `;`, `&` or
/// a glob character, and a pasted hint must not run or expand them.
pub fn shell_quote(s: &str) -> Cow<'_, str> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !s.is_empty() && s.chars().all(plain) {
        Cow::Borrowed(s)
    } else {
        Cow::Owned(format!("'{}'", s.replace('\'', "'\\''")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_leaves_plain_words_and_quotes_the_rest() {
        assert_eq!(shell_quote("release/1.2"), "release/1.2");
        assert_eq!(shell_quote("release/*"), "'release/*'");
        assert_eq!(shell_quote("a$(rm -rf ~);b"), "'a$(rm -rf ~);b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
    }
}
