//! Dry-run cases for `repo`, `release`, `label`, `milestone`, `project`, `wiki`, `topic`, `mirror`, `deploy-key`, `webhook`, `git-hook` and `transfer`. See the module docs in `mod.rs`.

#[allow(unused_imports)] // filled in group by group
use super::{Case, checkout, no_checkout};

pub const CASES: &[Case] = &[];

/// Leaves in these groups that never write.
pub const READS: &[&str] = &[];
