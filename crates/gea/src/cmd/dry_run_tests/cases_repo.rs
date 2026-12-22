//! Dry-run cases for `repo`, `release`, `label`, `milestone`, `project`, `wiki`, `topic`, `mirror`, `deploy-key`, `webhook`, `git-hook` and `transfer`. See the module docs in `mod.rs`.

use super::{Case, checkout, no_checkout};

/// A one-line OpenSSH public key for `deploy-key add`.
const KEY_FILE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/deploy_key.pub");

/// A label file for `label import`.
const LABEL_FILE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/labels.txt");

/// Any readable file will do as a release asset; nothing is uploaded.
const ASSET: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");

const REPO: &str = r#"{"id":1,"name":"r","full_name":"o/r","clone_url":"https://forge.test/o/r.git","owner":{"login":"o"}}"#;
const RELEASE: &str = r#"{"id":5,"tag_name":"v1","name":"v1","assets":[{"id":9,"name":"a.bin"},{"id":10,"name":"b.bin"}]}"#;
const RELEASE_2: &str = r#"{"id":6,"tag_name":"v2","name":"v2","assets":[]}"#;
const LABELS: &str =
    r#"[{"id":1,"name":"bug","color":"ff0000"},{"id":2,"name":"docs","color":"00ff00"}]"#;
const MILESTONES: &str = r#"[{"id":1,"title":"v1","state":"open"}]"#;
const ISSUE: &str = r#"{"id":4,"number":4,"title":"t","state":"open"}"#;
const PROJECTS: &str =
    r#"[{"id":7,"title":"B","state":"open","html_url":"https://forge.test/o/r/projects/7"}]"#;
const COLUMNS: &str = r#"[{"id":11,"title":"Todo","color":"","sorting":1,"default":true},{"id":12,"title":"Done","color":"","sorting":2,"default":false}]"#;

