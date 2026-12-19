//! Dry-run cases for `branch` and `tag`. See the module docs in `mod.rs`.

use super::{Case, checkout};

const NO_RULES: &str = "[]";
const V_RULE: &str = r#"[{"id":7,"name_pattern":"v*","whitelist_usernames":["tester"]}]"#;
const MAIN_RULE: &str = r#"[{"rule_name":"main","required_approvals":1}]"#;

pub const CASES: &[Case] = &[
    // branch
    Case { argv: &["branch", "create", "topic"], reads: &[], git: checkout },
    Case { argv: &["branch", "create", "topic", "--source", "v1"], reads: &[], git: checkout },
    Case { argv: &["branch", "rename", "topic", "topic-2"], reads: &[], git: checkout },
    Case { argv: &["branch", "delete", "topic", "--yes"], reads: &[], git: checkout },
    Case {
        argv: &["branch", "protect", "main"],
        reads: &[("/api/v1/repos/o/r/branch_protections", NO_RULES)],
        git: checkout,
    },
    Case {
        argv: &["branch", "protect", "main", "--required-approvals", "2"],
        reads: &[("/api/v1/repos/o/r/branch_protections", MAIN_RULE)],
        git: checkout,
    },
    Case {
        argv: &["branch", "unprotect", "main", "--yes"],
        reads: &[("/api/v1/repos/o/r/branch_protections", MAIN_RULE)],
        git: checkout,
    },
    // tag
    Case { argv: &["tag", "create", "v1"], reads: &[], git: checkout },
    Case {
        argv: &["tag", "create", "v1", "--target", "main", "--message", "one"],
        reads: &[],
        git: checkout,
    },
    Case { argv: &["tag", "delete", "v1", "--yes"], reads: &[], git: checkout },
    Case {
        argv: &["tag", "protect", "v*", "--add-allowed", "alice"],
        reads: &[("/api/v1/repos/o/r/tag_protections", NO_RULES)],
        git: checkout,
    },
    Case {
        argv: &["tag", "protect", "v*", "--add-allowed", "alice"],
        reads: &[("/api/v1/repos/o/r/tag_protections", V_RULE)],
        git: checkout,
    },
    Case {
        argv: &["tag", "unprotect", "v*", "--yes"],
        reads: &[("/api/v1/repos/o/r/tag_protections", V_RULE)],
        git: checkout,
    },
];
