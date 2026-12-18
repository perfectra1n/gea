//! Dry-run cases for `issue` and `pr`. See the module docs in `mod.rs`.

use super::{Case, checkout};

const ISSUE: &str =
    r#"{"number":4,"title":"t","state":"open","html_url":"https://forge.test/o/r/issues/4"}"#;

pub const CASES: &[Case] = &[
    Case {
        argv: &["issue", "close", "4", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "create", "-R", "o/r", "--title", "t", "--body", "b"],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &["pr", "create", "-R", "o/r", "--title", "t", "--body", "b", "--base", "main"],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &[
            "pr", "create", "-R", "o/r", "--agit", "--title", "t", "--body", "b", "--base", "main",
        ],
        reads: &[],
        git: checkout,
    },
];

/// Leaves in these groups that never write.
pub const READS: &[&str] = &[];
