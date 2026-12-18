//! The `--add-X` / `--remove-X` pair every `edit` command takes.
//!
//! An edit mutates a set rather than replacing it, so that it cannot discard a value somebody
//! else added between the read and the write (`docs/porcelain-conventions.md`, "Flags with fixed
//! meanings"). Every command with such a pair goes through [`SetEdit`]:
//!
//! - [`SetEdit::apply`] computes the new set from the current one, for the commands whose API
//!   only offers "replace the whole list". A command whose API has per-value routes (issue
//!   labels) uses only [`SetEdit::is_empty`] and keeps its routes.

/// How two values of a set are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compare {
    /// ASCII case-insensitive, as Gitea compares logins and label names: `--remove-assignee
    /// Alice` removes `alice`.
    IgnoreCase,
    /// Byte-for-byte, for values the server matches exactly (webhook event names).
    Exact,
}

impl Compare {
    fn eq(self, a: &str, b: &str) -> bool {
        match self {
            Compare::IgnoreCase => a.eq_ignore_ascii_case(b),
            Compare::Exact => a == b,
        }
    }
}

/// The `--add-X` / `--remove-X` pair of one edit command, as given on the command line.
#[derive(Debug, Clone, Copy)]
pub struct SetEdit<'a> {
    /// The `--add-X` values, in the order given.
    pub add: &'a [String],
    /// The `--remove-X` values, in the order given.
    pub remove: &'a [String],
}

impl<'a> SetEdit<'a> {
    /// The pair, unvalidated.
    pub fn new(add: &'a [String], remove: &'a [String]) -> Self {
        Self { add, remove }
    }

    /// Neither flag was given, so the set is left alone (and need not be read).
    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty()
    }

    /// The edited set: `current` minus the removals, then each addition not already present.
    ///
    /// Order-preserving, so an edit does not reshuffle a list for no reason, and idempotent:
    /// adding what is already there does not duplicate it.
    pub fn apply(&self, current: Vec<String>, cmp: Compare) -> Vec<String> {
        let mut out = current;
        out.retain(|existing| !self.remove.iter().any(|r| cmp.eq(r, existing)));
        for value in self.add {
            if !out.iter().any(|existing| cmp.eq(existing, value)) {
                out.push(value.clone());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_owned()).collect()
    }

    /// Bug this prevents: replace-semantics on an edit. `--add-label bug` must not discard the
    /// `needs-review` label a colleague added thirty seconds ago.
    #[test]
    fn add_and_remove_mutate_the_existing_set() {
        let current = owned(&["needs-review", "bug"]);
        let apply = |add: &[&str], remove: &[&str]| {
            let (add, remove) = (owned(add), owned(remove));
            SetEdit::new(&add, &remove).apply(current.clone(), Compare::IgnoreCase)
        };
        assert_eq!(apply(&["docs"], &[]), ["needs-review", "bug", "docs"]);
        assert_eq!(apply(&[], &["bug"]), ["needs-review"]);
        // Case-insensitive, as Gitea compares them.
        assert_eq!(apply(&[], &["BUG"]), ["needs-review"]);
        // Idempotent: adding what is already there must not duplicate it.
        assert_eq!(apply(&["bug"], &[]), ["needs-review", "bug"]);
    }

    /// Webhook event names are matched exactly by the server, so `Push` is not `push`.
    #[test]
    fn exact_comparison_distinguishes_case() {
        let (add, remove) = (owned(&["Push", "release", "release"]), owned(&["ISSUES"]));
        let edit = SetEdit::new(&add, &remove);
        assert_eq!(
            edit.apply(owned(&["push", "issues"]), Compare::Exact),
            ["push", "issues", "Push", "release"]
        );
    }

    #[test]
    fn empty_means_neither_flag() {
        let some = owned(&["x"]);
        assert!(SetEdit::new(&[], &[]).is_empty());
        assert!(!SetEdit::new(&some, &[]).is_empty());
        assert!(!SetEdit::new(&[], &some).is_empty());
    }
}
