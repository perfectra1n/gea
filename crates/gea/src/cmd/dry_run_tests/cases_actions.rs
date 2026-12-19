//! Dry-run cases for `run`, `ci`, `workflow`, `secret`, `variable` and `package`. See the module docs in `mod.rs`.

use super::{Case, checkout, no_checkout};

/// Run 6442 of `o/r`: finished, failed, and so eligible for every kind of rerun.
const RUN: &str = r#"{"id":6442,"run_number":12,"status":"completed","conclusion":"failure","path":"ci.yml@refs/heads/main","event":"push","head_sha":"f36d1a7c0ffee0000000000000000000000000aa"}"#;

/// Run 6443, still going, for `run cancel`.
const RUN_IN_PROGRESS: &str = r#"{"id":6443,"run_number":13,"status":"in_progress","path":"ci.yml@refs/heads/main","event":"push"}"#;

/// `REGION=eu-west` and `API_KEY="hunter2"`, for `--env-file`.
const ENV_FILE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/actions.env");

/// Two runners: `r1` enabled, `r2` disabled.
const RUNNERS: &str = r#"{"total_count":2,"runners":[{"id":1,"name":"r1","status":"online"},{"id":2,"name":"r2","status":"offline","disabled":true}]}"#;

/// The jobs of run 6442, for `--job`.
const JOBS: &str = r#"{"total_count":1,"jobs":[{"id":901,"run_id":6442,"name":"build","status":"completed","conclusion":"failure"}]}"#;

/// The full SHA `gea ci` resolves to, given as it is so no lookup is needed.
const SHA: &str = "f36d1a7c0ffee0000000000000000000000000aa";

/// The runs for [`SHA`], answering `gea ci`'s `head_sha` scan: one failed run.
const RUNS_FOR_SHA: &str = r#"{"total_count":1,"workflow_runs":[{"id":6442,"run_number":12,"status":"completed","conclusion":"failure","path":"ci.yml@refs/heads/main","event":"push","head_sha":"f36d1a7c0ffee0000000000000000000000000aa"}]}"#;

const PACKAGE: &str = r#"{"id":3,"name":"mycrate","version":"1.0.0","type":"cargo"}"#;

/// The versions of `o`'s cargo package `mycrate`: one, linked to `o/r`.
const LINKED_VERSIONS: &str = r#"[{"id":3,"name":"mycrate","version":"1.0.0","type":"cargo","repository":{"full_name":"o/r","name":"r"}}]"#;

/// The same package before any link.
const UNLINKED_VERSIONS: &str =
    r#"[{"id":3,"name":"mycrate","version":"1.0.0","type":"cargo","repository":null}]"#;

/// A file `package upload` sends; a dry run reports its size and path and never reads it.
const UPLOAD_FILE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/tool.bin");

