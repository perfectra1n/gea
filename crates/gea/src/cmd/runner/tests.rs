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
    // Exact bytes into a pipe, as every credential printer writes them: no newline added.
    assert_eq!(out, "tok-123");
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
    let digits = |id, typed: &str| RunnerRef::Digits { id, typed: typed.to_owned() };
    assert_eq!("12".parse::<RunnerRef>().unwrap(), digits(12, "12"));
    // Bug this prevents: `007` and `+7` read as the number 7, so either reached runner 7 when
    // a runner named `007` was meant. Only bare digits are digits, kept as typed.
    assert_eq!("007".parse::<RunnerRef>().unwrap(), digits(7, "007"));
    assert_eq!("007".parse::<RunnerRef>().unwrap().to_string(), "007");
    assert_eq!("+7".parse::<RunnerRef>().unwrap(), RunnerRef::Name("+7".into()));
    assert!("id:+7".parse::<RunnerRef>().is_err());
    assert_eq!("id:12".parse::<RunnerRef>().unwrap(), RunnerRef::Id(12));
    assert_eq!("name:12".parse::<RunnerRef>().unwrap(), RunnerRef::Name("12".into()));
    assert_eq!("ci-box".parse::<RunnerRef>().unwrap(), RunnerRef::Name("ci-box".into()));
    for bad in ["", "id:", "id:x", "name:", "  "] {
        assert!(bad.parse::<RunnerRef>().is_err(), "{bad:?}");
    }
}

