//! `gea branch`, whole command lines against a fake server.

use std::sync::Arc;

use gitea_core::http::FakeTransport;
use gitea_core::http::transport::Canned;
use serde_json::json;

use crate::cmd::support::testing as t;

const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";

fn branch(name: &str, protected: bool) -> String {
    format!(
        r#"{{"name":"{name}","protected":{protected},"effective_branch_protection_name":"{}","required_approvals":{},"status_check_contexts":[],"user_can_push":true,"user_can_merge":true,"commit":{{"id":"{SHA}","message":"Add the thing\n\nbody","author":{{"name":"Alice"}}}}}}"#,
        if protected { name } else { "" },
        u8::from(protected)
    )
}

const MAIN_RULE: &str = r#"{"rule_name":"main","required_approvals":1,"enable_push":false,"enable_status_check":true,"status_check_contexts":["ci/build"],"push_whitelist_usernames":[],"push_whitelist_teams":[],"priority":1}"#;
const RELEASE_RULE: &str = r#"{"rule_name":"release/*","required_approvals":2,"enable_push":true,"enable_push_whitelist":true,"push_whitelist_usernames":["alice"],"push_whitelist_teams":["ops"],"status_check_contexts":[],"priority":2}"#;

/// A server whose `o/r` has `main` (default, protected by its own rule), `feature`, and
/// `release/1` (protected only by `release/*`).
fn server() -> FakeTransport {
    server_from(t::transport())
}

/// [`server`], on top of `fake`: a route `fake` already answers wins, so a test overrides one by
/// registering it first.
fn server_from(fake: FakeTransport) -> FakeTransport {
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/git/commits/v1.2",
        Canned::json(200, r#"{"sha":"f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed"}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/settings/api",
        Canned::json(200, r#"{"max_response_items":50}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r",
        Canned::json(200, r#"{"full_name":"o/r","default_branch":"main"}"#),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/empty",
        Canned::json(200, r#"{"full_name":"o/empty","default_branch":"main"}"#),
    );
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/branches", |c| {
        t::paged(c, &format!("[{},{}]", branch("main", true), branch("feature", false)))
    });
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/empty/branches", |c| t::paged(c, "[]"));
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", |c| t::paged(c, "[]"));
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/main",
        Canned::json(200, branch("main", true)),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/feature",
        Canned::json(200, branch("feature", false)),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/release%2F1",
        Canned::json(
            200,
            branch("release/1", true).replace(
                r#""effective_branch_protection_name":"release/1""#,
                r#""effective_branch_protection_name":"release/*""#,
            ),
        ),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branches/nope",
        Canned::json(
            404,
            r#"{"message":"branch does not exist","url":"https://git.example.org/api/swagger"}"#,
        ),
    );
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branch_protections",
        Canned::json(200, format!("[{MAIN_RULE},{RELEASE_RULE}]")),
    );
    let fake = t::on(
        fake,
        "POST",
        "/api/v1/repos/o/r/branches",
        Canned::json(201, branch("topic", false)),
    );
    let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/branches/feature", t::empty());
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/branches/feature", t::empty());
    let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/branch_protections/main", t::empty());
    let fake = t::on(
        fake,
        "POST",
        "/api/v1/repos/o/r/branch_protections",
        Canned::json(201, r#"{"rule_name":"feature","required_approvals":1,"enable_push":false}"#),
    );
    let fake = t::on(
        fake,
        "PATCH",
        "/api/v1/repos/o/r/branch_protections/main",
        Canned::json(200, MAIN_RULE),
    );
    t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"id":1,"login":"tester"}"#))
}

fn fake() -> Arc<FakeTransport> {
    Arc::new(server())
}

fn writes(fake: &FakeTransport) -> Vec<String> {
    t::requests(fake).into_iter().filter(|r| !r.starts_with("GET ")).collect()
}

fn run(argv: &[&str]) -> (gitea_core::Result<()>, String, Arc<FakeTransport>) {
    let fake = fake();
    let (result, out) = t::run_captured(argv, fake.clone(), t::checkout);
    (result, out, fake)
}

#[test]
fn list_marks_default_and_protected() {
    let (result, out, _) = run(&["branch", "list"]);
    result.unwrap();
    assert!(
        out.lines().any(|l| l.starts_with("main\t") && l.ends_with("default, protected")),
        "{out}"
    );
    assert!(out.lines().any(|l| l.starts_with("feature\t") && l.ends_with('\t')), "{out}");
}

