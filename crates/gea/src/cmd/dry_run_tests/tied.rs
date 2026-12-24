//! No command guesses which instance a repository is on.
//!
//! `raw` is not run here: its command line is parsed by `gea_raw` before the derive tree, and
//! `run_argv` never sees it. `tests/token_scope.rs` runs it, as the binary does, in such a
//! checkout.
//!
//! In a checkout whose SSH remote is on a hostname two saved instances share, the active one is
//! only one of them, and a repository looked up there may be somebody else's. Every command that
//! names a repository, taken from the checkout or given with `-R` and no host, has to stop
//! before it asks anything about it.

use std::sync::Arc;

use gitea_core::context::git::FakeGit;
use gitea_core::error::ErrorKind;

use super::{all_cases, transport};
use crate::cmd::support::testing::run_argv_withholding;
use crate::runtime::testing as seam;

/// A checkout that is on either instance.
fn tied() -> FakeGit {
    FakeGit::repo().with_branch("feature").with_remote("origin", "git@forge.test:o/r.git")
}

/// Command lines that name a repository through a path, or a typed `-R` read as it is, rather
/// than resolving one.
const PATHS: &[&[&str]] = &[
    &["api", "-X", "DELETE", "/api/v1/repos/o/r"],
    &["api", "repos/o/r/new-in-a-later-gitea"],
    &["api", "-X", "PUT", "user/starred/o/r"],
    &["api", "-X", "PUT", "teams/3/repos/o/r"],
    &["api", "repos/{owner}/{repo}/issues"],
    // A write that makes a repository, on the instance it is sent to.
    &["api", "-X", "POST", "orgs/acme/repos", "-f", "name=new"],
    &["api", "-X", "POST", "repos/migrate", "-f", "clone_addr=https://x.example/o/r.git"],
    // Reads that take a typed `-R` as it is, rather than resolving it.
    &["search", "issues", "bug", "-R", "o/r"],
    &["notification", "list", "-R", "o/r"],
    // Repositories named without their host for another purpose: a template, a label source, a
    // repository to make.
    &["repo", "create", "new", "--from-template", "o/r", "--private"],
    &["repo", "create", "o/new", "--private"],
    &["label", "clone", "o/r", "--org", "acme"],
    // A web page of a repository, spelled out or by placeholder.
    &["web", "POST", "o/r/projects/3/delete"],
    &["web", "{owner}/{repo}/settings"],
    // The API, reached through `gea web`, as `gea api` reaches it.
    &["web", "DELETE", "api/v1/repos/o/r"],
    &["web", "/api/v1/repos/o/r/issues"],
    // An owner's packages through the API, read or written, as the package commands refuse them.
    &["api", "packages/acme"],
    &["api", "-X", "DELETE", "packages/acme/generic/tool/1.0"],
    // A package registry's route names its owner, whose packages a guessed instance may not be.
    &["web", "DELETE", "api/packages/acme/generic/tool/1.0"],
    // The admin pages of repositories, as `admin repo` and `admin adopt` refuse them.
    &["web", "POST", "admin/repos/unadopted", "-f", "id=o/r", "-f", "action=adopt"],
    &["web", "/-/admin/repos"],
    // An owner's packages, named with `--owner` and no host.
    &["package", "delete", "tool", "--owner", "acme", "--type", "generic", "--all", "--yes"],
    &["package", "list", "acme"],
];

/// Whether `call` (`METHOD /path`) is about the repository these cases name (`o/r`), by id, or
/// an owner's packages: what a porcelain command must not ask a guessed instance.
fn names_a_repository(call: &str) -> bool {
    let (method, path) = call.split_once(' ').expect("METHOD PATH");
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    // A write that makes a repository (`POST /orgs/acme/repos`, `/repos/migrate`, a fork).
    let makes_one = method != "GET"
        && (path.ends_with("/repos") || path.ends_with("/forks") || path == "/repos/migrate");
    makes_one
        || path.contains("/o/r")
        || path.starts_with("/repositories/")
        || path.starts_with("/packages/")
        || path.contains("/unadopted/")
}