/// [`BOARD`], with issue #4 in its `Todo` column.
const BOARD_WITH_CARD: &[(&str, &str)] = &[
    ("/api/v1/repos/o/r/projects", PROJECTS),
    ("/api/v1/repos/o/r/projects/7/columns", COLUMNS),
    ("/api/v1/repos/o/r/projects/7/columns/11/issues", r#"[{"id":4,"number":4}]"#),
    ("/api/v1/repos/o/r/projects/7/columns/12/issues", "[]"),
    ("/api/v1/repos/o/r/issues/4", ISSUE),
];

/// What every command that finds board `B` by title and then reads it needs.
const BOARD: &[(&str, &str)] = &[
    ("/api/v1/repos/o/r/projects", PROJECTS),
    ("/api/v1/repos/o/r/projects/7/columns", COLUMNS),
    ("/api/v1/repos/o/r/projects/7/columns/11/issues", "[]"),
    ("/api/v1/repos/o/r/projects/7/columns/12/issues", "[]"),
    ("/api/v1/repos/o/r/issues/4", ISSUE),
];

pub const CASES: &[Case] = &[
    // ---------------------------------------------------------------------------- repo
    Case { argv: &["repo", "archive", "o/r", "--yes"], reads: &[], git: no_checkout },
    Case { argv: &["repo", "unarchive", "o/r", "--yes"], reads: &[], git: no_checkout },
    Case {
        argv: &["repo", "clone", "o/r"],
        reads: &[("/api/v1/repos/o/r", REPO)],
        git: no_checkout,
    },
    Case { argv: &["repo", "create", "o/n", "--private"], reads: &[], git: no_checkout },
    Case { argv: &["repo", "delete", "o/r", "--yes"], reads: &[], git: no_checkout },
    Case { argv: &["repo", "edit", "o/r", "--description", "d"], reads: &[], git: no_checkout },
    Case { argv: &["repo", "fork", "o/r"], reads: &[], git: no_checkout },
    Case {
        argv: &["repo", "migrate", "https://example.com/a/b.git", "o/b", "--private"],
        reads: &[],
        git: no_checkout,
    },
    Case { argv: &["repo", "rename", "o/r", "n2"], reads: &[], git: no_checkout },
    Case { argv: &["repo", "set-default", "o/r"], reads: &[], git: checkout },
    Case { argv: &["repo", "sync", "o/r"], reads: &[], git: no_checkout },
    // ------------------------------------------------------------------------- release
    Case {
        argv: &["release", "create", "v1", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/git/refs/tags", "[]")],
        git: checkout,
    },
    Case {
        argv: &["release", "delete", "v1", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    Case {
        argv: &["release", "delete-asset", "v1", "a.bin", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    Case {
        argv: &["release", "edit", "v1", "--title", "t", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    Case {
        argv: &["release", "edit", "v1", "--target", "main", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    Case {
        argv: &["release", "edit-asset", "v1", "a.bin", "--name", "c.bin", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    Case {
        argv: &["release", "delete", "v1", "v2", "--cleanup-tag", "--yes", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/releases/tags/v1", RELEASE),
            ("/api/v1/repos/o/r/releases/tags/v2", RELEASE_2),
            ("/api/v1/repos/o/r/git/refs/tags", "[]"),
            ("/api/v1/repos/o/r/releases", "[]"),
        ],
        git: checkout,
    },
    Case {
        argv: &["release", "delete-asset", "v1", "a.bin", "b.bin", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    Case {
        argv: &["release", "upload", "v1", ASSET, "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    // --------------------------------------------------------------------------- label
    Case {
        argv: &["label", "clone", "a/b", "-R", "o/r"],
        reads: &[("/api/v1/repos/a/b/labels", LABELS), ("/api/v1/repos/o/r/labels", "[]")],
        git: checkout,
    },
    Case {
        argv: &["label", "create", "bug", "-c", "ff0000", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", "[]")],
        git: checkout,
    },
    Case {
        argv: &["label", "create", "bug", "-c", "ff0000", "--update-existing", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", LABELS)],
        git: checkout,
    },
    Case {
        argv: &["label", "delete", "bug", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", LABELS)],
        git: checkout,
    },
    Case {
        argv: &["label", "delete", "bug", "docs", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", LABELS)],
        git: checkout,
    },
    Case {
        argv: &["label", "import", LABEL_FILE, "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", "[]")],
        git: checkout,
    },
    Case {
        argv: &["label", "edit", "bug", "--name", "x", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", LABELS)],
        git: checkout,
    },
    // ----------------------------------------------------------------------- milestone
    Case {
        argv: &["milestone", "close", "v1", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    Case {
        argv: &["milestone", "create", "v2", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    Case {
        argv: &["milestone", "create", "v1", "--update-existing", "-s", "closed", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    Case {
        argv: &["milestone", "delete", "v1", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    Case {
        argv: &["milestone", "edit", "v1", "--title", "v2", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    Case {
        argv: &["milestone", "issue", "add", "v1", "4", "5", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/milestones", MILESTONES),
            ("/api/v1/repos/o/r/issues/4", r#"{"number":4,"title":"t","state":"open"}"#),
            ("/api/v1/repos/o/r/issues/5", r#"{"number":5,"title":"u","state":"open"}"#),
        ],
        git: checkout,
    },
    Case {
        argv: &["milestone", "issue", "remove", "v1", "4", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/milestones", MILESTONES),
            (
                "/api/v1/repos/o/r/issues/4",
                r#"{"number":4,"title":"t","state":"open","milestone":{"id":1,"title":"v1"}}"#,
            ),
        ],
        git: checkout,
    },
    Case {
        argv: &["milestone", "reopen", "v1", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    // ------------------------------------------------------------------------- project
    Case { argv: &["project", "create", "N", "-R", "o/r"], reads: BOARD, git: checkout },
    Case {
        argv: &["project", "create", "B", "--update-existing", "--description", "d", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "edit", "B", "--card-type", "text-only", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "card", "remove", "4", "--project", "B", "-R", "o/r"],
        reads: BOARD_WITH_CARD,
        git: checkout,
    },
    Case { argv: &["project", "close", "B", "-R", "o/r"], reads: BOARD, git: checkout },
    Case { argv: &["project", "reopen", "B", "-R", "o/r"], reads: BOARD, git: checkout },
    Case { argv: &["project", "delete", "B", "--yes", "-R", "o/r"], reads: BOARD, git: checkout },
    Case {
        argv: &["project", "card", "add", "4", "--project", "B", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "card", "move", "4", "--project", "B", "--to", "Done", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "column", "add", "B", "Done", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "column", "delete", "B", "Done", "--yes", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "column", "edit", "B", "Done", "--title", "X", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "column", "move", "B", "Done", "--first", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    // ---------------------------------------------------------------------------- wiki
    Case { argv: &["wiki", "create", "P", "-b", "x", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["wiki", "delete", "P", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["wiki", "edit", "P", "-b", "x", "-R", "o/r"], reads: &[], git: checkout },
    // --------------------------------------------------------------------------- topic
    Case { argv: &["topic", "add", "x", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["topic", "remove", "x", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["topic", "set", "x", "-R", "o/r"], reads: &[], git: checkout },
    // -------------------------------------------------------------------------- mirror
    Case {
        argv: &["mirror", "add", "https://elsewhere.test/r.git", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case { argv: &["mirror", "delete", "m1", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case {
        argv: &["mirror", "sync", "-R", "o/r"],
        reads: &[(
            "/api/v1/repos/o/r/push_mirrors",
            r#"[{"remote_name":"m1","remote_address":"https://elsewhere.test/r.git"}]"#,
        )],
        git: checkout,
    },
    // ---------------------------------------------------------------------- deploy-key
    Case { argv: &["deploy-key", "add", KEY_FILE, "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["deploy-key", "delete", "3", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    // ------------------------------------------------------------------------- webhook
    Case {
        argv: &["webhook", "create", "--url", "https://hook.test", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case { argv: &["webhook", "delete", "3", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case {
        // The Authorization header has to be decided on the command line: a dry run never
        // prompts for it (see `webhook_edit_under_a_dry_run_asks_for_no_header`).
        argv: &[
            "webhook",
            "edit",
            "3",
            "--url",
            "https://hook.test",
            "--clear-authorization",
            "-R",
            "o/r",
        ],
        reads: &[],
        git: checkout,
    },
    Case { argv: &["webhook", "test", "3", "-R", "o/r"], reads: &[], git: checkout },
    // Neither file exists: a dry run reads no secret, so reaching the write proves it.
    Case {
        argv: &[
            "webhook",
            "create",
            "--url",
            "https://hook.test",
            "--name",
            "ci",
            "--secret-file",
            "/nonexistent/gea/secret",
            "--authorization-header-file",
            "/nonexistent/gea/header",
            "-R",
            "o/r",
        ],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &[
            "webhook",
            "edit",
            "3",
            "--authorization-header-file",
            "/nonexistent/gea/header",
            "-R",
            "o/r",
        ],
        reads: &[],
        git: checkout,
    },
    // ------------------------------------------------------------------------ git-hook
    Case {
        argv: &["git-hook", "disable", "pre-receive", "--yes", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &["git-hook", "edit", "pre-receive", "-b", "x", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    // ------------------------------------------------------------------------ transfer
    Case { argv: &["transfer", "accept", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["transfer", "reject", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["transfer", "start", "bob", "--yes", "-R", "o/r"], reads: &[], git: checkout },
];