#[test]
fn list_json_skips_the_repo_lookup() {
    let (result, _, fake) = run(&["branch", "list", "--json", "name"]);
    result.unwrap();
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r").is_empty(), "{:?}", t::requests(&fake));
}

#[test]
fn list_search_is_sent_as_q() {
    let (result, _, fake) = run(&["branch", "list", "-S", "rel"]);
    result.unwrap();
    assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/branches")[0].query.contains("q=rel"));
}

#[test]
fn view_defaults_to_the_current_branch() {
    let (result, out, fake) = run(&["branch", "view"]);
    result.unwrap();
    assert_eq!(t::requests(&fake), ["GET /api/v1/repos/o/r/branches/feature"]);
    assert!(out.contains("you can push\tyes"), "{out}");
}

#[test]
fn create_sends_old_ref_name_only_when_source_given() {
    let (result, _, fake) = run(&["branch", "create", "topic"]);
    result.unwrap();
    let body = t::body(&fake, "POST", "/api/v1/repos/o/r/branches");
    assert_eq!(body, json!({"new_branch_name": "topic"}));

    let (result, _, fake) = run(&["branch", "create", "topic", "-s", "v1.2"]);
    result.unwrap();
    let body = t::body(&fake, "POST", "/api/v1/repos/o/r/branches");
    assert_eq!(body, json!({"new_branch_name": "topic", "old_ref_name": "v1.2"}));
}

#[test]
fn create_refuses_a_name_git_would_refuse_before_any_request() {
    let argv: Vec<std::ffi::OsString> =
        ["gea", "branch", "create", "a..b"].iter().map(Into::into).collect();
    assert!(crate::cli::Parsed::from_argv(&argv).is_err(), "a..b is not a branch name");
}

#[test]
fn delete_refuses_the_default_branch_before_any_delete() {
    let (result, _, fake) = run(&["branch", "delete", "main", "--yes"]);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("default branch"), "{err}");
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

#[test]
fn delete_three_with_one_missing_deletes_nothing_and_exits_as_the_miss() {
    let (result, _, fake) = run(&["branch", "delete", "feature", "nope", "release/1", "--yes"]);
    let err = result.unwrap_err();
    // The failures share one code (a missing branch, 5), so the command exits with it.
    assert_eq!(err.exit_code(), 5);
    assert!(matches!(err.kind(), gitea_core::ErrorKind::TargetsFailed { .. }), "{err:?}");
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

/// Bug this prevents: `branch delete feature` deleting a branch open pull requests use, which
/// makes Gitea close every one of them: one stacked on it, and the one whose head it is. Refused
/// before anything is deleted, naming them; `--force` deletes it anyway.
#[test]
fn delete_refuses_a_branch_open_pull_requests_use_unless_forced() {
    let open = r#"[{"number":4,"state":"open","head":{"ref":"stacked","repo":{"full_name":"o/r"}},"base":{"ref":"feature"}},{"number":5,"state":"open","head":{"ref":"feature","repo":{"full_name":"o/r"}},"base":{"ref":"main"}},{"number":6,"state":"open","head":{"ref":"other","repo":{"full_name":"o/r"}},"base":{"ref":"main"}}]"#;
    let using = || {
        Arc::new(server_from(t::on_fn(t::transport(), "GET", "/api/v1/repos/o/r/pulls", |c| {
            t::paged(c, open)
        })))
    };
    let fake = using();
    let (result, _) =
        t::run_captured(&["branch", "delete", "feature", "--yes"], fake.clone(), t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2, "{err}");
    let said = err.to_string();
    assert!(said.contains("#4 (based on it), #5 (its head)"), "{said}");
    // The retarget names the one pull request and reaches this repository from anywhere.
    assert!(said.contains("`gea pr edit 4 --base BASE --host forge.test -R o/r`"), "{said}");
    t::assert_pasteable(&said);
    assert!(!said.contains("#6"), "{said}");
    assert!(said.contains("--force"), "{said}");
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));

    let fake = using();
    let (result, _) = t::run_captured(
        &["branch", "delete", "feature", "--yes", "--force"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/branches/feature"]);
}

/// `me/old`, the fork `me/new` (id 7) asked for by the name it had before a rename, a fork of
/// `p/mid` (a fork of `p/root`, whose other fork is `s/sib`): its branch `topic`, and its
/// network's open pull requests, `mid`, `root` and `sib`, each by a listing of its own.
fn renamed_fork(mid: &'static str, root: &'static str, sib: &'static str) -> Arc<FakeTransport> {
    renamed_fork_on(t::transport(), mid, root, sib)
}

/// [`renamed_fork`], on top of `fake`, whose routes win.
fn renamed_fork_on(
    fake: FakeTransport,
    mid: &'static str,
    root: &'static str,
    sib: &'static str,
) -> Arc<FakeTransport> {
    let me = r#"{"id":7,"full_name":"me/new","default_branch":"main","fork":true,"forks_count":0,"parent":{"id":2,"full_name":"p/mid"}}"#;
    let fake = t::on(fake, "GET", "/api/v1/repos/me/old", Canned::json(200, me));
    let fake = t::on(
        fake,
        "GET",
        "/api/v1/repos/me/old/branches/topic",
        Canned::json(200, branch("topic", false)),
    );
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/me/old/pulls", |c| t::paged(c, "[]"));
    let fake = t::on(fake, "DELETE", "/api/v1/repos/me/old/branches/topic", t::empty());
    let mid_repo = r#"{"id":2,"full_name":"p/mid","fork":true,"forks_count":1,"parent":{"id":1,"full_name":"p/root"}}"#;
    let fake = t::on(fake, "GET", "/api/v1/repos/p/mid", Canned::json(200, mid_repo));
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/p/mid/forks", |c| {
        t::paged(c, r#"[{"id":7,"full_name":"me/new","forks_count":0}]"#)
    });
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/p/mid/pulls", move |c| t::paged(c, mid));
    let root_repo = r#"{"id":1,"full_name":"p/root","forks_count":2}"#;
    let fake = t::on(fake, "GET", "/api/v1/repos/p/root", Canned::json(200, root_repo));
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/p/root/forks", |c| {
        t::paged(
            c,
            r#"[{"id":2,"full_name":"p/mid","forks_count":1},{"id":3,"full_name":"s/sib","forks_count":0}]"#,
        )
    });
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/p/root/pulls", move |c| t::paged(c, root));
    let fake = t::on_fn(fake, "GET", "/api/v1/repos/s/sib/pulls", move |c| t::paged(c, sib));
    Arc::new(server_from(fake))
}

