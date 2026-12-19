//! `gea runner`: scopes, names, and what each verb sends.

use std::sync::Arc;

use gitea_core::http::FakeTransport;
use gitea_core::http::transport::Canned;

use super::*;
use crate::cmd::support::testing::{self as t, on};

const RUNNERS: &str = r#"{"total_count":3,"runners":[
    {"id":1,"name":"r1","status":"online","labels":[{"name":"docker"}]},
    {"id":2,"name":"r2","status":"offline","disabled":true},
    {"id":3,"name":"twin","status":"online"},
    {"id":4,"name":"twin","status":"online"}]}"#;

/// Every runner route of a scope answers, as Gitea would, at `base`.
fn scope_routes(fake: FakeTransport, base: &str) -> FakeTransport {
    let fake = on(fake, "GET", &format!("{base}/runners"), Canned::json(200, RUNNERS));
    let fake = on(
        fake,
        "GET",
        &format!("{base}/runners/1"),
        Canned::json(200, r#"{"id":1,"name":"r1","status":"online"}"#),
    );
    let fake = on(
        fake,
        "PATCH",
        &format!("{base}/runners/1"),
        Canned::json(200, r#"{"id":1,"name":"r1","disabled":true}"#),
    );
    let fake = on(fake, "DELETE", &format!("{base}/runners/1"), t::empty());
    on(
        fake,
        "POST",
        &format!("{base}/runners/registration-token"),
        Canned::json(200, r#"{"token":"tok-123"}"#),
    )
}

fn every_scope() -> Arc<FakeTransport> {
    let fake = scope_routes(t::transport(), "/api/v1/repos/o/r/actions");
    let fake = scope_routes(fake, "/api/v1/orgs/acme/actions");
    let fake = scope_routes(fake, "/api/v1/user/actions");
    Arc::new(scope_routes(fake, "/api/v1/admin/actions"))
}

/// Bug this prevents: a verb reaching another scope's route, so `--org` disables the
/// repository's runner, or the reverse.
#[test]
fn every_verb_addresses_the_scope_it_was_given() {
    for (flags, base) in [
        (&["-R", "o/r"][..], "/api/v1/repos/o/r/actions"),
        (&["--org", "acme"], "/api/v1/orgs/acme/actions"),
        (&["--user"], "/api/v1/user/actions"),
        (&["--admin"], "/api/v1/admin/actions"),
    ] {
        for (verb, method, path) in [
            (&["runner", "view", "1"][..], "GET", "/runners/1"),
            (&["runner", "disable", "1"], "PATCH", "/runners/1"),
            (&["runner", "delete", "1", "--yes"], "DELETE", "/runners/1"),
            (&["runner", "token"], "POST", "/runners/registration-token"),
            (&["runner", "list"], "GET", "/runners"),
        ] {
            let fake = every_scope();
            let argv: Vec<&str> = verb.iter().chain(flags).copied().collect();
            let (result, _) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let want = format!("{method} {base}{path}");
            assert!(t::requests(&fake).contains(&want), "{argv:?}: {:?}", t::requests(&fake));
        }
    }
}

#[test]
fn a_runner_name_resolves_and_an_ambiguous_one_is_refused() {
    let fake = every_scope();
    let (result, out) = t::run_captured(
        &["runner", "view", "r1", "--json", "id", "-R", "o/r"],
        Arc::clone(&fake),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(out.trim(), r#"{"id":1}"#);

    let (result, _) = t::run_captured(&["runner", "view", "twin", "-R", "o/r"], fake, t::checkout);
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2, "{err}");
    assert!(err.to_string().contains("ids 3, 4"), "{err}");
}

#[test]
fn disable_on_a_disabled_runner_sends_nothing() {
    let fake = every_scope();
    let (result, _) =
        t::run_captured(&["runner", "disable", "r2", "-R", "o/r"], Arc::clone(&fake), t::checkout);
    result.unwrap();
    assert!(fake.calls().iter().all(|c| c.method == "GET"), "{:?}", t::requests(&fake));
}

/// `$(gea runner token)` must be the token and nothing else.
#[test]
fn token_prints_only_the_token() {
    let (result, out) =
        t::run_captured(&["runner", "token", "-R", "o/r"], every_scope(), t::checkout);
    result.unwrap();
    assert_eq!(out, "tok-123\n");
}

/// The older spellings print what `runner list` prints.
#[test]
fn run_runners_and_admin_runner_list_print_what_runner_list_prints() {
    let print = |argv: &[&str]| {
        let (result, out) = t::run_captured(argv, every_scope(), t::checkout);
        result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        out
    };
    assert_eq!(print(&["run", "runners", "--admin"]), print(&["runner", "list", "--admin"]));
    assert_eq!(print(&["admin", "runner", "list"]), print(&["runner", "list", "--admin"]));
    assert_eq!(
        print(&["run", "runners", "--org", "acme"]),
        print(&["runner", "list", "--org", "acme"])
    );
}

#[test]
fn a_runner_reference_is_an_id_or_a_name() {
    assert_eq!("12".parse::<RunnerRef>().unwrap(), RunnerRef::Id(12));
    assert_eq!("ci-box".parse::<RunnerRef>().unwrap(), RunnerRef::Name("ci-box".into()));
    assert!("".parse::<RunnerRef>().is_err());
}

/// Bug this prevents: a scope with more than one page of runners listing only the first, and a
/// name on page two never resolving. The route pages though the specification says it does not.
#[test]
fn every_page_of_runners_is_read() {
    let fake =
        Arc::new(t::on_fn(t::transport(), "GET", "/api/v1/repos/o/r/actions/runners", |call| {
            let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let size: i64 = call.query_param("limit").and_then(|p| p.parse().ok()).unwrap_or(30);
            let items: Vec<String> = ((page - 1) * size + 1..=(page * size).min(70))
                .map(|id| format!(r#"{{"id":{id},"name":"r{id}","status":"online"}}"#))
                .collect();
            Canned::json(200, format!(r#"{{"total_count":70,"runners":[{}]}}"#, items.join(",")))
        }));
    let (result, out) = t::run_captured(
        &["runner", "list", "--paginate", "--json", "id", "-R", "o/r"],
        Arc::clone(&fake),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(out.matches("\"id\"").count(), 70, "{out}");
    let (result, out) = t::run_captured(
        &["runner", "view", "r65", "--json", "id", "-R", "o/r"],
        Arc::clone(&fake),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(out.trim(), r#"{"id":65}"#);
    assert!(
        t::page_requests(&fake, "/api/v1/repos/o/r/actions/runners")
            .iter()
            .all(|p| p.ends_with("limit=50"))
    );
}