/// What `argv` asked for in a tied checkout, and how it ended: as a dry run, which asks what it
/// would read and withholds every write, so nothing here writes. The writes it withheld are
/// among what it asked for: one sent to a guessed instance is as wrong as a read.
fn asked(argv: &[&str], reads: &[(&str, &str)]) -> (Vec<String>, gitea_core::Result<()>) {
    seam::tie();
    let fake = Arc::new(transport(reads));
    let argv = [argv, &["--dry-run"]].concat();
    let (result, withheld) = run_argv_withholding(&argv, fake.clone(), tied);
    let mut calls: Vec<String> =
        fake.calls().into_iter().map(|c| format!("{} {}", c.method, c.path)).collect();
    for entry in withheld {
        if let gitea_core::dry_run::Withheld::Request(r) = entry {
            // The path of `https://forge.test/api/v1/…`, its query left out.
            let path = r.url.split_once("://").map_or(r.url.as_str(), |(_, rest)| rest);
            let path = path.find('/').map_or("/", |i| &path[i..]);
            let path = path.split(['?', '#']).next().unwrap_or_default();
            calls.push(format!("{} {path}", r.method));
        }
    }
    (calls, result)
}

/// Bug this prevents: a command that reaches the active instance with a repository it took
/// from the checkout, or was given with `-R` and no host, without asking whether that is where
/// the repository is: `repo delete o/r` deleted the other instance's namesake.
#[test]
fn no_command_asks_a_guessed_instance_for_a_repository() {
    // These act on a repository the active instance's own answer names (a stopwatch it is
    // running), which is that instance's, not a guess.
    const ITS_OWN: &[&str] = &["stopwatch stop", "stopwatch cancel --yes"];
    let mut wrong = Vec::new();
    for case in all_cases() {
        let said = case.argv.join(" ");
        if ITS_OWN.contains(&said.as_str()) {
            continue;
        }
        let (calls, _) = asked(case.argv, case.reads);
        if calls.iter().any(|c| names_a_repository(c)) {
            wrong.push(format!("{said}: {calls:?}"));
        }
        // The same with `-R` naming the repository without its host.
        if !case.argv.contains(&"-R") {
            let argv = [case.argv, &["-R", "o/r"]].concat();
            if crate::cli::Parsed::from_argv(
                &std::iter::once("gea")
                    .chain(argv.iter().copied())
                    .map(std::ffi::OsString::from)
                    .collect::<Vec<_>>(),
            )
            .is_ok()
            {
                let (calls, _) = asked(&argv, case.reads);
                if calls.iter().any(|c| names_a_repository(c)) {
                    wrong.push(format!("{said} -R o/r: {calls:?}"));
                }
            }
        }
    }
    for argv in PATHS {
        let (calls, result) = asked(argv, &[]);
        let refused =
            result.is_err_and(|e| matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. }));
        if !refused || !calls.is_empty() {
            wrong.push(format!("{}: not refused, {calls:?}", argv.join(" ")));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Bug this prevents: one org-, team- or user-scoped command after another (`team member add`,
/// `org edit`, `label --org`, a webhook or secret of an organization) writing to whichever
/// instance was active in a checkout whose remote may be on either of two, because only the
/// commands that resolve a repository were checked. Every command is refused there until
/// `--host` says which, but those that decide request by request (`api`, `raw`, `web`) or name
/// nobody (`nodeinfo`), and those that build no client at all.
#[test]
fn every_command_is_refused_on_a_guessed_instance() {
    const DECIDE_FOR_THEMSELVES: &[&str] = &["api", "raw", "web", "nodeinfo"];
    let mut wrong = Vec::new();
    for case in all_cases() {
        if DECIDE_FOR_THEMSELVES.contains(&case.argv[0]) {
            continue;
        }
        let (calls, result) = asked(case.argv, case.reads);
        let refused =
            result.is_err_and(|e| matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. }));
        if !refused && !calls.is_empty() {
            wrong.push(format!("{}: {calls:?}", case.argv.join(" ")));
        }
    }
    for argv in [
        &["team", "member", "add", "acme", "devs", "bob"][..],
        &["org", "edit", "acme", "--description", "d"],
        &["label", "list", "--org", "acme"],
        &["user", "view", "bob"],
    ] {
        let (calls, result) = asked(argv, &[]);
        let refused =
            result.is_err_and(|e| matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. }));
        if !refused || !calls.is_empty() {
            wrong.push(format!("{}: not refused, {calls:?}", argv.join(" ")));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Bug this prevents: `gea api` filling in its placeholders (`{branch}` from the checkout,
/// `{owner}` from resolution) for a request it then refused on a host only guessed, so a
/// placeholder's own failure was what was said. The request is judged as typed, first.
#[test]
fn api_refuses_a_guessed_host_before_filling_in_placeholders() {
    seam::tie();
    let fake = Arc::new(transport(&[]));
    let detached = || FakeGit::repo().with_remote("origin", "git@forge.test:o/r.git");
    let (result, _) =
        run_argv_withholding(&["api", "repos/x/y/branches/{branch}", "--dry-run"], fake, detached);
    assert!(
        result.as_ref().is_err_and(|e| matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. })),
        "{result:?}"
    );
}