pub const CASES: &[Case] = &[
    // No value at all: a dry run does not ask for one, and previews it masked.
    Case { argv: &["secret", "set", "TOKEN", "-R", "o/r"], reads: &[], git: checkout },
    // ---------------------------------------------------------------------------------- run
    Case {
        argv: &["run", "rerun", "6442", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runs/6442", RUN)],
        git: checkout,
    },
    Case {
        argv: &["run", "rerun", "6442", "--failed", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runs/6442", RUN)],
        git: checkout,
    },
    Case {
        argv: &["run", "rerun", "6442", "--job", "build", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/actions/runs/6442", RUN),
            ("/api/v1/repos/o/r/actions/runs/6442/jobs", JOBS),
        ],
        git: checkout,
    },
    Case {
        argv: &["run", "cancel", "6443", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runs/6443", RUN_IN_PROGRESS)],
        git: checkout,
    },
    Case {
        argv: &["run", "cancel", "6443", "--hard", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runs/6443", RUN_IN_PROGRESS)],
        git: checkout,
    },
    Case {
        argv: &["run", "delete", "6442", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runs/6442", RUN)],
        git: checkout,
    },
    // ------------------------------------------------------------------------------- runner
    Case {
        argv: &["runner", "disable", "r1", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runners", RUNNERS)],
        git: checkout,
    },
    Case {
        argv: &["runner", "enable", "r2", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runners", RUNNERS)],
        git: checkout,
    },
    Case {
        argv: &["runner", "delete", "r1", "--yes", "--org", "acme"],
        reads: &[("/api/v1/orgs/acme/actions/runners", RUNNERS)],
        git: no_checkout,
    },
    Case { argv: &["runner", "token", "--user"], reads: &[], git: no_checkout },
    // ----------------------------------------------------------------------------------- ci
    Case {
        argv: &["ci", "rerun", SHA, "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runs", RUNS_FOR_SHA)],
        git: checkout,
    },
    // ----------------------------------------------------------------------------- workflow
    Case {
        argv: &["workflow", "run", "ci.yml", "--ref", "main", "-f", "env=staging", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case { argv: &["workflow", "enable", "ci.yml", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["workflow", "disable", "ci.yml", "-R", "o/r"], reads: &[], git: checkout },
    // ------------------------------------------------------------------------------- secret
    Case {
        argv: &["secret", "set", "TOKEN", "--body", "s3cret", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &["secret", "set", "TOKEN", "--body", "s3cret", "--org", "acme"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["secret", "set", "TOKEN", "--body", "s3cret", "--user"],
        reads: &[],
        git: no_checkout,
    },
    Case { argv: &["secret", "delete", "TOKEN", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case {
        argv: &["secret", "set", "--env-file", ENV_FILE, "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &["variable", "set", "--env-file", ENV_FILE, "-d", "from a file", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    // ----------------------------------------------------------------------------- variable
    Case {
        argv: &["variable", "set", "REGION", "eu-west", "-R", "o/r"],
        reads: &[(
            "/api/v1/repos/o/r/actions/variables/REGION",
            r#"{"name":"REGION","data":"us"}"#,
        )],
        git: checkout,
    },
    Case {
        argv: &["variable", "set", "REGION", "eu-west", "--user"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["variable", "delete", "REGION", "--yes", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    // ------------------------------------------------------------------------------ package
    Case {
        argv: &[
            "package", "delete", "mycrate", "1.0.0", "--owner", "o", "--type", "cargo", "--yes",
        ],
        reads: &[("/api/v1/packages/o/cargo/mycrate/1.0.0", PACKAGE)],
        git: no_checkout,
    },
    Case {
        argv: &["package", "delete", "mycrate", "--owner", "o", "--yes"],
        reads: &[(
            "/api/v1/packages/o",
            "[{\"id\":3,\"name\":\"mycrate\",\"version\":\"1.0.0\",\"type\":\"cargo\"}]",
        )],
        git: no_checkout,
    },
    Case {
        argv: &[
            "package", "delete", "mycrate", "--all", "--owner", "o", "--type", "cargo", "--yes",
        ],
        reads: &[("/api/v1/packages/o/cargo/mycrate", UNLINKED_VERSIONS)],
        git: no_checkout,
    },
    Case {
        argv: &["package", "link", "mycrate", "r", "--owner", "o", "--type", "cargo"],
        reads: &[("/api/v1/packages/o/cargo/mycrate", UNLINKED_VERSIONS)],
        git: no_checkout,
    },
    Case {
        argv: &["package", "unlink", "mycrate", "--owner", "o", "--type", "cargo"],
        reads: &[("/api/v1/packages/o/cargo/mycrate", LINKED_VERSIONS)],
        git: no_checkout,
    },
    // The version does not exist yet: its file listing answers `[]`.
    Case {
        argv: &["package", "upload", "tool", "1.0", UPLOAD_FILE, "--owner", "o"],
        reads: &[("/api/v1/packages/o/generic/tool/1.0/files", "[]")],
        git: no_checkout,
    },
];
