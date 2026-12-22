//! The exit criterion for `--dry-run`: **every porcelain write honours it.**
//!
//! Each write leaf has a [`Case`]: a command line that would write, and the reads it needs
//! answered to get there. [`every_porcelain_write_honours_dry_run`] runs every case in-process
//! with `--dry-run` against a [`FakeTransport`] and asserts two things:
//!
//! 1. **no request other than a read reached the transport** — the promise the flag makes; and
//! 2. **at least one write was withheld** — the command really did get as far as its write, so
//!    (1) is not true merely because it failed early.
//!
//! [`every_porcelain_leaf_is_classified`] is what makes the first test exhaustive: every leaf of
//! the real command tree must be a [`Case`], listed in `policy::READ_ONLY`, or refused by
//! `policy::DRY_RUN_REFUSED`. A new command fails here until its author decides which.
//!
//! Cases live in one file per group so that groups can be worked on independently.

use std::sync::Arc;

use gitea_core::context::git::FakeGit;
use gitea_core::dry_run::{Withheld, is_read};
use gitea_core::http::transport::Canned;
use gitea_core::http::{FakeTransport, Method};

use crate::cli::{Cmd, Parsed};
use crate::runtime::testing::{self, Seam};

mod cases_actions;
mod cases_git_objects;
mod cases_issue_pr;
mod cases_misc;
mod cases_pr_flags;
mod cases_pr_workflow;
mod cases_repo;
mod tied;

/// One write: `argv` after `gea` (without `--dry-run`, which the harness adds), the reads that
/// must be answered for it to reach its write, and the `git` it sees.
pub struct Case {
    pub argv: &'static [&'static str],
    /// `(path, JSON body)` answered for `GET path`. Bodies that are arrays get a terminating
    /// `Link` header so a paginated read ends.
    pub reads: &'static [(&'static str, &'static str)],
    pub git: fn() -> FakeGit,
}

/// A checkout of `o/r` on branch `feature`, whose `origin` is the test instance.
pub fn checkout() -> FakeGit {
    crate::cmd::support::testing::checkout()
}

/// No checkout at all, for commands that never look.
pub fn no_checkout() -> FakeGit {
    FakeGit::not_a_repo()
}

fn all_cases() -> Vec<&'static Case> {
    cases_issue_pr::CASES
        .iter()
        .chain(cases_repo::CASES)
        .chain(cases_actions::CASES)
        .chain(cases_misc::CASES)
        .chain(cases_git_objects::CASES)
        .chain(cases_pr_flags::CASES)
        .chain(cases_pr_workflow::CASES)
        .collect()
}

/// What a case did.
struct Outcome {
    leaf: String,
    result: gitea_core::Result<()>,
    sent: Vec<String>,
    withheld: Vec<Withheld>,
}

fn transport(reads: &[(&str, &str)]) -> FakeTransport {
    let mut fake = FakeTransport::new().fallback(Canned::json(200, "{}"));
    for (path, body) in reads {
        let mut reply = Canned::json(200, *body);
        if body.trim_start().starts_with('[') {
            reply =
                reply.with_header("link", "<https://forge.test/api/v1/x?page=1>; rel=\"first\"");
        }
        fake = fake.on(Method::GET, path, reply);
    }
    fake
}

fn run(case: &Case) -> Outcome {
    run_with(case, &[])
}