/// An open pull request 9 from `me/new`'s `topic`, as its own base repository names it.
const FROM_RENAMED_FORK: &str = r#"[{"id":90,"number":9,"state":"open","head":{"ref":"topic","label":"me:topic","sha":"abc","repo_id":7,"repo":{"id":7,"full_name":"me/new"}},"base":{"ref":"main","sha":"def","repo_id":1,"repo":{"id":1,"full_name":"p/root"}}}]"#;

/// Bug this prevents: `branch delete topic -R me/old`, a fork asked for by its name before a
/// rename, deleting the branch an open pull request comes from, which Gitea then closes. Only
/// the direct parent was looked into, by the name typed; the whole fork network is (its parents
/// up to the root, and their forks), matching the head by the fork's id as read.
#[test]
fn delete_refuses_a_branch_a_pull_request_across_the_fork_network_comes_from() {
    let argv = ["branch", "delete", "topic", "--yes", "-R", "me/old"];
    for (fake, from) in [
        (renamed_fork(FROM_RENAMED_FORK, "[]", "[]"), "p/mid#9"),
        (renamed_fork("[]", FROM_RENAMED_FORK, "[]"), "p/root#9"),
        (renamed_fork("[]", "[]", FROM_RENAMED_FORK), "s/sib#9"),
    ] {
        let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
        let err = result.expect_err(from);
        assert!(err.to_string().contains(&format!("{from} (its head)")), "{err}");
        assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
    }
    let free = renamed_fork("[]", "[]", "[]");
    let (result, _) = t::run_captured(&argv, free.clone(), t::checkout);
    result.unwrap();
    assert_eq!(writes(&free), ["DELETE /api/v1/repos/me/old/branches/topic"]);
}