/// Runners whose names are digits: runner 7 is named `42`, runner 42 is named `other`, and
/// runner 8 is named `9`, an id no runner has.
fn numeric_names() -> Arc<FakeTransport> {
    let base = "/api/v1/repos/o/r/actions/runners";
    let fake = on(
        t::transport(),
        "GET",
        base,
        Canned::json(
            200,
            r#"{"total_count":3,"runners":[
                {"id":7,"name":"42"},{"id":42,"name":"other"},{"id":8,"name":"9"}]}"#,
        ),
    );
    let fake =
        on(fake, "GET", &format!("{base}/42"), Canned::json(200, r#"{"id":42,"name":"other"}"#));
    let fake = on(fake, "GET", &format!("{base}/7"), Canned::json(200, r#"{"id":7,"name":"42"}"#));
    Arc::new(on(
        fake,
        "GET",
        &format!("{base}/9"),
        Canned::json(404, r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#),
    ))
}

/// Bug this prevents: a runner whose name is all digits could not be named, and its name
/// silently addressed the runner with that id instead, which `runner delete --yes` removed.
/// Digits that are both an id and a name are refused, naming both; `id:` and `name:` say
/// which is meant.
#[test]
fn digits_that_are_an_id_and_a_name_are_refused_and_a_prefix_says_which() {
    let view = |runner: &str| {
        t::run_captured(
            &["runner", "view", runner, "--json", "id", "-R", "o/r"],
            numeric_names(),
            t::checkout,
        )
    };
    let (result, _) = view("42");
    let err = result.unwrap_err();
    assert_eq!(err.exit_code(), 2, "{err}");
    let msg = err.to_string();
    assert!(msg.contains("runner 42") && msg.contains("runner 7"), "{msg}");
    assert!(msg.contains("id:42") && msg.contains("name:42"), "{msg}");

    for (runner, id) in [("id:42", 42), ("name:42", 7), ("7", 7), ("9", 8)] {
        let (result, out) = view(runner);
        result.unwrap_or_else(|e| panic!("{runner}: {e}"));
        assert_eq!(out.trim(), format!(r#"{{"id":{id}}}"#), "{runner}");
    }
}

/// Gitea cannot rename a runner (its edit route takes only `disabled`), so two runners sharing
/// a name are told apart by id, or by deleting one and registering it again: never a PATCH.
#[test]
fn same_named_runners_are_told_apart_by_id_never_by_a_rename() {
    let (result, _) =
        t::run_captured(&["runner", "view", "twin", "-R", "o/r"], every_scope(), t::checkout);
    let msg = result.unwrap_err().to_string();
    assert!(msg.contains("ids 3, 4"), "{msg}");
    assert!(msg.contains("gea runner view id:3"), "{msg}");
    assert!(msg.contains("gea runner delete id:3"), "{msg}");
    assert!(msg.contains("-R o/r"), "{msg}");
    assert!(!msg.contains("PATCH") && !msg.contains("api -X"), "{msg}");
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

/// Runner 7 is `r7`; runner 8 is named `007`.
fn padded_name() -> Arc<FakeTransport> {
    let base = "/api/v1/repos/o/r/actions/runners";
    let fake = on(
        t::transport(),
        "GET",
        base,
        Canned::json(
            200,
            r#"{"total_count":2,"runners":[{"id":7,"name":"r7"},{"id":8,"name":"007"}]}"#,
        ),
    );
    Arc::new(on(fake, "GET", &format!("{base}/7"), Canned::json(200, r#"{"id":7,"name":"r7"}"#)))
}

/// Bug this prevents: `runner delete 007` meaning runner 7 when a runner is named `007`. The
/// typed text is matched as a name, and a name and an id that both match are refused.
#[test]
fn digits_with_leading_zeros_are_matched_as_typed() {
    let (result, _) = t::run_captured(
        &["runner", "view", "007", "--json", "id", "-R", "o/r"],
        padded_name(),
        t::checkout,
    );
    let msg = result.unwrap_err().to_string();
    assert!(msg.contains("runner 7") && msg.contains("runner 8"), "{msg}");
    assert!(msg.contains("id:007") && msg.contains("name:007"), "{msg}");

    let (result, out) = t::run_captured(
        &["runner", "view", "07", "--json", "id", "-R", "o/r"],
        padded_name(),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(out.trim(), r#"{"id":7}"#);
}

/// Bug this prevents: a runner its id names, refused because the listing that checks the
/// digits are not also a name failed (a permission or a server error): the id is used, with
/// a warning that the name check was skipped.
#[test]
fn a_failed_name_check_falls_back_to_the_id() {
    let base = "/api/v1/repos/o/r/actions/runners";
    let fake = on(t::transport(), "GET", base, Canned::json(403, r#"{"message":"forbidden"}"#));
    let fake = Arc::new(on(
        fake,
        "GET",
        &format!("{base}/7"),
        Canned::json(200, r#"{"id":7,"name":"r7"}"#),
    ));
    let (result, out) =
        t::run_captured(&["runner", "view", "7", "--json", "id", "-R", "o/r"], fake, t::checkout);
    result.unwrap();
    assert_eq!(out.trim(), r#"{"id":7}"#);
}

/// `admin runner delete <id>` keeps its id meaning cheaply: one read of the runner by id, no
/// walk of every runner on the instance, when the id answers.
#[test]
fn admin_runner_delete_by_id_reads_no_listing() {
    let fake = every_scope();
    let (result, _) = t::run_captured(
        &["admin", "runner", "delete", "1", "--yes"],
        Arc::clone(&fake),
        t::checkout,
    );
    result.unwrap();
    let listed = t::calls(&fake, "GET", "/api/v1/admin/actions/runners");
    assert!(listed.is_empty(), "{listed:?}");
    assert_eq!(t::calls(&fake, "DELETE", "/api/v1/admin/actions/runners/1").len(), 1);
}

/// Runner 7 by id, with a listing that answers `listing` in turn.
fn listing_then(listing: Vec<Canned>) -> Arc<FakeTransport> {
    let base = "/api/v1/repos/o/r/actions/runners";
    let fake = FakeTransport::new()
        .on_sequence(t::method("GET"), base, listing)
        .on(t::method("GET"), &format!("{base}/7"), Canned::json(200, r#"{"id":7,"name":"r7"}"#))
        .on(t::method("DELETE"), &format!("{base}/7"), t::empty());
    Arc::new(fake)
}

/// Bug this prevents: `runner delete 7` removing runner 7 when the listing that checks no
/// other runner is named `7` failed, on the strength of a guess. A delete reads the listing
/// again once, then refuses, naming `id:7` as the way to skip the check.
#[test]
fn a_delete_refuses_when_the_name_check_cannot_be_made() {
    let forbidden = || Canned::json(403, r#"{"message":"forbidden"}"#);
    let fake = listing_then(vec![forbidden(), forbidden()]);
    let (result, _) = t::run_captured(
        &["runner", "delete", "7", "--yes", "-R", "o/r"],
        Arc::clone(&fake),
        t::checkout,
    );
    let err = result.unwrap_err();
    let shown = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
    assert!(shown.contains("pass `id:7`"), "{shown}");
    assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runners").len(), 2);
    assert!(t::calls(&fake, "DELETE", "/api/v1/repos/o/r/actions/runners/7").is_empty());

    // A listing that answers the second time is the check made: the delete goes on.
    let fake = listing_then(vec![
        forbidden(),
        Canned::json(200, r#"{"total_count":1,"runners":[{"id":7,"name":"r7"}]}"#),
    ]);
    let (result, _) = t::run_captured(
        &["runner", "delete", "7", "--yes", "-R", "o/r"],
        Arc::clone(&fake),
        t::checkout,
    );
    result.unwrap();
    assert_eq!(t::calls(&fake, "DELETE", "/api/v1/repos/o/r/actions/runners/7").len(), 1);
}

/// The skipped-check warning reads as one sentence, with no run of blanks from a broken
/// line continuation.
#[test]
fn the_skipped_name_check_warning_is_one_line_of_prose() {
    let w = skipped_name_check(
        &OwnerScope::Repo(gitea_core::types::RepoSlug::new("o", "r")),
        "7",
        "forbidden",
        7,
    );
    assert!(!w.contains("  "), "{w}");
    assert!(w.contains("whether 7 is also a runner's name (forbidden)"), "{w}");
}

/// **Security.** Bug this prevents: `gea runner token --output token.txt` leaving the
/// registration token in a file every local user can read. It is created owner-only, and so is
/// the file `gea user token create --output` writes.
#[cfg(unix)]
#[test]
fn a_registration_token_saved_with_output_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;
    let fake = on(
        t::transport(),
        "POST",
        "/api/v1/repos/o/r/actions/runners/registration-token",
        Canned::json(200, r#"{"token":"s3cret"}"#),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token.txt");
    let path_arg = path.display().to_string();
    let (result, printed) =
        t::run_captured(&["runner", "token", "--output", &path_arg], Arc::new(fake), t::checkout);
    result.unwrap();
    assert_eq!(printed, "");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "s3cret");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

/// Bug this prevents: `gea runner token --output` minting a registration token and only then
/// failing to open the file, so the token was spent (and live on the server) with nowhere to
/// go. The file is opened first; a destination that cannot be opened stops the command before
/// anything is sent.
#[test]
fn an_unopenable_output_stops_before_the_token_is_minted() {
    let route = "/api/v1/repos/o/r/actions/runners/registration-token";
    let fake =
        Arc::new(on(t::transport(), "POST", route, Canned::json(200, r#"{"token":"s3cret"}"#)));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing").join("token.txt");
    let path_arg = path.display().to_string();
    let (result, _) = t::run_captured(
        &["runner", "token", "--output", &path_arg],
        Arc::clone(&fake),
        t::checkout,
    );
    assert!(result.is_err(), "an unopenable --output is an error");
    assert!(
        t::calls(&fake, "POST", route).is_empty(),
        "nothing was minted: {:?}",
        t::requests(&fake)
    );
}

/// Bug this prevents: a registration token passed through the human-view filter, which would
/// change any byte of it the filter escapes. A credential is written exactly as the server
/// sent it.
#[test]
fn a_registration_token_is_written_exactly() {
    let fake = on(
        t::transport(),
        "POST",
        "/api/v1/repos/o/r/actions/runners/registration-token",
        Canned::json(200, r#"{"token":"ab\u001b]c\u0007d"}"#),
    );
    let (result, printed) = t::run_captured(&["runner", "token"], Arc::new(fake), t::checkout);
    result.unwrap();
    assert_eq!(printed, "ab\x1b]c\x07d");
}

/// Bug this prevents: a refused request emptying the `--output` file that held the last good
/// token, so a failed `gea runner token --output token.txt` lost the credential a script still
/// needed. The file is emptied only by the first write of the new token; a failure leaves the
/// old file as it was.
#[cfg(unix)]
#[test]
fn a_failed_request_keeps_the_old_credential() {
    let route = "/api/v1/repos/o/r/actions/runners/registration-token";
    let fake = on(t::transport(), "POST", route, Canned::json(409, r#"{"message":"conflict"}"#));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token.txt");
    std::fs::write(&path, "the old token\n").unwrap();
    let path_arg = path.display().to_string();
    let (result, _) =
        t::run_captured(&["runner", "token", "--output", &path_arg], Arc::new(fake), t::checkout);
    assert!(result.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the old token\n");
    let left: Vec<_> =
        std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(left, [std::ffi::OsString::from("token.txt")], "a stray file was left behind");
}

fn mint_into(path: &std::path::Path, reply: Canned) -> gitea_core::Result<()> {
    let route = "/api/v1/repos/o/r/actions/runners/registration-token";
    let fake = Arc::new(on(t::transport(), "POST", route, reply));
    let arg = path.display().to_string();
    t::run_captured(&["runner", "token", "--output", &arg], fake, t::checkout).0
}

fn minted() -> Canned {
    Canned::json(200, r#"{"token":"s3cret"}"#)
}

/// **Security.** Bug this prevents: a credential written into a world-readable file. The file,
/// the user's own, is made readable by its owner alone before the credential goes in.
#[cfg(unix)]
#[test]
fn a_credential_makes_a_readable_file_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let readable = dir.path().join("readable.txt");
    std::fs::write(&readable, "old\n").unwrap();
    std::fs::set_permissions(&readable, std::fs::Permissions::from_mode(0o666)).unwrap();
    mint_into(&readable, minted()).unwrap();
    let meta = std::fs::symlink_metadata(&readable).unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_to_string(&readable).unwrap(), "s3cret");
}

/// Bug this prevents: `--output ~/.token`, a symlink into a dotfiles repository, replaced by a
/// regular file, so the dotfiles copy kept the old token and the link was gone. The link is
/// followed, as any program follows it: its target gets the new token and is made private, and
/// the link stays a link.
#[cfg(unix)]
#[test]
fn a_symlinked_destination_keeps_its_link_and_its_target_gets_the_token() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let dotfiles = home.path().join("dotfiles");
    std::fs::create_dir(&dotfiles).unwrap();
    let target = dotfiles.join("token");
    std::fs::write(&target, "the old token\n").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let link = home.path().join(".token");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    mint_into(&link, minted()).unwrap();
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link stays");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "s3cret");
    let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let left: Vec<_> =
        std::fs::read_dir(&dotfiles).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(left, [std::ffi::OsString::from("token")], "a stray file was left behind");
}

/// Bug this prevents: `--output` naming a file the user owns in a directory they cannot write
/// (a read-only config directory) failing, as anything that needed a new file beside it would.
/// The file is narrowed to 0600 and written in place, emptied only when the credential is
/// written, so a refused request still leaves the old one.
#[cfg(unix)]
#[test]
fn a_file_in_a_directory_you_cannot_write_is_narrowed_and_written_in_place() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    let file = locked.join("token");
    std::fs::write(&file, "the old token\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let restore = || std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755));
    if std::fs::write(locked.join("probe"), "").is_ok() {
        restore().unwrap();
        return; // running as root: no directory is unwritable
    }
    let refused = mint_into(&file, Canned::json(409, r#"{"message":"conflict"}"#));
    let kept = std::fs::read_to_string(&file).unwrap();
    let written = mint_into(&file, minted());
    let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    let now = std::fs::read_to_string(&file).unwrap();
    restore().unwrap();
    assert!(refused.is_err());
    assert_eq!(kept, "the old token\n", "a refused request emptied the file");
    written.unwrap();
    assert_eq!(now, "s3cret");
    assert_eq!(mode, 0o600);
}

/// Bug this prevents: `gea runner token --dry-run --output token.txt` opening the file before
/// the (withheld) request, creating it, narrowing it to 0600 and recording it as written, all
/// for a token that was never asked for. A dry run does not touch the destination before the
/// report: an existing file keeps its mode, and gets only the dry run's report.
#[cfg(unix)]
#[test]
fn a_dry_run_does_not_open_a_credentials_destination() {
    use std::os::unix::fs::PermissionsExt;
    let route = "/api/v1/repos/o/r/actions/runners/registration-token";
    let fake = Arc::new(on(t::transport(), "POST", route, minted()));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token.txt");
    std::fs::write(&path, "the old token\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let arg = path.display().to_string();
    let (result, _) = t::run_captured(
        &["runner", "token", "--dry-run", "--output", &arg],
        Arc::clone(&fake),
        t::checkout,
    );
    let _ = result;
    assert!(t::calls(&fake, "POST", route).is_empty(), "a dry run sent the request");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o644, "a dry run narrowed the file");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "the old token\n");
}

/// Bug this prevents: a refused `gea runner token --output new.txt` leaving an empty
/// `new.txt` behind, made before the request, so a script that checks for the file takes the
/// empty one for a token. A file the command created and never wrote is removed again; an
/// existing one is never removed.
#[cfg(unix)]
#[test]
fn a_refused_request_removes_the_file_it_created() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("new.txt");
    let refused = mint_into(&path, Canned::json(409, r#"{"message":"conflict"}"#));
    assert!(refused.is_err());
    assert!(!path.exists(), "an empty file was left behind");
}