/// [`run`], with `prefs` stored in the seam's `config.toml`.
fn run_with(case: &Case, prefs: &[(&'static str, &str)]) -> Outcome {
    let fake = Arc::new(transport(case.reads));
    testing::install(Seam { transport: fake.clone(), git: case.git });
    for (key, value) in prefs {
        testing::configure(key, value);
    }
    let mut argv: Vec<std::ffi::OsString> = vec!["gea".into()];
    argv.extend(case.argv.iter().map(Into::into));
    argv.push("--dry-run".into());
    let parsed = match Parsed::from_argv(&argv) {
        Ok(p) => p,
        Err(e) => panic!("`gea {}` does not parse: {e:?}", case.argv.join(" ")),
    };
    let leaf = parsed.leaf_path();
    let mut globals = parsed.globals();
    let result = crate::cli::start(&mut globals, &leaf, parsed.leaf()).and_then(|()| match &parsed
        .cli
        .command
    {
        Cmd::Porcelain(p) => p.run(&globals),
        Cmd::Api(_) | Cmd::Web(_) | Cmd::Raw { .. } => Ok(()),
    });
    let withheld = crate::session::dry_run().map(|d| d.log().entries()).unwrap_or_default();
    testing::clear();
    crate::session::begin(&crate::global::GlobalOpts::default());
    let sent = fake
        .calls()
        .into_iter()
        .filter(|c| !is_read(&c.method))
        .map(|c| format!("{} {}", c.method, c.path))
        .collect();
    Outcome { leaf, result, sent, withheld }
}

/// The exit criterion. See the module docs.
#[test]
fn every_porcelain_write_honours_dry_run() {
    let mut failures = Vec::new();
    for case in all_cases() {
        let o = run(case);
        let line = format!("gea {}", case.argv.join(" "));
        if !o.sent.is_empty() {
            failures.push(format!("{line}: SENT {:?}", o.sent));
        } else if o.withheld.is_empty() {
            failures.push(format!("{line} ({}): reached no write; result {:?}", o.leaf, o.result));
        } else if let Err(e) = &o.result
            && !gitea_core::dry_run::withheld(e)
        {
            failures.push(format!("{line}: withheld a write, then failed: {e:?}"));
        }
    }
    assert!(failures.is_empty(), "{} case(s) failed:\n{}", failures.len(), failures.join("\n"));
}

/// `webhook edit` asks for the hook's Authorization header when it may prompt. A dry run (like
/// `--no-input`) may not, so it is told to pass the flag instead of being left at a prompt, and
/// nothing is sent.
#[test]
fn webhook_edit_under_a_dry_run_asks_for_no_header() {
    let o = run(&Case {
        argv: &["webhook", "edit", "3", "--url", "https://hook.test", "-R", "o/r"],
        reads: &[],
        git: checkout,
    });
    let e = o.result.expect_err("refused without a terminal answer");
    assert_eq!(e.exit_code(), 2);
    assert!(e.to_string().contains("--authorization-header"), "{e}");
    assert!(o.sent.is_empty() && o.withheld.is_empty());
}

/// The JSON report's contract, through whole commands: under `--json` a write that has nothing
/// to do withholds nothing and succeeds (its report is the empty one, which `exit::report`
/// always prints in this mode), and a read made a write by its flag reports every write.
#[test]
fn the_json_report_mode_through_whole_commands() {
    const PINNED: &str = r#"{"number":4,"title":"t","state":"open","pin_order":3,"html_url":"https://forge.test/o/r/issues/4"}"#;
    const READS: &[(&str, &str)] = &[("/api/v1/repos/o/r/issues/4", PINNED)];
    let reads = READS;
    let o =
        run(&Case { argv: &["issue", "pin", "4", "-R", "o/r", "--json"], reads, git: checkout });
    assert!(o.result.is_ok(), "already pinned: nothing to do: {:?}", o.result);
    assert!(o.withheld.is_empty() && o.sent.is_empty());
    assert_eq!(
        crate::dry_run::to_json(&o.withheld),
        serde_json::json!({"dry_run": true, "requests": []})
    );

    let o = run(&Case {
        argv: &["notification", "list", "--mark-read", "--json"],
        reads: &[(
            "/api/v1/notifications",
            r#"[{"id":1,"unread":true,"pinned":false},{"id":2,"unread":true,"pinned":false}]"#,
        )],
        git: no_checkout,
    });
    assert!(o.sent.is_empty(), "{:?}", o.sent);
    let report = crate::dry_run::to_json(&o.withheld);
    let text = serde_json::to_string(&report).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&text).expect("parseable");
    let patches: Vec<&str> = parsed["requests"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["url"].as_str().filter(|_| r["method"] == "PATCH"))
        .collect();
    assert_eq!(patches.len(), 2, "every listed thread's PATCH: {parsed}");
    assert!(patches.iter().all(|u| u.contains("/notifications/threads/")), "{patches:?}");
}

/// `git_protocol = "ssh"` reaches the `git clone` a dry run reports, and `--https` overrides it.
#[test]
fn git_protocol_ssh_makes_a_dry_run_clone_report_the_ssh_url() {
    const REPO: &str = r#"{"id":1,"name":"r","full_name":"o/r","clone_url":"https://forge.test/o/r.git","ssh_url":"git@forge.test:o/r.git","owner":{"login":"o"}}"#;
    let reads: &[(&str, &str)] = &[("/api/v1/repos/o/r", REPO)];
    let clone_of = |argv: &'static [&'static str]| {
        let o = run_with(&Case { argv, reads, git: no_checkout }, &[("git_protocol", "ssh")]);
        o.withheld
            .iter()
            .map(ToString::to_string)
            .find(|w| w.contains(" clone "))
            .unwrap_or_default()
    };
    let ssh = clone_of(&["repo", "clone", "o/r"]);
    assert!(ssh.contains("git@forge.test:o/r.git"), "{ssh}");
    let https = clone_of(&["repo", "clone", "o/r", "--https"]);
    assert!(https.contains("https://forge.test/o/r.git"), "{https}");
}