/// Bug this prevents: `branch delete topic next` walking the fork network once per branch,
/// every parent and every list of forks read again, and what could not be looked into said for
/// each. The network is read once, each branch is found in it, and the note is said once,
/// naming both.
#[test]
fn delete_walks_the_fork_network_once_for_all_its_branches() {
    let fake = || {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/me/old/branches/next",
            Canned::json(200, branch("next", false)),
        );
        let fake = t::on(fake, "DELETE", "/api/v1/repos/me/old/branches/next", t::empty());
        let boom = Canned::json(500, r#"{"message":"x"}"#);
        renamed_fork_on(t::on(fake, "GET", "/api/v1/repos/s/sib/pulls", boom), "[]", "[]", "[]")
    };
    let (one, both) = (fake(), fake());
    let (result, _) = t::run_captured(
        &["branch", "delete", "topic", "--yes", "-R", "me/old"],
        one.clone(),
        t::checkout,
    );
    result.unwrap();
    let argv = ["branch", "delete", "topic", "next", "--yes", "-R", "me/old"];
    let said = t::warnings(|| t::run_captured(&argv, both.clone(), t::checkout).0.unwrap());
    let said = said.join("\n");
    for path in [
        "/api/v1/repos/p/mid",
        "/api/v1/repos/p/root",
        "/api/v1/repos/p/mid/forks",
        "/api/v1/repos/p/root/forks",
        "/api/v1/repos/p/root/pulls",
        "/api/v1/repos/s/sib/pulls",
    ] {
        let calls = |f: &FakeTransport| t::calls(f, "GET", path).len();
        assert_eq!(calls(&both), calls(&one), "{path}, read once for both");
    }
    assert_eq!(said.matches("not looked into").count(), 1, "{said}");
    assert!(said.contains("from branches topic, next"), "{said}");
    assert_eq!(
        writes(&both),
        ["DELETE /api/v1/repos/me/old/branches/topic", "DELETE /api/v1/repos/me/old/branches/next"]
    );
}

/// Bug this prevents: the note about what the shared walk did not look into naming every
/// branch typed, a missing one too, whose network was never looked at; and one parent unread
/// for the first branch (a moment's server error) taken as unread for every later one. The note
/// names only the branches looked for, and a walk that left a parent unread is made again.
#[test]
fn delete_names_only_the_branches_looked_for_and_walks_again_after_an_unread_parent() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/me/old/branches/next",
        Canned::json(200, branch("next", false)),
    );
    let boom = Canned::json(500, r#"{"message":"x"}"#);
    let fake = t::on(fake, "GET", "/api/v1/repos/s/sib/pulls", boom);
    let fake = renamed_fork_on(fake, "[]", "[]", "[]");
    let argv = ["branch", "delete", "topic", "nope", "next", "--yes", "-R", "me/old"];
    let said = t::warnings(|| {
        let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
        assert!(result.is_err(), "nope is not there");
    });
    let said = said.join("\n");
    assert!(said.contains("from branches topic, next,"), "{said}");
    assert!(!said.contains("nope,") && !said.contains("next, nope"), "{said}");
    // Bug this prevents: "which deleting them would close" said of branches none of which was
    // deleted (the command refused them all).
    assert!(!said.contains("deleting them"), "{said}");

    // The root's open pull requests unread at first, read the next time.
    let reads = std::sync::atomic::AtomicUsize::new(0);
    let flaky = t::on_fn(t::transport(), "GET", "/api/v1/repos/p/root/pulls", move |c| match reads
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    {
        0 => Canned::json(500, r#"{"message":"x"}"#),
        _ => t::paged(c, "[]"),
    });
    let flaky = t::on(
        flaky,
        "GET",
        "/api/v1/repos/me/old/branches/next",
        Canned::json(200, branch("next", false)),
    );
    let boom = Canned::json(500, r#"{"message":"x"}"#);
    let flaky =
        renamed_fork_on(t::on(flaky, "GET", "/api/v1/repos/s/sib/pulls", boom), "[]", "[]", "[]");
    let argv = ["branch", "delete", "topic", "next", "--yes", "-R", "me/old"];
    let mut result = None;
    let said = t::warnings(|| result = Some(t::run_captured(&argv, flaky.clone(), t::checkout).0));
    // Bug this prevents: the notes of the walk made again said of every branch, or the first
    // walk's lost; and the same note said once for each walk. Each walk's are said with the
    // branches it was read for, and one the walks share once, naming the branches of both.
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("from branches topic, next,"), "{said:?}");
    assert!(said[0].contains("s/sib"), "{said:?}");
    let e = result.expect("ran").expect_err("topic is kept, its network unread");
    let gitea_core::ErrorKind::TargetsFailed { failed, .. } = e.kind() else { panic!("{e:?}") };
    let failed: Vec<&str> = failed.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(failed, ["topic"], "next was walked again, and is free");
}

/// Bug this prevents: `branch delete` failing outright in a repository whose pull requests are
/// turned off, where listing them is a 404. With no pull requests, none uses the branch.
#[test]
fn delete_works_where_pull_requests_are_turned_off() {
    let fake = Arc::new(server_from(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/pulls",
        Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#),
    )));
    let (result, _) =
        t::run_captured(&["branch", "delete", "feature", "--yes"], fake.clone(), t::checkout);
    result.unwrap();
    assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/branches/feature"]);
}

