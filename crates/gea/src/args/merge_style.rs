//! The merge styles a repository allows or forbids (`repo edit --allow-merge-style`).
//!
//! Not `pr merge`'s style, nor `repo edit --default-merge-style`'s: each style here is one
//! boolean field of `EditRepoOption`, so the set is exactly the styles a repository can switch,
//! and `rebase-update-only` (a default-style value with no switch of its own) is not among them.

use std::fmt;

use gitea_model::{EditRepoOption, Repository};

/// A merge style a repository can allow or forbid, and the `EditRepoOption` field behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, clap::ValueEnum)]
pub enum MergeStyleUnit {
    Merge,
    Rebase,
    RebaseMerge,
    Squash,
    FastForwardOnly,
    ManuallyMerged,
}

impl MergeStyleUnit {
    /// The word on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::RebaseMerge => "rebase-merge",
            Self::Squash => "squash",
            Self::FastForwardOnly => "fast-forward-only",
            Self::ManuallyMerged => "manually-merged",
        }
    }

    /// Every style, in the order the help lists them.
    pub const ALL: &'static [Self] = &[
        Self::Merge,
        Self::Rebase,
        Self::RebaseMerge,
        Self::Squash,
        Self::FastForwardOnly,
        Self::ManuallyMerged,
    ];

    /// Set this style's field on `body` to `allowed`. One exhaustive match: a new style is one
    /// arm.
    pub fn set(self, body: &mut EditRepoOption, allowed: bool) {
        let field = match self {
            Self::Merge => &mut body.allow_merge_commits,
            Self::Rebase => &mut body.allow_rebase,
            Self::RebaseMerge => &mut body.allow_rebase_explicit,
            Self::Squash => &mut body.allow_squash_merge,
            Self::FastForwardOnly => &mut body.allow_fast_forward_only_merge,
            Self::ManuallyMerged => &mut body.allow_manual_merge,
        };
        *field = Some(allowed);
    }

    /// Whether `repo` allows this style once `body` is applied: what `body` says, else what the
    /// repository has now.
    pub fn allowed_after(self, body: &EditRepoOption, repo: &Repository) -> bool {
        let (asked, now) = match self {
            Self::Merge => (body.allow_merge_commits, repo.allow_merge_commits),
            Self::Rebase => (body.allow_rebase, repo.allow_rebase),
            Self::RebaseMerge => (body.allow_rebase_explicit, repo.allow_rebase_explicit),
            Self::Squash => (body.allow_squash_merge, repo.allow_squash_merge),
            Self::FastForwardOnly => {
                (body.allow_fast_forward_only_merge, repo.allow_fast_forward_only_merge)
            }
            Self::ManuallyMerged => (body.allow_manual_merge, repo.allow_manual_merge),
        };
        asked.unwrap_or(now)
    }
}

impl AsRef<str> for MergeStyleUnit {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for MergeStyleUnit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use clap::ValueEnum;

    use super::*;

    /// The word clap accepts is the word the error messages print.
    #[test]
    fn the_command_line_word_is_the_displayed_word() {
        for style in MergeStyleUnit::value_variants() {
            let word = style.to_possible_value().map(|v| v.get_name().to_owned());
            assert_eq!(word.as_deref(), Some(style.as_str()));
        }
    }
}