/// `repo migrate`'s source token under a dry run: the file is never read (here it does not
/// exist), and the withheld body shows the mask where the token would travel.
#[test]
fn a_migrate_dry_run_reads_no_secret_and_masks_it() {
    let o = run(&Case {
        argv: &[
            "repo",
            "migrate",
            "https://example.com/a/b.git",
            "o/b",
            "--private",
            "--service",
            "gitea",
            "--auth-token-file",
            "/nonexistent/token",
        ],
        reads: &[],
        git: no_checkout,
    });
    assert!(o.sent.is_empty(), "{:?}", o.sent);
    let e = o.result.expect_err("stopped at the withheld import");
    assert!(gitea_core::dry_run::withheld(&e), "{e:?}");
    let report = serde_json::to_string(&crate::dry_run::to_json(&o.withheld)).unwrap();
    assert!(report.contains(gitea_core::http::redact::MASK), "{report}");
    assert!(report.contains("auth_token"), "{report}");
}

/// Bug this prevents: `pr backport --dry-run` stopping at a read it took for a write (the
/// `rev-list --parents` that tells a merge commit from the others, or the `--format=` that
/// matches a rebase's commits), so the preview never showed the branch it would create. The
/// reads run; the first step withheld is the backport branch, made in its own worktree.
#[test]
fn a_backport_dry_run_first_withholds_the_branch() {
    let backport = cases_pr_workflow::CASES
        .iter()
        .find(|c| c.argv.get(1) == Some(&"backport"))
        .expect("a backport case");
    let o = run(backport);
    let first = o.withheld.first().map(ToString::to_string).unwrap_or_default();
    assert!(
        first.starts_with("git worktree add --quiet -b backport-5-release ")
            && first.ends_with(" r"),
        "first withheld: {first:?}"
    );
}