/// Bug this prevents: `repo set-default` reading only a remote's first URL, so a remote whose
/// SSH fetch URL is on either instance but whose push URL names one plainly was refused as on
/// several. Every URL is read, as resolution reads them: one plain URL settles it.
#[test]
fn set_default_reads_every_url_of_a_remote() {
    seam::tie();
    let fake = Arc::new(transport(&[]));
    let split = || {
        FakeGit::repo().with_branch("feature").with_split_remote(
            "origin",
            "git@forge.test:o/r.git",
            "https://forge.test/o/r.git",
        )
    };
    let (result, _) =
        run_argv_withholding(&["repo", "set-default", "o/r", "--dry-run"], fake, split);
    assert!(
        !result.as_ref().is_err_and(|e| matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. })),
        "{result:?}"
    );
}

/// What names nobody's data (the instance's version and settings, the signed-in user) still
/// goes to the active instance, as it does anywhere.
#[test]
fn what_names_nobody_still_goes_to_the_active_instance() {
    for argv in
        [&["api", "user"][..], &["api", "version"], &["api", "settings/api"], &["api", "nodeinfo"]]
    {
        let (calls, result) = asked(argv, &[]);
        result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        assert!(!calls.is_empty(), "{argv:?}");
    }
    // Through `gea web` too: not refused for the guess (here it needs a web session instead).
    let (_, result) = asked(&["web", "api/v1/version"], &[]);
    assert!(
        !result.is_err_and(|e| matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. })),
        "web api/v1/version refused for the guess"
    );
}

