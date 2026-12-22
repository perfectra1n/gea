//! `gea commit`, whole command lines against a fake server.

use std::sync::Arc;

use gitea_core::context::git::FakeGit;
use gitea_core::error::{CheckSubject, ErrorKind};
use gitea_core::http::FakeTransport;
use gitea_core::http::transport::Canned;

use crate::cmd::support::testing as t;

const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";
const PARENT: &str = "0123456789abcdef0123456789abcdef01234567";

fn commit_json() -> String {
    format!(
        r#"{{"sha":"{SHA}","html_url":"https://forge.test/o/r/commit/{SHA}","created":"2026-01-02T03:04:05Z","author":{{"login":"alice"}},"commit":{{"message":"Add the thing\n\nWhy it matters.","author":{{"name":"Alice","email":"alice@example.org","date":"2026-01-02T03:04:05Z"}},"committer":{{"name":"Alice","email":"alice@example.org"}},"verification":{{"verified":false,"reason":"gpg.error.not_signed_commit","signature":""}}}},"parents":[{{"sha":"{PARENT}"}}],"stats":{{"additions":3,"deletions":1,"total":4}},"files":[{{"filename":"src/a.rs","status":"modified"}}]}}"#
    )
}

/// [`commit_json`] without its date: a list shows it as "N months ago", which no snapshot can pin.
fn listed_json() -> String {
    commit_json().replace(r#""created":"2026-01-02T03:04:05Z","#, "")
}

fn status_json(states: &[(&str, &str)]) -> String {
    let statuses: Vec<String> = states
        .iter()
        .enumerate()
        .map(|(i, (ctx, st))| {
            format!(
                r#"{{"id":{i},"context":"{ctx}","status":"{st}","target_url":"https://ci.test/{ctx}"}}"#
            )
        })
        .collect();
    format!(r#"{{"sha":"{SHA}","state":"","statuses":[{}]}}"#, statuses.join(","))
}

/// A server knowing `main`, `feature` and the commit `SHA`.
fn server(status: &str) -> FakeTransport {
    let commit = commit_json();
    let one = Canned::json(200, commit.clone());
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/settings/api",
        Canned::json(200, r#"{"max_response_items":50}"#),
    );
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/commits", move |c| {
        t::paged(c, &format!("[{}]", listed_json()))
    });
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/empty/commits", |c| t::paged(c, "[]"));
    let fake = t::on(fake, "GET", &format!("/api/v1/repos/o/r/git/commits/{SHA}"), one.clone());
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/git/commits/main", one.clone());
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/git/commits/f36d1a7", one);
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/git/commits/nope",
        Canned::json(
            404,
            r#"{"message":"object does not exist","url":"https://git.example.org/api/swagger"}"#,
        ),
    );
    let fake = t::on(
        fake,
        "GET",
        &format!("/api/v1/repos/o/r/git/commits/{SHA}.diff"),
        Canned::text(200, "diff --git a/x b/x\n+contents\x1b]0;owned\x07\n"),
    );
    let fake = t::on(
        fake,
        "GET",
        &format!("/api/v1/repos/o/r/git/commits/{SHA}.patch"),
        // A form feed, and `\xe9` (Latin-1 `é`), which is not UTF-8 on its own.
        Canned::bytes(
            200,
            "text/plain",
            &b"From f36d1a7 Mon Sep 17 00:00:00 2001\n+\x0cpage\n+caf\xe9\n"[..],
        ),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/feature",
        Canned::json(200, format!(r#"{{"name":"feature","commit":{{"id":"{SHA}"}}}}"#)),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r",
        Canned::json(200, r#"{"full_name":"o/r","default_branch":"feature"}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/compare/main...feature",
        Canned::json(200, format!(r#"{{"total_commits":1,"commits":[{}]}}"#, listed_json())),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/compare/feature...main",
        Canned::json(200, r#"{"total_commits":0,"commits":[]}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        &format!("/api/v1/repos/o/r/commits/{SHA}/status"),
        Canned::json(200, status.to_owned()),
    );
    t::on(
        fake,
        "GET",
        &format!("/api/v1/repos/o/r/commits/{SHA}/pull"),
        Canned::json(
            200,
            r#"{"number":5,"title":"Add the thing","state":"closed","merged":true,"user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature"},"base":{"ref":"main","label":"main"}}"#,
        ),
    )
}

fn fake(status: &str) -> Arc<FakeTransport> {
    Arc::new(server(status))
}

fn green() -> String {
    status_json(&[("ci/build", "success")])
}

/// Outside any checkout: the repository comes from `-R`.
fn outside() -> FakeGit {
    FakeGit::not_a_repo()
}

fn query_of(fake: &FakeTransport, path: &str) -> String {
    let calls = t::calls(fake, "GET", path);
    calls.first().map(|c| c.query.clone()).unwrap_or_else(|| panic!("no GET {path}"))
}

#[test]
fn list_sends_ref_path_and_not_and_skips_costly_fields() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(
        &["commit", "list", "f36d1a7", "--path", "src", "--not", "main"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    let q = query_of(&fake, "/api/v1/repos/o/r/commits");
    for want in
        ["sha=f36d1a7", "path=src", "not=main", "stat=false", "files=false", "verification=false"]
    {
        assert!(q.contains(want), "{want} missing from {q}");
    }
}

#[test]
fn list_json_files_asks_for_files() {
    let fake = fake(&green());
    let (result, _) =
        t::run_captured(&["commit", "list", "--json", "sha,files"], fake.clone(), t::checkout);
    result.unwrap();
    let q = query_of(&fake, "/api/v1/repos/o/r/commits");
    assert!(q.contains("files=true") && q.contains("stat=false"), "{q}");
}

#[test]
fn list_without_ref_in_a_checkout_uses_the_current_branch() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(&["commit", "list"], fake.clone(), t::checkout);
    result.unwrap();
    assert!(query_of(&fake, "/api/v1/repos/o/r/commits").contains("sha=feature"));
}

#[test]
fn list_without_ref_outside_a_checkout_uses_the_server_default() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(&["commit", "list", "-R", "o/r"], fake.clone(), outside);
    result.unwrap();
    let q = query_of(&fake, "/api/v1/repos/o/r/commits");
    assert!(!q.contains("sha="), "{q}");
}

/// **D1, one table for every verb.** No REF in a checkout is the server's tip of the current
/// branch; a REF is resolved by the server; outside a checkout (or for `-R`) it is the default
/// branch's tip. `gea ci`'s "here" is the same rule (`support::resolve::here`).
#[test]
fn every_verb_resolves_no_ref_the_same_way() {
    type Git = fn() -> FakeGit;
    let cases: &[(&[&str], Git, &str)] = &[
        (&["commit", "view"], t::checkout, "/api/v1/repos/o/r/branches/feature"),
        (&["commit", "diff"], t::checkout, "/api/v1/repos/o/r/branches/feature"),
        (&["commit", "status"], t::checkout, "/api/v1/repos/o/r/branches/feature"),
        (&["commit", "view", "-R", "o/r"], outside, "/api/v1/repos/o/r"),
        (&["commit", "status", "-R", "o/r"], outside, "/api/v1/repos/o/r"),
        (&["commit", "view", "main"], t::checkout, "/api/v1/repos/o/r/git/commits/main"),
        (&["commit", "status", "main"], t::checkout, "/api/v1/repos/o/r/git/commits/main"),
    ];
    for (argv, git, asked) in cases {
        let fake = fake(&green());
        let (result, _) = t::run_captured(argv, fake.clone(), *git);
        result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        assert!(!t::calls(&fake, "GET", asked).is_empty(), "{argv:?}: {:?}", t::requests(&fake));
    }
}

#[test]
fn view_requests_files_stat_and_verification() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(&["commit", "view", "main"], fake.clone(), t::checkout);
    result.unwrap();
    let q = query_of(&fake, "/api/v1/repos/o/r/git/commits/main");
    assert!(q.contains("files=true") && q.contains("stat=true") && q.contains("verification=true"));
    // One request for a typed REF: the view's own lookup resolves it.
    assert_eq!(t::requests(&fake), ["GET /api/v1/repos/o/r/git/commits/main"]);
}

#[test]
fn view_of_an_unknown_ref_is_not_found_naming_it() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(&["commit", "view", "nope"], fake, t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5);
    assert!(err.answered_not_found(), "{err}");
}

#[test]
fn diff_patch_requests_the_patch_route() {
    let fake = fake(&green());
    let buf = crate::output::capture::install();
    let argv = ["commit", "diff", SHA, "--patch", "--allow-escape-sequences"];
    let result = t::run_argv(&argv, fake.clone(), t::checkout);
    crate::output::capture::release();
    result.unwrap();
    // Asked for, a patch is the server's bytes: no caret notation for the form feed, and no
    // U+FFFD for the Latin-1 byte, either of which makes `git am` reject it.
    assert_eq!(buf.bytes(), b"From f36d1a7 Mon Sep 17 00:00:00 2001\n+\x0cpage\n+caf\xe9\n");
    assert_eq!(
        t::calls(&fake, "GET", &format!("/api/v1/repos/o/r/git/commits/{SHA}.patch")).len(),
        1
    );
}

/// **Security.** A patch in a pipe is defanged like a diff: `| cat` or `| less -r` ends on a
/// terminal, and the patch is text its author chose.
#[test]
fn a_piped_patch_is_defanged() {
    let fake = fake(&green());
    let (result, out) = t::run_captured(&["commit", "diff", SHA, "--patch"], fake, t::checkout);
    result.unwrap();
    assert!(out.contains("^L") && !out.contains('\x0c'), "{out:?}");
}

/// The same defence as `pr diff`: a commit's diff is text its author chose.
#[test]
fn diff_defangs_escape_sequences() {
    let fake = fake(&green());
    let (result, out) = t::run_captured(&["commit", "diff", SHA], fake.clone(), t::checkout);
    result.unwrap();
    assert!(!out.contains('\x1b') && out.contains("^["), "{out:?}");
    let (result, raw) =
        t::run_captured(&["commit", "diff", SHA, "--allow-escape-sequences"], fake, t::checkout);
    result.unwrap();
    assert!(raw.contains('\x1b'), "{raw:?}");
}

#[test]
fn compare_accepts_three_dots_and_two_positionals() {
    use super::compare::CompareSpec;
    let three = CompareSpec::parse(&["main...feat/x".to_owned()]).unwrap();
    let two = CompareSpec::parse(&["main".to_owned(), "feat/x".to_owned()]).unwrap();
    assert_eq!(three, two);
    assert_eq!(three.basehead(), "main...feat/x");
    // A fork's ref, as Gitea's compare takes it; only HEAD may name one.
    for fork in ["alice:fix", "alice/proj:fix"] {
        let spec = CompareSpec::parse(&[format!("main...{fork}")]).unwrap();
        assert_eq!(spec.basehead(), format!("main...{fork}"));
    }
    for bad in ["alice:fix...main", "main...:fix", "main...a/b/c:fix", "main...alice:"] {
        assert!(CompareSpec::parse(&[bad.to_owned()]).is_err(), "{bad}");
    }
}

#[test]
fn compare_refuses_two_dots_before_any_request() {
    let fake = fake(&green());
    let (result, _) =
        t::run_captured(&["commit", "compare", "main..feature"], fake.clone(), t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("BASE...HEAD"), "{err}");
    assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
    for bad in [
        &["a...-x"][..],
        &["main"][..],
        &["...b"][..],
        &["a...b...c"][..],
        &["a..b...c"][..],
        &["a", "b..c"][..],
        &["a..b", "c"][..],
        // Four or more dots split as `a...` and `.b`: a ref git would refuse, not a 404 later.
        &["main....feature"][..],
        &["main...."][..],
    ] {
        let refs: Vec<String> = bad.iter().map(ToString::to_string).collect();
        assert!(super::compare::CompareSpec::parse(&refs).is_err(), "{bad:?}");
    }
}

#[test]
fn commit_status_pending_exits_eight_and_names_commit_status() {
    let fake = fake(&status_json(&[("ci/build", "pending"), ("lint", "success")]));
    let (result, _) = t::run_captured(&["commit", "status", "main"], fake, t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 8);
    let ErrorKind::ChecksPending { subject, .. } = err.kind() else { panic!("{err:?}") };
    assert!(matches!(subject, CheckSubject::Commit { rev, .. } if rev == "main"), "{subject:?}");
    let text = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
    assert!(text.contains("gea commit status main"), "{text}");
}

#[test]
fn commit_status_failed_exits_one() {
    let fake = fake(&status_json(&[("ci/build", "failure"), ("lint", "pending")]));
    let (result, _) = t::run_captured(&["commit", "status", "main"], fake, t::checkout);
    assert_eq!(result.unwrap_err().exit_code(), 1);
}

#[test]
fn commit_status_with_no_statuses_exits_zero_with_a_note() {
    let fake = fake(&status_json(&[]));
    let (result, out) = t::run_captured(&["commit", "status", "main"], fake, t::checkout);
    result.unwrap();
    assert_eq!(out, "", "no checks prints no table");
}

/// Here, the subject is the full SHA, so the advice can be typed back, and still names this
/// commit after a later one shares its short id.
#[test]
fn commit_status_here_names_the_full_sha() {
    let fake = fake(&status_json(&[("ci/build", "pending")]));
    let (result, _) = t::run_captured(&["commit", "status"], fake, t::checkout);
    let err = result.unwrap_err();
    let ErrorKind::ChecksPending { subject, .. } = err.kind() else { panic!("{err:?}") };
    assert!(matches!(subject, CheckSubject::Commit { rev, .. } if rev == SHA), "{subject:?}");
}

#[test]
fn commit_status_json_is_the_combined_status_and_keeps_the_exit_code() {
    let fake = fake(&status_json(&[("ci/build", "failure")]));
    let (result, out) =
        t::run_captured(&["commit", "status", "main", "--json", "sha,statuses"], fake, t::checkout);
    assert_eq!(result.unwrap_err().exit_code(), 1);
    let doc: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(doc["sha"], SHA);
    assert_eq!(doc["statuses"][0]["context"], "ci/build");
}

fn expanding_checkout() -> FakeGit {
    t::checkout().with_response(
        gitea_core::context::git::GitOutput::success().with_stdout(format!("{SHA}\n")),
    )
}

#[test]
fn commit_pr_expands_a_short_sha_before_asking() {
    let fake = fake(&green());
    let (result, _) = t::run_captured(
        &["commit", "pr", "f36d1a7", "--json", "number"],
        fake.clone(),
        expanding_checkout,
    );
    result.unwrap();
    assert_eq!(t::requests(&fake), [format!("GET /api/v1/repos/o/r/commits/{SHA}/pull")]);
}

#[test]
fn commit_pr_404_keeps_not_found_and_adds_the_hint() {
    let fake = t::on(
        server(&green()),
        "GET",
        &format!("/api/v1/repos/o/r/git/commits/{PARENT}"),
        Canned::json(200, format!(r#"{{"sha":"{PARENT}"}}"#)),
    );
    let fake = Arc::new(t::on(
        fake,
        "GET",
        &format!("/api/v1/repos/o/r/commits/{PARENT}/pull"),
        Canned::json(
            404,
            r#"{"message":"pull request does not exist","url":"https://git.example.org/api/swagger"}"#,
        ),
    ));
    let (result, _) = t::run_captured(&["commit", "pr", PARENT], fake, t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5);
    let text = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        joined.contains(&format!("gea commit view {PARENT} --host forge.test -R o/r")),
        "{text}"
    );
    assert!(text.contains("pull request 0123456"), "names the pull request asked for: {text}");
}

/// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
#[test]
fn every_leaf_in_every_output_mode() {
    let fake = fake(&status_json(&[("ci/build", "success"), ("lint", "skipped")]));
    let runs: &[&[&str]] = &[
        &["commit", "list"],
        &["commit", "list", "--json", "sha"],
        &["commit", "list", "--jq", ".[].sha"],
        &["commit", "list", "--json"],
        &["commit", "list", "-R", "o/empty"],
        &["commit", "list", "-R", "o/empty", "--json", "sha"],
        &["commit", "view", "main"],
        &["commit", "view", "main", "--json", "sha,stats"],
        &["commit", "view", "main", "--jq", ".files[].filename"],
        &["commit", "view", "--json"],
        &["commit", "diff", SHA],
        &["commit", "compare", "main...feature"],
        &["commit", "compare", "main", "feature", "--json", "total_commits"],
        &["commit", "compare", "feature...main"],
        &["commit", "compare", "a...b", "--json"],
        &["commit", "status", "main"],
        &["commit", "status", "main", "--json", "state,sha"],
        &["commit", "status", "--json"],
        &["commit", "pr", SHA],
        &["commit", "pr", SHA, "--json", "number,merged"],
        &["commit", "pr", SHA, "--json"],
    ];
    insta::assert_snapshot!(t::output_report(runs, &fake, t::checkout));

    let (printed, saved) = t::printed_and_saved(&["commit", "view", "main"], &fake, t::checkout);
    assert_eq!(printed, saved);
}

fn unpushed_checkout() -> FakeGit {
    FakeGit::repo().with_branch("local-only").with_remote("origin", "https://forge.test/o/r.git")
}

/// "Here" is the same for every verb: a branch the server does not have is not found, not an
/// empty list or the default branch's history.
#[test]
fn list_of_an_unpushed_branch_is_branch_not_found() {
    let fake = Arc::new(t::on(
        server(&green()),
        "GET",
        "/api/v1/repos/o/r/branches/local-only",
        Canned::json(
            404,
            r#"{"message":"branch does not exist","url":"https://git.example.org/api/swagger"}"#,
        ),
    ));
    let (result, _) = t::run_captured(&["commit", "list"], fake.clone(), unpushed_checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5);
    assert!(err.to_string().contains("local-only"), "{err}");
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/commits").is_empty());
}

/// **Security.** A commit's author name and subject are whatever the committer typed; an escape
/// sequence in either must reach the terminal as caret notation, in the list and in the view.
#[test]
fn author_names_and_subjects_are_defanged() {
    let hostile = commit_json()
        .replace(r#""login":"alice""#, r#""login":"""#)
        .replace(r#""name":"Alice""#, r#""name":"Al\u001b]0;owned\u0007ice""#)
        .replace("Add the thing", "Add\\u001b[2J the thing");
    let fake = t::on_fn(server(&green()), "GET", "/api/v1/repos/o/hostile/commits", {
        let hostile = hostile.clone();
        move |c| t::paged(c, &format!("[{hostile}]"))
    });
    let fake = Arc::new(t::on(
        fake,
        "GET",
        "/api/v1/repos/o/hostile/git/commits/main",
        Canned::json(200, hostile),
    ));
    for argv in [
        &["commit", "list", "-R", "o/hostile"][..],
        &["commit", "view", "main", "-R", "o/hostile"][..],
    ] {
        let (result, out) = t::run_captured(argv, fake.clone(), t::checkout);
        result.unwrap();
        assert!(!out.contains('\x1b') && !out.contains('\x07'), "{argv:?}: {out:?}");
        assert!(out.contains("Al^[]0;owned^Gice"), "{argv:?}: {out:?}");
    }
}

fn detached_at(sha: &str) -> FakeGit {
    FakeGit::repo().with_remote("origin", "https://forge.test/o/r.git").with_response(
        gitea_core::context::git::GitOutput::success().with_stdout(format!("{sha}\n")),
    )
}

fn detached_pushed() -> FakeGit {
    detached_at(SHA)
}

fn detached_unpushed() -> FakeGit {
    detached_at(PARENT)
}

/// A detached HEAD the server has is checked like any other commit.
#[test]
fn commit_status_on_a_pushed_detached_head_reads_its_checks() {
    let fake = fake(&status_json(&[("ci/build", "pending")]));
    let (result, _) = t::run_captured(&["commit", "status"], fake.clone(), detached_pushed);
    assert_eq!(result.unwrap_err().exit_code(), 8);
    assert!(!t::calls(&fake, "GET", &format!("/api/v1/repos/o/r/git/commits/{SHA}")).is_empty());
}

/// **Review: never exit 0 for an unpushed commit.** The status route answers an unknown commit
/// with "no checks"; a detached HEAD the server lacks is commit-not-found, exit 5, and its checks
/// are never asked for.
#[test]
fn commit_status_on_an_unpushed_detached_head_is_not_found() {
    let fake = Arc::new(t::on(
        server(&green()),
        "GET",
        &format!("/api/v1/repos/o/r/git/commits/{PARENT}"),
        Canned::json(
            404,
            r#"{"message":"object does not exist","url":"https://git.example.org/api/swagger"}"#,
        ),
    ));
    let (result, _) = t::run_captured(&["commit", "status"], fake.clone(), detached_unpushed);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5, "{err}");
    let text = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
    assert!(text.contains("push it"), "{text}");
    assert!(
        t::calls(&fake, "GET", &format!("/api/v1/repos/o/r/commits/{PARENT}/status")).is_empty()
    );
}

/// An unpushed detached HEAD is not found for `commit list` either, rather than listing from a
/// commit the server lacks.
#[test]
fn commit_list_on_an_unpushed_detached_head_is_not_found() {
    let fake = Arc::new(t::on(
        server(&green()),
        "GET",
        &format!("/api/v1/repos/o/r/git/commits/{PARENT}"),
        Canned::json(
            404,
            r#"{"message":"object does not exist","url":"https://git.example.org/api/swagger"}"#,
        ),
    ));
    let (result, _) = t::run_captured(&["commit", "list"], fake.clone(), detached_unpushed);
    assert_eq!(result.unwrap_err().exit_code(), 5);
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/commits").is_empty());
}

/// An author name with a newline and tabs does not forge a row or columns of `commit list`'s TSV.
#[test]
fn a_subject_cannot_forge_a_row() {
    let forged = listed_json()
        .replace(r#""login":"alice""#, r#""login":"""#)
        .replace(r#""name":"Alice""#, r#""name":"Al\nf00\tforged\tx""#);
    let fake =
        Arc::new(t::on_fn(server(&green()), "GET", "/api/v1/repos/o/forged/commits", move |c| {
            t::paged(c, &format!("[{forged}]"))
        }));
    let (result, out) = t::run_captured(&["commit", "list", "-R", "o/forged"], fake, t::checkout);
    result.unwrap();
    assert_eq!(out.lines().count(), 1, "{out:?}");
    assert!(out.contains("Al f00 forged x"), "{out:?}");
}

/// A server that has no `nope` or `gone` and answers a comparison naming one with a 404.
fn missing_refs() -> Arc<FakeTransport> {
    let gone = || {
        Canned::json(
            404,
            r#"{"message":"object does not exist","url":"https://git.example.org/api/swagger"}"#,
        )
    };
    let fake = t::on(server(&green()), "GET", "/api/v1/repos/o/r/git/commits/nope", gone());
    let fake = t::on(fake, "GET", "/api/v1/repos/o/r/git/commits/gone", gone());
    Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r/compare/main...gone", gone()))
}

/// Bug this prevents: `gea commit list main --not mian` reaching `git rev-list` on the server,
/// which answers an unknown ref with a 500, or a 404 blamed on `main`. The `--not` ref is looked
/// up first and named as typed, before the list is asked for.
#[test]
fn list_names_a_missing_not_ref_before_listing() {
    let fake = missing_refs();
    let (result, _) =
        t::run_captured(&["commit", "list", "main", "--not", "nope"], fake.clone(), t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5, "{err}");
    assert!(err.to_string().contains("nope"), "{err}");
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/commits").is_empty());
}

/// The history page has no `--not`: refused before any request, rather than dropped silently.
#[test]
fn list_web_refuses_not() {
    let fake = fake(&green());
    let (result, _) =
        t::run_captured(&["commit", "list", "-w", "--not", "main"], fake.clone(), t::checkout);
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
}

/// Bug this prevents: `gea commit compare main...gone` reporting the comparison as missing
/// rather than which side of it is.
#[test]
fn compare_names_the_missing_side() {
    let (result, _) =
        t::run_captured(&["commit", "compare", "main...gone"], missing_refs(), t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5, "{err}");
    assert!(err.to_string().contains("gone"), "{err}");
    assert!(!err.to_string().contains("main...gone"), "{err}");
}

/// `commit diff` takes `pr diff`'s filters and summaries: one `diff_view`, two leaves.
#[test]
fn commit_diff_takes_the_same_filters() {
    let fake = fake(&green());
    let (result, out) =
        t::run_captured(&["commit", "diff", SHA, "--name-status"], fake.clone(), t::checkout);
    result.unwrap();
    assert_eq!(out, "M\tx\n");
    let (result, out) =
        t::run_captured(&["commit", "diff", SHA, "--exclude", "x"], fake.clone(), t::checkout);
    result.unwrap();
    assert_eq!(out, "", "the only file is excluded");
    let err = crate::cli::command()
        .try_get_matches_from(["gea", "commit", "diff", SHA, "--patch", "--stat"])
        .expect_err("a patch has no per-file summary");
    assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
}

/// Bug this prevents: `commit status <sha> -R typo/repo` exiting 0 as "no checks", a 404 for a
/// repository that does not exist read as a commit with no CI. The commit is read first, so a
/// repository that is not there fails before any status is asked for; only a repository known
/// to exist reads a 404 for its statuses as none.
#[test]
fn a_status_in_a_repository_that_does_not_exist_fails() {
    let fake = Arc::new(t::transport().fallback(Canned::json(
        404,
        r#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
    )));
    let (result, _) =
        t::run_captured(&["commit", "status", SHA, "-R", "typo/repo"], fake.clone(), t::checkout);
    let err = result.expect_err("no such repository");
    assert_ne!(err.exit_code(), 0);
    assert!(
        fake.calls().iter().all(|c| !c.path.ends_with("/status")),
        "no status is asked for: {:?}",
        fake.calls()
    );
}

/// Bug this prevents: a commit subject in Persian, or with an emoji sequence, listed with its
/// joiners escaped, because the row treated every cell as a name. A subject, an author's name,
/// a tag message, a key's title and a badge's description are prose; an SHA is a name.
#[test]
fn subjects_and_messages_are_prose() {
    let persian = "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}";
    let commit: gitea_model::Commit = serde_json::from_value(serde_json::json!({
        "sha": "0123456789abcdef0123456789abcdef01234567",
        "commit": {"message": format!("{persian}\n\nbody"), "author": {"name": persian}},
    }))
    .expect("a commit");
    let mut t = crate::output::Table::new(&crate::output::Term::tty(80));
    super::table(&mut t, std::slice::from_ref(&commit));
    let out = t.render_to_string();
    assert_eq!(out.matches(persian).count(), 2, "{out:?}");
}
