//! Dry-run cases for the pull-request workflow leaves (`pr review` and its lifecycle,
//! `pr update-branch`). See the module docs in `mod.rs`.

use super::{Case, checkout};

const PR: &str = r#"{"number":5,"title":"t","state":"open","merged":false,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
const ME: &str = r#"{"login":"me"}"#;
const PENDING: &str = r#"[{"id":9,"state":"PENDING","comments_count":1,"user":{"login":"me"}}]"#;
const REVIEW: &str = r#"{"id":9,"state":"PENDING","user":{"login":"me"}}"#;

const MERGED_PR: &str = r#"{"number":5,"title":"t","state":"closed","merged":true,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"}}},"base":{"ref":"main","label":"main","sha":"def"}}"#;

pub const CASES: &[Case] = &[
    Case {
        argv: &["pr", "review", "5", "-R", "o/r", "--pending", "-b", "draft"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "review", "submit", "5", "-R", "o/r", "--approve"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/user", ME),
            ("/api/v1/repos/o/r/pulls/5/reviews", PENDING),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "review", "delete", "5", "-R", "o/r", "--review", "9"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/pulls/5/reviews/9", REVIEW),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "review", "dismiss", "5", "-R", "o/r", "--review", "9", "-b", "stale"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "review", "undismiss", "5", "-R", "o/r", "--review", "9"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "update-branch", "5", "-R", "o/r", "--rebase"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    // Nothing local belongs to it in this checkout: the first write is the head's delete.
    Case {
        argv: &["pr", "clean", "5", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/pulls/5", MERGED_PR)],
        git: checkout,
    },
];