/// Every leaf a user can type is a write with a case, a read, or refused under `--dry-run`.
#[test]
fn every_porcelain_leaf_is_classified() {
    use crate::cmd::policy::{Effect, READ_ONLY};
    let mut problems = Vec::new();
    // Every case is a write by the one classification `--dry-run` uses, so a case can never
    // describe a leaf (or a flag) that the policy table calls a read.
    let mut cases: Vec<String> = Vec::new();
    for c in all_cases() {
        let parsed = parse(c.argv);
        let leaf = parsed.leaf_path();
        if Effect::of(&leaf, parsed.leaf(), &parsed.globals()) != Effect::MayWrite {
            problems.push(format!("gea {}: a Case, but classified as a read", c.argv.join(" ")));
        }
        cases.push(leaf);
    }
    let refused: Vec<&str> = crate::cmd::policy::DRY_RUN_REFUSED.iter().map(|r| r.leaf).collect();
    for leaf in porcelain_leaves() {
        let reads = READ_ONLY.iter().any(|r| r.leaf == leaf);
        let n = usize::from(cases.contains(&leaf) && !reads)
            + usize::from(reads)
            + usize::from(refused.contains(&leaf.as_str()));
        match n {
            1 => {}
            0 => problems.push(format!(
                "{leaf}: not classified (add a Case, a policy::READ_ONLY entry, or a refusal)"
            )),
            _ => problems.push(format!("{leaf}: classified more than once")),
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A read that a flag turns into a write (`notification list --mark-read`) honours `--dry-run`
/// like any write: each such flag has a `Case` that gives it, or the leaf refuses a dry run with
/// it (`man --dir`, which writes files).
#[test]
fn every_flag_that_makes_a_read_write_is_covered() {
    let mut problems = Vec::new();
    for reads in crate::cmd::policy::READ_ONLY {
        for id in reads.writes_with {
            let long = long_of(reads.leaf, id);
            let covered = all_cases().iter().any(|c| {
                parse(c.argv).leaf_path() == reads.leaf && c.argv.contains(&long.as_str())
            });
            if covered {
                continue;
            }
            let mut argv: Vec<std::ffi::OsString> = vec!["gea".into()];
            argv.extend(reads.leaf.split(' ').map(Into::into));
            argv.extend(required_args(reads.leaf));
            argv.extend([long.clone().into(), "x".into(), "--dry-run".into()]);
            let refused = match Parsed::from_argv(&argv) {
                Ok(parsed) => {
                    let mut globals = parsed.globals();
                    let leaf = parsed.leaf_path();
                    crate::cli::start(&mut globals, &leaf, parsed.leaf()).and_then(|()| {
                        match &parsed.cli.command {
                            Cmd::Porcelain(p) => p.run(&globals),
                            Cmd::Api(_) | Cmd::Web(_) | Cmd::Raw { .. } => Ok(()),
                        }
                    })
                }
                Err(e) => panic!("{argv:?} does not parse: {e:?}"),
            };
            crate::session::begin(&crate::global::GlobalOpts::default());
            if !refused.as_ref().is_err_and(|e| e.exit_code() == 2) {
                problems.push(format!("{} {long}: no Case, and not refused", reads.leaf));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

fn parse(words: &[&str]) -> Parsed {
    let mut argv: Vec<std::ffi::OsString> = vec!["gea".into()];
    argv.extend(words.iter().map(Into::into));
    match Parsed::from_argv(&argv) {
        Ok(p) => p,
        Err(e) => panic!("`gea {}` does not parse: {e:?}", words.join(" ")),
    }
}

/// `--long` for the argument `id` of `leaf`.
fn long_of(leaf: &str, id: &str) -> String {
    let mut cmd = crate::cli::command();
    for word in leaf.split(' ') {
        cmd = match cmd.find_subcommand(word) {
            Some(sub) => sub.clone(),
            None => panic!("{leaf} is not a command"),
        };
    }
    let arg = cmd.get_arguments().find(|a| a.get_id() == id);
    match arg.and_then(clap::Arg::get_long) {
        Some(long) => format!("--{long}"),
        None => panic!("`gea {leaf}` has no flag with id {id:?}"),
    }
}

/// Every refused leaf answers `--dry-run` with a usage error and touches nothing.
#[test]
fn every_refused_leaf_says_so_before_doing_anything() {
    for &crate::cmd::policy::Refused { leaf, why, .. } in crate::cmd::policy::DRY_RUN_REFUSED {
        let mut argv: Vec<std::ffi::OsString> = vec!["gea".into()];
        argv.extend(leaf.split(' ').map(Into::into));
        argv.extend(required_args(leaf));
        argv.push("--dry-run".into());
        let parsed = match Parsed::from_argv(&argv) {
            Ok(p) => p,
            Err(e) => panic!("{argv:?} does not parse: {e:?}"),
        };
        let mut globals = parsed.globals();
        let e = crate::cli::start(&mut globals, &parsed.leaf_path(), parsed.leaf())
            .expect_err("refused");
        assert_eq!(e.exit_code(), 2, "{leaf}");
        assert!(e.to_string().contains(why), "{leaf}: {e}");
    }
}

/// A refused leaf's exceptions (`browse -n`, `upgrade --check`) are reads: `--dry-run` takes
/// them, and the one classification calls them reads.
#[test]
fn every_exception_to_a_refusal_is_a_read_a_dry_run_takes() {
    use crate::cmd::policy::{DRY_RUN_REFUSED, Effect};
    let mut problems = Vec::new();
    for refused in DRY_RUN_REFUSED {
        for id in refused.unless {
            let mut argv: Vec<std::ffi::OsString> = vec!["gea".into()];
            argv.extend(refused.leaf.split(' ').map(Into::into));
            argv.extend(required_args(refused.leaf));
            argv.push(long_of(refused.leaf, id).into());
            argv.push("--dry-run".into());
            let parsed = match Parsed::from_argv(&argv) {
                Ok(p) => p,
                Err(e) => panic!("{argv:?} does not parse: {e:?}"),
            };
            let mut globals = parsed.globals();
            let leaf = parsed.leaf_path();
            if Effect::of(&leaf, parsed.leaf(), &globals) != Effect::ReadOnly {
                problems.push(format!("{argv:?}: not classified as a read"));
            }
            if let Err(e) = crate::cli::start(&mut globals, &leaf, parsed.leaf()) {
                problems.push(format!("{argv:?}: refused: {e}"));
            }
            crate::session::begin(&crate::global::GlobalOpts::default());
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A placeholder for every argument `leaf` requires, so clap accepts the line and the refusal
/// is what answers it.
fn required_args(leaf: &str) -> Vec<std::ffi::OsString> {
    let mut cmd = crate::cli::command();
    for word in leaf.split(' ') {
        cmd = match cmd.find_subcommand(word) {
            Some(sub) => sub.clone(),
            None => panic!("{leaf} is not a command"),
        };
    }
    let mut out = Vec::new();
    for arg in cmd.get_arguments().filter(|a| a.is_required_set()) {
        // A number where the argument takes one (`issue attachment download <NUMBER>`), as a
        // typed parser refuses `x`.
        let numeric =
            arg.get_value_names().is_some_and(|names| names.iter().any(|n| n == "NUMBER"));
        let value = arg.get_possible_values().first().map_or_else(
            || if numeric { "1".to_owned() } else { "x".to_owned() },
            |v| v.get_name().to_owned(),
        );
        match arg.get_long() {
            Some(long) => out.extend([format!("--{long}").into(), value.into()]),
            None => out.push(value.into()),
        }
    }
    out
}

/// The porcelain leaves, as `porcelain_inventory.rs` counts them.
fn porcelain_leaves() -> Vec<String> {
    crate::cli::leaf_paths(&crate::cli::command())
        .into_iter()
        .filter(|l| !matches!(l.split(' ').next(), Some("api" | "web" | "raw")))
        .collect()
}
