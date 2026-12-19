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
    let fake = t::on(
        t::transport(),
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
        Canned::json(404, r#"{"message":"branch does not exist"}"#),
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
    let fake = Arc::new(t::on(
        server(),
        "GET",
        "/api/v1/orgs/o",
        Canned::json(404, r#"{"message":"org does not exist"}"#),
    ));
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
    assert!(text.contains("gea branch unprotect 'release/*'"), "{text}");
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
