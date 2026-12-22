//! What git accepts as a branch name, and what it must never be handed as an operand.
//!
//! A name the server supplies — a pull request's head or base branch, a branch the API lists —
//! is somebody else's text. Passed to git where it reads a revision, a name starting with `-` is
//! read as an option instead: a head branch called `-f` made `git checkout -f --` out of a
//! checkout, which throws away staged and unstaged work and exits 0. Every name that becomes a
//! local branch is checked against git's own rules ([`branch_name_problem`]), and every operand
//! the provided [`super::GitCtx`] methods put on git's command line is refused when git could
//! take it for an option ([`refuse_option`]).

use crate::error::{Result, usage};

/// What `git check-ref-format --branch` would object to in `name`, if anything.
///
/// Refused: empty; a leading `-` (it would read as a flag) or `/`; a trailing `/`, `.` or
/// `.lock`; `..`, `//`, `@{`, a lone `@`, `HEAD`; a component starting with `.`; an ASCII space
/// or control character, or any of `~ ^ : ? * [ \`. Anything else git accepts is accepted.
pub fn branch_name_problem(name: &str) -> Option<&'static str> {
    const FORBIDDEN: &[char] = &['~', '^', ':', '?', '*', '[', '\\'];
    if name.is_empty() {
        return Some("it is empty");
    }
    if name == "@" {
        return Some("a lone '@' means HEAD");
    }
    if name == "HEAD" {
        return Some("HEAD names the checked-out commit, so a ref called HEAD is ambiguous");
    }
    if name.starts_with('-') {
        return Some("it starts with '-'");
    }
    if name.starts_with('/') || name.ends_with('/') {
        return Some("it starts or ends with '/'");
    }
    if name.ends_with('.') || name.ends_with(".lock") {
        return Some("it ends with '.' or '.lock'");
    }
    if name.contains("..") || name.contains("//") || name.contains("@{") {
        return Some("it contains '..', '//' or '@{'");
    }
    if name.split('/').any(|part| part.starts_with('.') || part.ends_with(".lock")) {
        return Some("a component starts with '.' or ends with '.lock'");
    }
    if name.chars().any(|c| not_in_a_ref(c) || FORBIDDEN.contains(&c)) {
        return Some("it contains a space, a control character, or one of ~ ^ : ? * [ \\");
    }
    None
}

/// Whether git refuses `c` anywhere in a ref name for being a space or a control character:
/// exactly git's set, ASCII space and ASCII control (DEL included). Other Unicode spaces and the
/// C1 range are bytes git accepts, so a ref holding them can exist and must stay nameable.
pub fn not_in_a_ref(c: char) -> bool {
    c == ' ' || c.is_ascii_control()
}

/// Whether `value` is a full object id: 40 (SHA-1) or 64 (SHA-256) hexadecimal digits.
pub fn is_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Refuse `value`, which is to be `what` on git's command line, when git could read it as an
/// option: it starts with `-`. Nothing gea passes there legitimately does — a revision, a ref, a
/// remote's name or URL — so one that does came from somewhere it should not have.
pub fn refuse_option(what: &str, value: &str) -> Result<()> {
    if value.starts_with('-') {
        return Err(usage(format!(
            "refusing to give git {value:?} as {what}: git would read a word starting with '-' \
             as an option, not as a name"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_option_is_never_an_operand() {
        assert!(refuse_option("a branch", "main").is_ok());
        assert!(refuse_option("a branch", "a-b").is_ok());
        for bad in ["-f", "--force", "-", "--upload-pack=x"] {
            let e = refuse_option("a branch", bad).expect_err(bad);
            assert_eq!(e.exit_code(), 2);
        }
    }

    #[test]
    fn an_object_id_is_forty_or_sixty_four_hex_digits() {
        assert!(is_object_id(&"a".repeat(40)));
        assert!(is_object_id(&"0".repeat(64)));
        for bad in ["", "abc", "-f", &"g".repeat(40), &"a".repeat(41)] {
            assert!(!is_object_id(bad), "{bad}");
        }
    }
}
