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
//! the real command tree must be a [`Case`], a `READS` entry in its group's file, or refused by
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
mod cases_issue_pr;
mod cases_misc;
mod cases_repo;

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
    FakeGit::repo().with_branch("feature").with_remote("origin", "https://forge.test/o/r.git")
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
        .collect()
}

/// Leaves that never write, so there is nothing for a dry run to withhold. Each group's file
/// lists its own.
fn all_reads() -> Vec<&'static str> {
    cases_issue_pr::READS
        .iter()
        .chain(cases_repo::READS)
        .chain(cases_actions::READS)
        .chain(cases_misc::READS)
        .copied()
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
    let fake = Arc::new(transport(case.reads));
    testing::install(Seam { transport: fake.clone(), git: case.git });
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

/// Every leaf a user can type is a write with a case, a read, or refused under `--dry-run`.
#[test]
fn every_porcelain_leaf_is_classified() {
    let cases: Vec<String> = all_cases()
        .iter()
        .map(|c| {
            let mut argv: Vec<std::ffi::OsString> = vec!["gea".into()];
            argv.extend(c.argv.iter().map(Into::into));
            match Parsed::from_argv(&argv) {
                Ok(p) => p.leaf_path(),
                Err(e) => panic!("`gea {}` does not parse: {e:?}", c.argv.join(" ")),
            }
        })
        .collect();
    let refused: Vec<&str> = crate::cmd::policy::DRY_RUN_REFUSED.iter().map(|(l, _)| *l).collect();
    let reads = all_reads();
    let mut problems = Vec::new();
    for leaf in porcelain_leaves() {
        let n = usize::from(cases.contains(&leaf))
            + usize::from(reads.contains(&leaf.as_str()))
            + usize::from(refused.contains(&leaf.as_str()));
        match n {
            1 => {}
            0 => problems
                .push(format!("{leaf}: not classified (add a Case, a READS entry, or a refusal)")),
            _ => problems.push(format!("{leaf}: classified more than once")),
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Every refused leaf answers `--dry-run` with a usage error and touches nothing.
#[test]
fn every_refused_leaf_says_so_before_doing_anything() {
    for (leaf, why) in crate::cmd::policy::DRY_RUN_REFUSED {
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
        let value = arg
            .get_possible_values()
            .first()
            .map_or_else(|| "x".to_owned(), |v| v.get_name().to_owned());
        match arg.get_long() {
            Some(long) => out.extend([format!("--{long}").into(), value.into()]),
            None => out.push(value.into()),
        }
    }
    out
}

/// The porcelain leaves, as `porcelain_inventory.rs` counts them.
fn porcelain_leaves() -> Vec<String> {
    let root = crate::cli::command();
    let mut out = Vec::new();
    for group in root.get_subcommands() {
        if matches!(group.get_name(), "api" | "web" | "raw" | "help") {
            continue;
        }
        collect(group, group.get_name().to_owned(), &mut out);
    }
    out
}

fn collect(cmd: &clap::Command, path: String, out: &mut Vec<String>) {
    let mut children = cmd.get_subcommands().filter(|c| c.get_name() != "help").peekable();
    if children.peek().is_none() {
        out.push(path);
        return;
    }
    for sub in children {
        collect(sub, format!("{path} {}", sub.get_name()), out);
    }
}