/// A list of pull requests that cannot be read (a server error) says nothing about who uses the
/// branch: nothing is deleted, rather than closing pull requests unseen.
#[test]
fn delete_refuses_when_the_pull_requests_cannot_be_read() {
    let fake = Arc::new(server_from(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/pulls",
        Canned::json(500, r#"{"message":"boom"}"#),
    )));
    let (result, _) =
        t::run_captured(&["branch", "delete", "feature", "--yes"], fake.clone(), t::checkout);
    assert!(result.is_err(), "refused");
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

#[test]
fn delete_needs_yes_without_a_terminal() {
    let (result, _, fake) = run(&["branch", "delete", "feature"]);
    let err = result.unwrap_err();
    assert!(err.to_string().contains("--yes"), "{err}");
    assert!(writes(&fake).is_empty());
}

#[test]
fn rename_patches_the_branch_with_its_new_name() {
    let (result, _, fake) = run(&["branch", "rename", "feature", "feature-2"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branches/feature"),
        json!({"name": "feature-2"})
    );
}

// --------------------------------------------------------------------------------- protect

#[test]
fn protect_new_rule_uses_d4_defaults() {
    let (result, _, fake) = run(&["branch", "protect", "feature"]);
    result.unwrap();
    insta::assert_json_snapshot!(t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections"), @r#"
    {
      "enable_push": false,
      "enable_push_whitelist": false,
      "enable_status_check": false,
      "required_approvals": 1,
      "rule_name": "feature"
    }
    "#);
}

/// Bug this prevents: refusing to protect a branch that does not exist yet. A rule is a pattern
/// Gitea applies to whatever branch is later pushed with that name, so a release branch can be
/// protected before it is cut.
#[test]
fn protect_a_branch_that_does_not_exist_yet() {
    let (result, _, fake) = run(&["branch", "protect", "nope"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections")["rule_name"],
        json!("nope")
    );
}

/// **Review focus: create-or-patch.** On an existing rule only the named field is sent.
#[test]
fn protect_existing_rule_patches_only_named_fields() {
    let (result, _, fake) = run(&["branch", "protect", "main", "--required-approvals", "2"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main"),
        json!({"required_approvals": 2})
    );
}

#[test]
fn add_and_remove_status_check_apply_to_the_current_set() {
    let (result, _, fake) = run(&[
        "branch",
        "protect",
        "main",
        "--add-status-check",
        "ci/test",
        "--remove-status-check",
        "ci/build",
    ]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main"),
        json!({"enable_status_check": true, "status_check_contexts": ["ci/test"]})
    );
}

#[test]
fn adding_a_pusher_turns_on_the_allow_list_with_me_resolved() {
    let (result, _, fake) = run(&["branch", "protect", "main", "--add-pusher", "@me"]);
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main"),
        json!({
            "enable_push": true,
            "enable_push_whitelist": true,
            "push_whitelist_usernames": ["tester"],
            "push_whitelist_teams": [],
        })
    );
}

#[test]
fn same_value_added_and_removed_is_refused_before_runtime() {
    let (result, _, fake) =
        run(&["branch", "protect", "main", "--add-pusher", "Alice", "--remove-pusher", "alice"]);
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert_eq!(fake.call_count(), 0);
}

/// A branch name with glob characters gets a rule for exactly that name.
#[test]
fn protect_branch_rule_name_escapes_globs() {
    let fake = Arc::new(t::on(
        server(),
        "GET",
        "/api/v1/repos/o/r/branches/feat%7Ba%2Cb%7D",
        Canned::json(200, branch("feat{a,b}", false)),
    ));
    let (result, _) =
        t::run_captured(&["branch", "protect", "feat{a,b}"], fake.clone(), t::checkout);
    result.unwrap();
    let body = t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections");
    assert_eq!(body["rule_name"], r"feat\{a,b\}");
}

#[test]
fn protect_already_protected_with_no_change_warns_and_sends_nothing() {
    let (result, out, fake) = run(&["branch", "protect", "main"]);
    result.unwrap();
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
    assert!(out.contains("rule\tmain"), "the rule is still shown: {out}");
}

#[test]
fn removing_from_a_rule_that_does_not_exist_is_refused_before_any_write() {
    let (result, _, fake) = run(&["branch", "protect", "feature", "--remove-status-check", "x"]);
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert!(writes(&fake).is_empty());
}

#[test]
fn a_team_on_a_user_owned_repository_is_refused_before_any_write() {
    let fake = t::on(
        server(),
        "GET",
        "/api/v1/orgs/o",
        Canned::json(
            404,
            r#"{"message":"org does not exist","url":"https://git.example.org/api/swagger"}"#,
        ),
    );
    let fake =
        Arc::new(t::on(fake, "GET", "/api/v1/users/o", Canned::json(200, r#"{"login":"o"}"#)));
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--add-pusher", "o/ops"],
        fake.clone(),
        t::checkout,
    );
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert!(writes(&fake).is_empty());
}

// ------------------------------------------------------------------------------- unprotect

#[test]
fn unprotect_pattern_covered_branch_names_the_covering_rule() {
    let (result, _, fake) = run(&["branch", "unprotect", "release/1", "--yes"]);
    let err = result.unwrap_err();
    let text = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
    // The note wraps; the command in it is whole once the lines are joined.
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(joined.contains("gea branch unprotect 'release/*' --host forge.test -R o/r"), "{text}");
    assert!(writes(&fake).is_empty());
}

#[test]
fn unprotect_two_with_one_missing_deletes_nothing() {
    let (result, _, fake) = run(&["branch", "unprotect", "main", "nope", "--yes"]);
    // A rule that does not exist is a usage error (2), and the only failure, so its code is kept.
    assert_eq!(result.unwrap_err().exit_code(), 2);
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

#[test]
fn unprotect_deletes_the_rule_by_its_name() {
    let (result, _, fake) = run(&["branch", "unprotect", "main", "--yes"]);
    result.unwrap();
    assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/branch_protections/main"]);
}

/// A server where `main`'s rule is `rule` instead of the default fixture's.
fn server_with_rule(rule: &str) -> FakeTransport {
    server_from(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/branch_protections",
        Canned::json(200, format!("[{rule}]")),
    ))
}

fn with_main_rule(rule: &str) -> Arc<FakeTransport> {
    Arc::new(server_with_rule(rule))
}

const OPEN_RULE: &str = r#"{"rule_name":"main","enable_push":true,"enable_push_whitelist":false,"push_whitelist_usernames":["stale"],"push_whitelist_teams":["old"],"enable_status_check":false,"status_check_contexts":["stale/check"]}"#;

/// **Review: a switched-off list holds nothing.** With pushes open to anyone with write access,
/// the names Gitea kept in the disabled allow-list are not carried into the new one.
#[test]
fn adding_a_pusher_to_an_open_rule_starts_from_an_empty_list() {
    let fake = with_main_rule(OPEN_RULE);
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--add-pusher", "alice"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(
        t::body(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main"),
        json!({
            "enable_push": true,
            "enable_push_whitelist": true,
            "push_whitelist_usernames": ["alice"],
            "push_whitelist_teams": [],
        })
    );
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--add-status-check", "ci/x"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    let patches = t::calls(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/main");
    let body: serde_json::Value = serde_json::from_str(&patches[1].body_str()).unwrap();
    assert_eq!(body, json!({"enable_status_check": true, "status_check_contexts": ["ci/x"]}));
}

/// Removing a pusher from a rule that lets anyone with write access push would turn "anyone"
/// into "nobody"; removing one who is not listed changes nothing. Both are refused, unwritten.
#[test]
fn a_removal_that_closes_an_open_rule_or_changes_nothing_is_refused() {
    let open = with_main_rule(OPEN_RULE);
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--remove-pusher", "stale"],
        open.clone(),
        t::checkout,
    );
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("anyone with write access"), "{err}");
    assert!(writes(&open).is_empty(), "{:?}", writes(&open));

    let fake = fake();
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--remove-pusher", "bob"],
        fake.clone(),
        t::checkout,
    );
    assert!(result.unwrap_err().to_string().contains("changes nothing"));
    let (result, _) = t::run_captured(
        &["branch", "protect", "main", "--remove-status-check", "nope"],
        fake.clone(),
        t::checkout,
    );
    assert!(result.unwrap_err().to_string().contains("changes nothing"));
    assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
}

/// **Review: a pattern is not a branch name.** `--pattern 'feat{a,b}'` is a glob for `feata`
/// and `featb`; the rule `feat\{a,b\}` for the one branch `feat{a,b}` is another rule.
#[test]
fn a_pattern_never_finds_the_escaped_rule_of_a_branch() {
    let fake = with_main_rule(r#"{"rule_name":"feat\\{a,b\\}"}"#);
    let (result, _) = t::run_captured(
        &["branch", "protect", "--pattern", "feat{a,b}"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(
        t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections")["rule_name"],
        "feat{a,b}"
    );
    assert!(
        t::calls(&fake, "PATCH", "/api/v1/repos/o/r/branch_protections/feat%5C%7Ba%2Cb%5C%7D")
            .is_empty()
    );
}

/// **Review: two names for one target act once.**
#[test]
fn duplicate_targets_act_once() {
    let (result, _, fake) = run(&["branch", "protect", "feature", "feature"]);
    result.unwrap();
    assert_eq!(writes(&fake), ["POST /api/v1/repos/o/r/branch_protections"]);

    let fake = Arc::new(t::on(
        server_with_rule(r#"{"rule_name":"feat\\{a,b\\}"}"#),
        "DELETE",
        "/api/v1/repos/o/r/branch_protections/feat%5C%7Ba%2Cb%5C%7D",
        t::empty(),
    ));
    let (result, _) = t::run_captured(
        &["branch", "unprotect", "feat{a,b}", r"feat\{a,b\}", "--yes"],
        fake.clone(),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(writes(&fake).len(), 1, "{:?}", writes(&fake));

    let (result, _, fake) = run(&["branch", "delete", "feature", "feature", "--yes"]);
    result.unwrap();
    assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/branches/feature"]);
}

/// A refused delete of a branch a pattern rule covers names that rule and says it covers more.
#[test]
fn a_refused_delete_names_the_covering_pattern_rule() {
    let fake = Arc::new(t::on(
        server(),
        "DELETE",
        "/api/v1/repos/o/r/branches/release%2F1",
        Canned::json(403, r#"{"message":"branch is protected"}"#),
    ));
    let (result, _) =
        t::run_captured(&["branch", "delete", "release/1", "--yes"], fake, t::checkout);
    let err = result.unwrap_err();
    let text = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
    // The note wraps; the command in it is whole once the lines are joined.
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(joined.contains("gea branch unprotect 'release/*' --host forge.test -R o/r"), "{text}");
    assert!(text.contains("not only this one"), "{text}");
}

/// **Security.** A branch's commit message and author, and a rule's status checks, are text
/// others chose; none reaches the terminal with its escape sequences intact.
#[test]
fn server_text_in_branch_views_is_defanged() {
    let hostile = branch("main", true)
        .replace(r#""name":"Alice""#, r#""name":"Al\u001b]0;x\u0007ice""#)
        .replace("Add the thing", "Add\\u001b[2J");
    let fake =
        t::on(t::transport(), "GET", "/api/v1/repos/o/r/branches/main", Canned::json(200, hostile));
    let fake = Arc::new(server_from(t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branch_protections",
        Canned::json(
            200,
            r#"[{"rule_name":"main\u001b[31m","enable_status_check":true,"status_check_contexts":["ci\u001b]0;x\u0007"]}]"#,
        ),
    )));
    for argv in [&["branch", "view", "main"][..], &["branch", "protection", "list"][..]] {
        let (result, out) = t::run_captured(argv, fake.clone(), t::checkout);
        result.unwrap();
        assert!(!out.contains('\x1b') && !out.contains('\x07'), "{argv:?}: {out:?}");
        assert!(out.contains("^["), "{argv:?}: {out:?}");
    }
}

/// **Review: one reading of required checks.** Checks switched off are "not required" in the
/// branch view and the rule list alike, whatever contexts the server still keeps.
#[test]
fn switched_off_checks_read_not_required_everywhere() {
    let fake = t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/branches/main",
        Canned::json(
            200,
            branch("main", true).replace(
                r#""status_check_contexts":[]"#,
                r#""enable_status_check":false,"status_check_contexts":["stale/check"]"#,
            ),
        ),
    );
    let fake = Arc::new(server_from(t::on(
        fake,
        "GET",
        "/api/v1/repos/o/r/branch_protections",
        Canned::json(200, format!("[{OPEN_RULE}]")),
    )));
    for argv in [&["branch", "view", "main"][..], &["branch", "protection", "list"][..]] {
        let (result, out) = t::run_captured(argv, fake.clone(), t::checkout);
        result.unwrap();
        assert!(out.contains("not required") && !out.contains("stale/check"), "{argv:?}: {out}");
    }
}

/// A `--source` nothing has is the ref that is missing, not the branch being made; it is looked
/// up first, because the server answers the create with a 500.
#[test]
fn create_from_a_missing_source_names_the_source() {
    let fake = Arc::new(server_from(t::on(
        t::transport(),
        "GET",
        "/api/v1/repos/o/r/git/commits/nope",
        Canned::json(
            404,
            r#"{"message":"object does not exist","url":"https://git.example.org/api/swagger"}"#,
        ),
    )));
    let (result, _) =
        t::run_captured(&["branch", "create", "topic", "-s", "nope"], fake.clone(), t::checkout);
    assert!(t::calls(&fake, "POST", "/api/v1/repos/o/r/branches").is_empty());
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 5);
    assert!(err.to_string().contains("ref nope"), "{err}");
    let text = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
    assert!(text.contains("gea branch list") && text.contains("gea tag list"), "{text}");
}

/// A check named twice is required once.
#[test]
fn a_new_rule_requires_each_check_once() {
    let (result, _, fake) = run(&[
        "branch",
        "protect",
        "feature",
        "--add-status-check",
        "ci/x",
        "--add-status-check",
        "ci/x",
    ]);
    result.unwrap();
    let body = t::body(&fake, "POST", "/api/v1/repos/o/r/branch_protections");
    assert_eq!(body["status_check_contexts"], json!(["ci/x"]));
}

/// `@me` and the login it is cancel out, refused before any write.
#[test]
fn me_added_and_my_login_removed_is_refused() {
    let (result, _, fake) =
        run(&["branch", "protect", "main", "--add-pusher", "@me", "--remove-pusher", "tester"]);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.to_string().contains("cancel out"), "{err}");
    assert!(writes(&fake).is_empty());
}

/// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
#[test]
fn every_leaf_in_every_output_mode() {
    let fake = fake();
    let runs: &[&[&str]] = &[
        &["branch", "list"],
        &["branch", "list", "--json", "name,protected"],
        &["branch", "list", "--jq", ".[].name"],
        &["branch", "list", "--json"],
        &["branch", "list", "-R", "o/empty"],
        &["branch", "list", "-R", "o/empty", "--json", "name"],
        &["branch", "view", "main"],
        &["branch", "view", "main", "--json", "name,user_can_push"],
        &["branch", "view", "--json"],
        &["branch", "create", "topic"],
        &["branch", "create", "topic", "--jq", ".name"],
        &["branch", "rename", "feature", "feature-2"],
        &["branch", "delete", "feature", "--yes"],
        &["branch", "protect", "feature"],
        &["branch", "protect", "main", "--required-approvals", "2", "--json", "rule_name"],
        &["branch", "protect", "--json"],
        &["branch", "unprotect", "main", "--yes"],
        &["branch", "protection", "list"],
        &["branch", "protection", "list", "--json", "rule_name,required_approvals"],
        &["branch", "protection", "list", "--json"],
        &["branch", "protection", "view", "release/*"],
        &["branch", "protection", "view", "main", "--jq", ".status_check_contexts"],
        &["branch", "protection", "view", "nope"],
    ];
    insta::assert_snapshot!(t::output_report(runs, &fake, t::checkout));
}

/// **Security.** Bug this prevents: a branch named alef, ZWNJ, lam listed as alef-lam, a name
/// that reads the same as another. A branch is a name, and a name shows every joiner, on a
/// terminal and in a pipe.
#[test]
fn a_branch_name_shows_its_joiner() {
    let fake = t::on_fn(t::transport(), "GET", "/api/v1/repos/o/r/branches", |c| {
        t::paged(c, &format!("[{}]", branch("\u{627}\u{200c}\u{644}", false)))
    });
    let fake = Arc::new(server_from(fake));
    for tty in [false, true] {
        if tty {
            crate::runtime::testing::draw_for(crate::output::Term::tty(80));
        }
        let (result, out) = t::run_captured(&["branch", "list"], Arc::clone(&fake), t::checkout);
        result.unwrap();
        assert!(out.contains("\u{627}\\u{200c}\u{644}"), "tty={tty}: {out:?}");
    }
}

/// `branch delete`'s help says what `--force` (the global flag: a command may not declare its own,
/// clap panics on the duplicate) does here: deletes a branch open pull requests use, closing them.
#[test]
fn delete_help_says_force_closes_the_pull_requests_that_use_the_branch() {
    let mut cli = crate::cli::command();
    let delete = cli
        .find_subcommand_mut("branch")
        .and_then(|b| b.find_subcommand_mut("delete"))
        .expect("branch delete");
    let help = delete.render_long_help().to_string();
    let joined = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        joined.contains(
            "--force deletes it even though open pull requests use it, and they will be closed"
        ),
        "{help}"
    );
}
