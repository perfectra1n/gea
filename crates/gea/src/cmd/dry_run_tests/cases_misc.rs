//! Dry-run cases for everything else: `admin`, `org`, `team`, `user`, `notification`, `reaction`, `block`, `stopwatch`, `times`, `search`, `status`, `nodeinfo`, `auth`, `alias`, `config`, `completion`, `upgrade` and `browse`. See the module docs in `mod.rs`.

#[allow(unused_imports)] // filled in group by group
use super::{Case, checkout, no_checkout};

pub const CASES: &[Case] = &[];

/// Leaves in these groups that never write.
pub const READS: &[&str] = &[];