/// Bug this prevents: one owner-scoped route after another (`orgs/{org}`, `admin/users`,
/// `user/settings/repos`) slipping past a route-by-route test of what names a repository or an
/// owner, and going to the guessed instance. Every operation the API has, through `gea api` and
/// as `gea raw` decides it, is refused there but the few that name nobody.
#[test]
fn every_api_operation_but_those_naming_nobody_is_refused() {
    let mut wrong = Vec::new();
    for op in gitea_client::meta::OPS {
        let path: String = op
            .path
            .split('/')
            .map(|s| if s.starts_with('{') { "x1" } else { s })
            .collect::<Vec<_>>()
            .join("/");
        let nobody = crate::api::names_nobody(op.method, &path);
        if nobody != crate::api::names_nobody(op.method, op.path) {
            wrong.push(format!("raw {} {}: decided otherwise than api", op.method, op.path));
        }
        let (calls, result) = asked(&["api", "-X", op.method, &path], &[]);
        let refused =
            result.is_err_and(|e| matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. }));
        if nobody == refused || (refused && !calls.is_empty()) {
            wrong.push(format!("api -X {} {path}: refused {refused}, {calls:?}", op.method));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Bug this prevents: the refusal of a guessed host taken before a command read its arguments,
/// so a host named in them (`repo clone HOST/x/y`, a pull request's URL on that instance)
/// settled nothing, and the command was refused though it named the instance. A host the
/// command line names settles the guess; without one, the same command is refused.
#[test]
fn a_host_named_in_an_argument_settles_a_guessed_host() {
    let refused = |r: &gitea_core::Result<()>| {
        r.as_ref().is_err_and(|e| matches!(e.kind(), ErrorKind::RemoteOnSeveralHosts { .. }))
    };
    for argv in [
        &["repo", "clone", "forge.test/x/y"][..],
        &["pr", "view", "https://forge.test/o/r/pulls/1"],
        &["repo", "view", "forge.test/o/r"],
        &["label", "clone", "forge.test/o/r", "--org", "acme"],
    ] {
        let (_, result) = asked(argv, &[]);
        assert!(!refused(&result), "{argv:?}: {result:?}");
    }
    for argv in [&["repo", "clone", "x/y"][..], &["pr", "view", "1"], &["repo", "view", "o/r"]] {
        let (_, result) = asked(argv, &[]);
        assert!(refused(&result), "{argv:?}: {result:?}");
    }
    // Bug this prevents: a target wrapped in a type of its own (`ci`'s pull request, commit or
    // branch; `repo rename`'s positionals, parsed by the command) not seen, so naming the
    // instance there settled nothing. Neither is refused for the guess, whichever instance it
    // names (the command's own check then compares it with the one in use).
    for argv in [
        &["ci", "https://forge.test/o/r/pulls/1"][..],
        &["ci", "https://forge.test:8443/o/r/pulls/1"],
        &["repo", "rename", "forge.test/o/r", "new"],
        &["repo", "rename", "forge.test:8443/o/r", "new"],
        // A pull request's or a comment's URL, read by the command itself from its text.
        &["pr", "reply", "https://forge.test/o/r/pulls/1#issuecomment-5", "-b", "ok"],
        &["pr", "resolve", "https://forge.test/o/r/pulls/1#issuecomment-5"],
    ] {
        let (_, result) = asked(argv, &[]);
        assert!(!refused(&result), "{argv:?}: {result:?}");
    }
    // Bug this prevents: a command whose target named the host in use (`repo create HOST/o/new`)
    // refused again for a second repository it names without one (`--from-template o/t`), the
    // host already settled for the run.
    let (_, result) =
        asked(&["repo", "create", "forge.test/o/new", "--from-template", "o/t", "--private"], &[]);
    assert!(!refused(&result), "{result:?}");
    // Bug this prevents: free text that happens to hold an instance's address (a website, a
    // description, a body) taken for the command naming that instance. Only a target does.
    for argv in [
        &["org", "edit", "acme", "--website", "https://forge.test/acme"][..],
        &["issue", "create", "--title", "t", "--body", "see https://forge.test/o/r/issues/1"],
    ] {
        let (calls, result) = asked(argv, &[]);
        assert!(refused(&result) && calls.is_empty(), "{argv:?}: {result:?} {calls:?}");
    }
    // The other instance, named so, is never reached through the one in use: the command's own
    // check of the host it names stops it before anything is asked.
    for argv in [
        &["repo", "clone", "forge.test:8443/x/y"][..],
        &["pr", "view", "https://forge.test:8443/o/r/pulls/1"],
        &["repo", "view", "forge.test:8443/o/r"],
    ] {
        let (calls, result) = asked(argv, &[]);
        assert!(result.is_err() && calls.is_empty(), "{argv:?}: {result:?} {calls:?}");
    }
}
