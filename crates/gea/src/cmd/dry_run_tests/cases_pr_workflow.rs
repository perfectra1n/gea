//! Dry-run cases for the pull-request workflow leaves (`pr review` and its lifecycle,
//! `pr update-branch`). See the module docs in `mod.rs`.

use super::{Case, checkout};

/// `refs/pull/5/head` in the base repository, at the head #5 reports.
const PULL_REF: &str = r#"[{"ref":"refs/pull/5/head","object":{"sha":"abc"}}]"#;
const PR: &str = r#"{"number":5,"title":"t","state":"open","merged":false,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
const ME: &str = r#"{"login":"me"}"#;
const PENDING: &str = r#"[{"id":9,"state":"PENDING","comments_count":1,"user":{"login":"me"}}]"#;
const REVIEW: &str = r#"{"id":9,"state":"PENDING","user":{"login":"me"}}"#;

const MERGED_PR: &str = r#"{"number":5,"title":"t","state":"closed","merged":true,"merge_commit_sha":"a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1","merge_base":"b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1","html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"}}},"base":{"ref":"main","label":"main","sha":"def"}}"#;

/// What `pr clean 5` reads: the merged pull request, no open one using its head, and where
/// `refs/pull/5/head` was left.
const CLEAN_READS: &[(&str, &str)] = &[
    ("/api/v1/repos/o/r/pulls/5", MERGED_PR),
    ("/api/v1/repos/o/r/pulls", "[]"),
    (
        "/api/v1/repos/o/r/git/refs/pull/5/head",
        r#"[{"ref":"refs/pull/5/head","object":{"sha":"abc"}}]"#,
    ),
];

/// #5's head branch `feature` here, at its merged head, with `main` checked out.
fn merged_feature_elsewhere() -> gitea_core::context::git::FakeGit {
    gitea_core::context::git::FakeGit::repo()
        .with_branch("main")
        .with_remote("origin", "https://forge.test/o/r.git")
        .with_local_branch("feature", "abc", Some("origin"))
        .with_rev("refs/heads/feature")
        .with_rev("abc^{commit}")
        .with_ancestor("refs/heads/feature", "abc")
}

/// [`merged_feature_elsewhere`], on `feature`.
fn merged_feature_checked_out() -> gitea_core::context::git::FakeGit {
    merged_feature_elsewhere().with_branch("feature")
}

pub const CASES: &[Case] = &[
    Case {
        argv: &["pr", "review", "5", "-R", "o/r", "--pending", "-b", "draft"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/user", ME),
            ("/api/v1/repos/o/r/pulls/5/reviews", PENDING),
            ("/api/v1/repos/o/r/git/refs/pull/5/head", PULL_REF),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "review", "submit", "5", "-R", "o/r", "--approve"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/user", ME),
            ("/api/v1/repos/o/r/pulls/5/reviews", PENDING),
            ("/api/v1/repos/o/r/git/refs/pull/5/head", PULL_REF),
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
    // Nothing local belongs to it in this checkout, and no open pull request is based on its
    // head: the first write is the head's delete.
    Case {
        argv: &["pr", "clean", "5", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", MERGED_PR),
            ("/api/v1/repos/o/r/pulls", "[]"),
            // `refs/pull/5/head`, where the pull request was merged.
            (
                "/api/v1/repos/o/r/git/refs/pull/5/head",
                r#"[{"ref":"refs/pull/5/head","object":{"sha":"abc"}}]"#,
            ),
        ],
        git: checkout,
    },
    // Its local branch is here, merged, and not checked out: the first write is its delete.
    Case {
        argv: &["pr", "clean", "5", "-R", "o/r"],
        reads: CLEAN_READS,
        git: merged_feature_elsewhere,
    },
    // On its local branch: the first write is the switch to the base.
    Case {
        argv: &["pr", "clean", "5", "-R", "o/r"],
        reads: CLEAN_READS,
        git: merged_feature_checked_out,
    },
    // The first write is the backport branch, started from the fetched target.
    Case {
        argv: &["pr", "backport", "5", "-R", "o/r", "--to", "release", "--yes"],
        reads: &[("/api/v1/repos/o/r/pulls/5", MERGED_PR)],
        git: backport_clone,
    },
    Case {
        argv: &["pr", "pin", "5", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR), ("/api/v1/repos/o/r/issues/5", UNPINNED)],
        git: checkout,
    },
    Case {
        argv: &["pr", "unpin", "5", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PINNED_PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "delete", "5", "-R", "o/r", "--yes"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
];

const UNPINNED: &str = r#"{"number":5,"title":"t","pin_order":0}"#;
const PINNED_PR: &str = r#"{"number":5,"title":"t","state":"open","pin_order":2,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;

/// [`checkout`], where the remote advertises the base, the pull request's head and the target,
/// and the merge commit has two parents (so its merged commits are the picks).
fn backport_clone() -> gitea_core::context::git::FakeGit {
    use gitea_core::context::git::GitOutput;
    checkout()
        .with_advertised("refs/heads/main", "b")
        .with_rev("b^{commit}")
        .with_advertised("refs/pull/5/head", "h")
        .with_rev("h^{commit}")
        .with_advertised("refs/heads/release", "r")
        .with_rev("r^{commit}")
        .with_response(GitOutput::success().with_stdout("m p1 p2".to_owned()))
        .with_response(GitOutput::success().with_stdout("c1".to_owned()))
}
