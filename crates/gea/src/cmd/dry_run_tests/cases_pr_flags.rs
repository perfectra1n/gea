//! Dry-run cases for the `pr` flags that pick another route than their leaf's usual one. See the
//! module docs in `mod.rs`.

use super::{Case, checkout};

const PR: &str = r#"{"number":5,"title":"t","state":"open","merged":false,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"},"clone_url":"https://forge.test/o/r.git"}},"base":{"ref":"main","label":"main","sha":"def","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"},"clone_url":"https://forge.test/o/r.git"}}}"#;

pub const CASES: &[Case] = &[
    // `--disable-auto` is a DELETE of the merge route, not a POST to it.
    Case {
        argv: &["pr", "merge", "5", "-R", "o/r", "--disable-auto"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    // Review requests are their own route, beside the PATCH.
    Case {
        argv: &["pr", "edit", "5", "-R", "o/r", "--add-reviewer", "bob"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
];
