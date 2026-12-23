//! `gea ci`'s tests: argument parsing, the requests each subcommand makes, the human and
//! `--json` views, the exit-code mapping, and `watch`'s no-spin guarantee.

use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

use clap::{CommandFactory, Parser};
use gitea_core::error::ErrorKind;
use gitea_core::http::FakeTransport;
use gitea_core::http::transport::Canned;
use gitea_core::types::ids::{JobId, RunId};
use gitea_model::ActionWorkflowJob;
use serde_json::json;

use super::view::{self, RunView};
use super::watch::{Poll, appeared, follow, states};
use super::*;
use crate::cmd::support::poll::changes;
use crate::cmd::support::testing::{self, on, on_fn};

const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";
const RUNS: &str = "/api/v1/repos/o/r/actions/runs";

fn slug() -> RepoSlug {
    RepoSlug::new("o", "r")
}

fn resolved(selector: Option<&str>) -> Resolved {
    Resolved {
        slug: slug(),
        sha: SHA.parse().expect("a whole commit id"),
        label: "PR #2626 (renovate/zip-9.x)".into(),
        selector: selector.map(str::to_owned),
        note: None,
        host: gitea_core::config::HostKey::parse("git.example.org").expect("a host"),
    }
}

/// A hint pinned to a commit says so beside it, on the `next:` line, as it is printed: the
/// command stays pasteable, and the note is outside it.
#[test]
fn a_pinned_hint_says_so_beside_it() {
    let note = "pinned to commit f36d1a7; pushes to the branch are not followed";
    let r = Resolved { note: Some(note.into()), ..resolved(Some(SHA)) };
    let out =
        view::render(&r, &[], &testing::term(), Some(&hint("logs", &r, &GlobalOpts::default())));
    let lines: Vec<&str> = out.lines().collect();
    let at = lines.iter().position(|l| l.starts_with("next: ")).expect("a next line");
    assert_eq!(lines[at], format!("next: gea ci logs {SHA} --host git.example.org"));
    assert_eq!(lines.get(at + 1).copied(), Some(&*format!("note: {note}")), "{out}");
    assert!(!out.lines().next().unwrap_or_default().contains("pinned"), "{out}");
}

/// And the advice of the errors that end `gea ci` (a red or a pending commit, no run at all)
/// carries the same note beside each of its commands.
#[test]
fn a_pinned_target_s_errors_say_so_beside_their_advice() {
    let note = "pinned to commit f36d1a7; pushes to the branch are not followed";
    let r = Resolved { note: Some(note.into()), ..resolved(Some(SHA)) };
    let g = GlobalOpts::default();
    let runs = [run(1, "ci.yml", "completed", "failure")];
    let views = red_views(&runs);
    let red = rendered(&view::verdict(&r, &views, repo_flag(&r, &g, FollowUp::Ci)).unwrap_err());
    let none = rendered(&no_runs_error(&r, &g, None));
    for out in [red, none] {
        // On a line of its own, never on a command's.
        assert!(
            out.lines().filter(|l| l.contains("gea ci ")).all(|l| !l.contains("pinned")),
            "{out}"
        );
        assert!(out.lines().any(|l| l.trim() == format!("note: {note}")), "{out}");
    }
}

/// A run as the API sends one. Built from JSON so the timestamps go through the real
/// deserializer.
fn run(id: i64, file: &str, status: &str, conclusion: &str) -> ActionWorkflowRun {
    run_with(id, file, "pull_request", status, conclusion, json!({}))
}

fn run_with(
    id: i64,
    file: &str,
    event: &str,
    status: &str,
    conclusion: &str,
    extra: serde_json::Value,
) -> ActionWorkflowRun {
    let mut v = json!({
        "id": id,
        "run_number": if id > 3000 { id - 2819 } else { id },
        "path": format!("{file}@refs/pull/2626/merge"),
        "event": event,
        "status": status,
        "conclusion": conclusion,
        "head_sha": SHA,
        "html_url": format!("https://git.example.org/o/r/actions/runs/{id}"),
    });
    if let (Some(base), Some(more)) = (v.as_object_mut(), extra.as_object()) {
        base.extend(more.clone());
    }
    serde_json::from_value(v).expect("a well-formed run")
}

fn job(id: i64, name: &str, status: &str, conclusion: &str) -> ActionWorkflowJob {
    ActionWorkflowJob {
        id: JobId::new(id),
        name: name.into(),
        status: status.into(),
        conclusion: conclusion.into(),
        ..Default::default()
    }
}

fn runs_body(runs: &[ActionWorkflowRun]) -> String {
    json!({"total_count": runs.len(), "workflow_runs": runs}).to_string()
}

fn jobs_body(jobs: &[ActionWorkflowJob]) -> String {
    json!({"total_count": jobs.len(), "jobs": jobs}).to_string()
}

fn jobs_path(run: i64) -> String {
    format!("{RUNS}/{run}/jobs")
}

// ------------------------------------------------------------------------------- arguments

#[derive(Parser)]
struct Harness {
    #[command(subcommand)]
    top: Top,
}

#[derive(clap::Subcommand)]
enum Top {
    Ci(Args),
}

fn parse(argv: &[&str]) -> std::result::Result<Args, clap::Error> {
    let mut full = vec!["gea", "ci"];
    full.extend(argv);
    Harness::try_parse_from(full).map(|h| match h.top {
        Top::Ci(a) => a,
    })
}

#[test]
fn bare_ci_is_status_and_takes_its_flags() {
    let a = parse(&["2626", "--all", "-W", "ci.yml"]).unwrap();
    assert!(a.command.is_none());
    assert_eq!(a.status.target, Some(target("2626")));
    assert!(a.status.all);
    assert_eq!(a.status.workflow.as_deref(), Some("ci.yml"));

    let a = parse(&[]).unwrap();
    assert!(a.command.is_none() && a.status.target.is_none());
}

/// A subcommand name in first position is the subcommand; `status` makes a branch of that name
/// reachable, which the long help documents.
/// The target a positional parses to.
fn target(raw: &str) -> Target {
    raw.parse().expect("every non-empty target parses")
}

#[test]
fn a_subcommand_wins_and_status_reaches_a_branch_named_like_one() {
    let a = parse(&["logs", "2626", "--job", "Fast Checks"]).unwrap();
    let Some(Cmd::Logs(l)) = a.command else { panic!("logs") };
    assert_eq!(l.target, Some(target("2626")));
    assert_eq!(l.job, Some(JobRef::Name("Fast Checks".into())));

    let a = parse(&["status", "logs"]).unwrap();
    let Some(Cmd::Status(s)) = a.command else { panic!("status") };
    assert_eq!(s.target, Some(target("logs")));

    // Once a bare-status flag is given, a later word is the target, not a subcommand
    // (`args_conflicts_with_subcommands`): `--all` never silently reaches `rerun`.
    let a = parse(&["--all", "rerun"]).unwrap();
    assert!(a.command.is_none());
    assert_eq!(a.status.target, Some(target("rerun")));
}

#[test]
fn logs_all_and_job_are_exclusive() {
    assert!(parse(&["logs", "--all", "--job", "build"]).is_err());
    assert!(parse(&["logs", "--all"]).is_ok());
}

/// Bug this prevents: a zero `--interval`, which would poll in a tight loop.
#[test]
fn the_watch_interval_cannot_be_zero_and_defaults_are_as_documented() {
    assert!(parse(&["watch", "--interval", "0"]).is_err());
    let Some(Cmd::Watch(w)) = parse(&["watch"]).unwrap().command else { panic!("watch") };
    assert_eq!((w.interval.get(), w.appear_timeout), (Duration::from_secs(5), 60));
    let Some(Cmd::Watch(w)) =
        parse(&["watch", "-i", "2", "--appear-timeout", "0"]).unwrap().command
    else {
        panic!("watch")
    };
    assert_eq!((w.interval.get(), w.appear_timeout), (Duration::from_secs(2), 0));
    // The duration grammar works too, and the help is unchanged: SECONDS, default 5.
    let Some(Cmd::Watch(w)) = parse(&["watch", "-i", "1m"]).unwrap().command else {
        panic!("watch")
    };
    assert_eq!(w.interval.get(), Duration::from_secs(60));
}

#[test]
fn every_subcommand_describes_itself() {
    let cmd = Harness::command();
    let ci = cmd.find_subcommand("ci").unwrap();
    for sub in ["status", "logs", "watch", "rerun"] {
        let s = ci.find_subcommand(sub).unwrap_or_else(|| panic!("{sub}"));
        assert!(s.get_about().is_some(), "{sub}");
        assert!(s.get_long_about().is_some(), "{sub}");
    }
}

/// Bare `--json` lists `status`'s fields without a runtime; the text-producing subcommands have
/// none, and say so before any request.
#[test]
fn json_fields_are_the_run_table_for_status_only() {
    assert!(matches!(fields_for(None), FieldTable::Op("GetWorkflowRun")));
    let status = Cmd::Status(StatusArgs::default());
    assert!(matches!(fields_for(Some(&status)), FieldTable::Op("GetWorkflowRun")));
    for cmd in [Cmd::Logs(Box::default()), Cmd::Rerun(RerunArgs::default())] {
        assert!(matches!(fields_for(Some(&cmd)), FieldTable::None(_) | FieldTable::Prose(_)));
        let err = Emit::prepare(&testing::json_globals(""), fields_for(Some(&cmd))).err();
        assert_eq!(err.map(|e| e.exit_code()), Some(2));
    }
}

// ------------------------------------------------------------------------------- selection

#[test]
fn selection_hides_superseded_runs_unless_all_and_filters_by_workflow_file() {
    let runs = vec![
        run(10, "ci.yml", "completed", "failure"),
        run(12, "ci.yml", "completed", "success"),
        run(11, "lint.yml", "in_progress", ""),
    ];
    let ids = |v: Vec<&ActionWorkflowRun>| v.iter().map(|r| r.id.get()).collect::<Vec<_>>();
    assert_eq!(ids(select(&runs, false, None)), [11, 12]);
    assert_eq!(ids(select(&runs, true, None)), [10, 11, 12]);
    assert_eq!(ids(select(&runs, false, Some("ci.yml"))), [12]);
    assert_eq!(ids(select(&runs, false, Some(".gitea/workflows/ci.yml"))), [12]);
    assert!(select(&runs, false, Some("nope.yml")).is_empty());
}

#[test]
fn hints_name_the_target_and_carry_an_explicit_repo() {
    let g = GlobalOpts::default();
    assert_eq!(
        hint("logs", &resolved(Some("2626")), &g),
        "gea ci logs 2626 --host git.example.org"
    );
    assert_eq!(hint("watch", &resolved(None), &g), "gea ci watch --host git.example.org");
    let g = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    assert_eq!(
        hint("logs", &resolved(Some("main")), &g),
        "gea ci logs main --host git.example.org -R o/r"
    );
    let url = "https://git.example.org/o/r/pulls/7";
    assert_eq!(
        hint("logs", &resolved(Some(url)), &g),
        format!("gea ci logs {url} --host git.example.org")
    );
}

/// Bug this prevents: a host saved, by hand, under a name written as a URL with a token in it,
/// that name pasted into every `--host` a hint carries. The hint names the host without them.
#[test]
fn a_hint_never_carries_credentials_saved_in_a_host_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hosts.toml");
    std::fs::write(
        &path,
        "[[hosts]]\nname = \"https://me:N4m3T0k3n@git.example.org\"\n\
         url = \"https://git.example.org\"\n",
    )
    .unwrap();
    let hosts = gitea_core::config::Hosts::load_at(&path).unwrap();
    let host = hosts.lookup("git.example.org").unwrap();
    let r = Resolved { host, ..resolved(Some("main")) };
    let g = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    assert_eq!(hint("logs", &r, &g), "gea ci logs main --host git.example.org -R o/r");
    let runs = [run(1, "ci.yml", "completed", "failure")];
    let views = red_views(&runs);
    let out = rendered(&view::verdict(&r, &views, repo_flag(&r, &g, FollowUp::Ci)).unwrap_err());
    assert!(!out.contains("N4m3T0k3n"), "{out}");
}

/// Bug this prevents: `gea ci status -R o/r --host other.example` printing `gea ci logs -R o/r`
/// as its next command and advice, which from anywhere else reaches `o/r` on the default host,
/// and then `-R other.example/gitea/o/r` for a subpath install, which `-R` reads as the
/// repository `gitea/o` plus a path; and a guess at which host a bare `-R` reaches leaving the
/// host out where it reaches another. A `gea ci` hint that carries `-R owner/name` always names
/// the host with `--host`, as saved, as a `gea run view` hint does; one rule decides both.
#[test]
fn a_carried_repo_always_names_its_host() {
    let runs = [run(1, "ci.yml", "completed", "failure")];
    let views = red_views(&runs);
    let flagged = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    let here = GlobalOpts::default();
    let hosted = GlobalOpts { host: Some("Other.Example:3000".into()), ..GlobalOpts::default() };
    let url = "https://other.example:3000/o/r/pulls/7";
    for (host, target, globals, want) in [
        (
            "other.example:3000",
            Some("main"),
            &flagged,
            "gea ci logs main --host other.example:3000 -R o/r",
        ),
        ("other.example:3000", None, &flagged, "gea ci logs --host other.example:3000 -R o/r"),
        ("other.example:3000", Some("main"), &here, "gea ci logs main --host other.example:3000"),
        (
            "other.example:3000",
            Some(url),
            &flagged,
            &*format!("gea ci logs {url} --host other.example:3000"),
        ),
        // The URL as pasted, in angle brackets: still a URL, printed as the URL inside.
        (
            "other.example:3000",
            Some("<https://other.example:3000/o/r/pulls/7>"),
            &flagged,
            &*format!("gea ci logs {url} --host other.example:3000"),
        ),
        // `--host` inside a checkout of another host: without it, the hint reaches the checkout's.
        ("other.example:3000", None, &hosted, "gea ci logs --host other.example:3000 -R o/r"),
        (
            "h.example/gitea",
            Some("main"),
            &flagged,
            "gea ci logs main --host h.example/gitea -R o/r",
        ),
    ] {
        let saved = gitea_core::config::HostKey::parse(host).unwrap();
        let r = Resolved { host: saved, ..resolved(target) };
        assert_eq!(hint("logs", &r, globals), want, "{host} {target:?}");
        let out = rendered_on(
            view::verdict(&r, &views, repo_flag(&r, globals, FollowUp::Ci)).unwrap_err(),
            &r,
        );
        assert!(out.contains(&format!("1. {want}  (")), "{target:?}:\n{out}");
        let out = rendered_on(no_runs_error(&r, globals, None), &r);
        let watch = want.replacen("logs", "watch", 1);
        assert!(out.contains(&watch), "{target:?}: no `{watch}` in\n{out}");
    }
}

/// Bug this prevents: `ci.yml@refs/heads/main` and `ci.yml@refs/tags/v1`, both `push`, drawn
/// as two identical `ci.yml` lines. `latest_per_workflow` keeps both, so the names must differ.
#[test]
fn same_file_same_event_on_two_refs_is_told_apart_by_the_ref() {
    let at = |id: i64, file_ref: &str, event: &str| {
        run_with(id, "x", event, "completed", "success", json!({ "path": file_ref }))
    };
    let main = at(1, "ci.yml@refs/heads/main", "push");
    let tag = at(2, "ci.yml@refs/tags/v1", "push");
    let pr = at(3, "ci.yml@refs/pull/7/merge", "pull_request");
    let lint = at(4, "lint.yml@refs/heads/main", "push");
    assert_eq!(
        view::names(&[&main, &tag, &pr, &lint]),
        ["ci.yml (push, main)", "ci.yml (push, v1)", "ci.yml (pull_request)", "lint.yml"]
    );
    // One event per file needs no qualifier, and the event alone when that tells them apart.
    assert_eq!(view::names(&[&main, &pr]), ["ci.yml (push)", "ci.yml (pull_request)"]);
    assert_eq!(view::names(&[&main]), ["ci.yml"]);
}

#[test]
fn the_empty_note_says_why_and_names_the_workflows_a_filter_missed() {
    let note = no_runs_message(&resolved(Some("2626")), &[], None);
    assert!(
        note.starts_with("no Actions runs for f36d1a7 (PR #2626 (renovate/zip-9.x))"),
        "{note}"
    );
    assert!(note.contains("`on:` filters"), "{note}");

    let runs = vec![run(1, "ci.yml", "completed", "success"), run(2, "lint.yml", "queued", "")];
    let note = no_runs_message(&resolved(None), &runs, Some("nope.yml"));
    assert!(note.contains("no run of nope.yml") && note.ends_with("ci.yml, lint.yml"), "{note}");
}

// ---------------------------------------------------------------------------------- gather

/// Jobs are fetched for the failed and the pending run only — a run that passed or was skipped
/// costs nothing — and a waiting job is explained.
#[tokio::test]
async fn jobs_are_fetched_only_for_failed_and_pending_runs() {
    let runs = vec![
        run(6442, "ci.yml", "completed", "failure"),
        run(6443, "review.yml", "queued", ""),
        run(6444, "pr-title.yml", "completed", "success"),
        run(6445, "docs.yml", "completed", "skipped"),
    ];
    let fake = on(
        on(
            testing::transport(),
            "GET",
            &jobs_path(6442),
            Canned::json(
                200,
                jobs_body(&[
                    job(1, "Fast Checks", "completed", "failure"),
                    job(2, "Docs", "completed", "success"),
                ]),
            ),
        ),
        "GET",
        &jobs_path(6443),
        Canned::json(
            200,
            jobs_body(&[{
                let mut j = job(3, "review", "queued", "");
                j.labels = vec!["duck-runner-huge".into()];
                j
            }]),
        ),
    );
    let fake = Arc::new(on(
        fake,
        "GET",
        "/api/v1/repos/o/r/actions/runners",
        Canned::json(200, r#"{"runners":[]}"#),
    ));
    let selected = select(&runs, false, None);
    let views = view::gather(&testing::api(fake.clone()), &slug(), &selected, true).await.unwrap();

    let jobs_calls: Vec<String> =
        fake.calls().into_iter().map(|c| c.path).filter(|p| p.ends_with("/jobs")).collect();
    assert_eq!(jobs_calls, [jobs_path(6442), jobs_path(6443)]);
    assert_eq!(views[0].failed_jobs.iter().map(|j| j.id.get()).collect::<Vec<_>>(), [1]);
    assert!(views[1].waiting[0].contains("duck-runner-huge"), "{:?}", views[1].waiting);
    assert!(views[2].failed_jobs.is_empty() && views[2].waiting.is_empty());
}

/// `--json` prints no diagnosis, so it must not pay for one: only the failed run's jobs, which
/// the error names, are fetched.
#[tokio::test]
async fn without_a_diagnosis_a_pending_run_costs_nothing() {
    let runs = vec![run(6442, "ci.yml", "completed", "failure"), run(6443, "x.yml", "queued", "")];
    let fake = Arc::new(on(
        testing::transport(),
        "GET",
        &jobs_path(6442),
        Canned::json(200, jobs_body(&[job(1, "build", "completed", "failure")])),
    ));
    let selected = select(&runs, false, None);
    view::gather(&testing::api(fake.clone()), &slug(), &selected, false).await.unwrap();
    assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
}

// ------------------------------------------------------------------------------- the views

fn timed(id: i64, file: &str, conclusion: &str, seconds: u32) -> ActionWorkflowRun {
    run_with(
        id,
        file,
        "pull_request",
        "completed",
        conclusion,
        json!({
            "started_at": "2026-10-09T10:00:00Z",
            "completed_at": format!("2026-10-09T10:{:02}:{:02}Z", seconds / 60, seconds % 60),
        }),
    )
}

fn mixed_runs() -> Vec<ActionWorkflowRun> {
    vec![
        timed(6442, "ci.yml", "failure", 404),
        run(6443, "claude-code-review.yml", "queued", ""),
        timed(6444, "pr-title.yml", "success", 12),
        run(6445, "docs.yml", "completed", "skipped"),
        run_with(6446, "build.yml", "push", "in_progress", "", json!({})),
        run_with(6447, "build.yml", "pull_request", "completed", "cancelled", json!({})),
    ]
}

fn mixed_views(runs: &[ActionWorkflowRun]) -> Vec<RunView<'_>> {
    let mut views: Vec<RunView<'_>> =
        select(runs, false, None).into_iter().map(RunView::bare).collect();
    for v in &mut views {
        match v.run.id.get() {
            6442 => {
                v.failed_jobs = vec![
                    job(33898, "Fast Checks (fmt + static lints)", "completed", "failure"),
                    job(33900, "Build - workspace", "completed", "failure"),
                ]
            }
            6443 => {
                v.waiting = vec![
                    "job review requires runs-on duck-runner-huge, but no runner matches all \
                     labels. The job will wait indefinitely. no runner is visible to this \
                     repository"
                        .into(),
                ]
            }
            _ => {}
        }
    }
    views
}

/// The view the design draws: failed first with its failed jobs, then pending with its waiting
/// diagnosis, then passed (skipped among them), and the next command last. A workflow with runs
/// for two events is told apart by the event.
#[test]
fn status_human_output_golden() {
    let runs = mixed_runs();
    let views = mixed_views(&runs);
    let next =
        view::next_verb(&views).map(|v| hint(v, &resolved(Some("2626")), &GlobalOpts::default()));
    assert_eq!(next.as_deref(), Some("gea ci logs 2626 --host git.example.org"));
    insta::assert_snapshot!(view::render(
        &resolved(Some("2626")),
        &views,
        &testing::term(),
        next.as_deref()
    ));
}

#[test]
fn status_human_output_when_all_is_well_has_no_next_line() {
    let runs = vec![timed(1, "ci.yml", "success", 61), run(2, "docs.yml", "completed", "skipped")];
    let views: Vec<RunView<'_>> =
        select(&runs, false, None).into_iter().map(RunView::bare).collect();
    assert_eq!(view::next_verb(&views), None);
    insta::assert_snapshot!(view::render(&resolved(None), &views, &testing::term(), None));
}

#[test]
fn status_human_output_pending_suggests_watch() {
    let runs = vec![timed(1, "ci.yml", "success", 61), run(2, "lint.yml", "in_progress", "")];
    let views: Vec<RunView<'_>> =
        select(&runs, false, None).into_iter().map(RunView::bare).collect();
    let next =
        view::next_verb(&views).map(|v| hint(v, &resolved(Some("main")), &GlobalOpts::default()));
    insta::assert_snapshot!(view::render(
        &resolved(Some("main")),
        &views,
        &testing::term(),
        next.as_deref()
    ));
}

/// No runs: the header alone (the note goes to stderr), and exit 0.
#[test]
fn status_human_output_for_a_commit_with_no_runs() {
    let out = view::render(&resolved(Some("2626")), &[], &testing::term(), None);
    insta::assert_snapshot!(out);
    assert!(view::verdict(&resolved(Some("2626")), &[], None).is_ok());
}

fn json_of(selected: &[&ActionWorkflowRun], fields: &str) -> String {
    testing::emitted(&testing::json_globals(fields), RUN_FIELDS, &testing::term(), |e| {
        e.json(selected)
    })
}

#[test]
fn status_json_output_golden() {
    let runs = mixed_runs();
    let selected = select(&runs, false, None);
    insta::assert_snapshot!(json_of(&selected, "id,run_number,status,conclusion,event"));
    assert_eq!(json_of(&[], "id").trim(), "[]");
}

// ----------------------------------------------------------------------------- exit codes

#[test]
fn a_failed_run_is_ci_failed_exit_1_naming_its_failed_jobs() {
    let runs = mixed_runs();
    let views = mixed_views(&runs);
    let err = view::verdict(&resolved(Some("2626")), &views, None).unwrap_err();
    assert_eq!(err.exit_code(), 1);
    let ErrorKind::CiFailed { target, sha, failed, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!((target.as_deref(), sha.as_str()), (Some("2626"), SHA));
    // A failure outranks a pending sibling; cancelled is a failure too. In display order.
    assert_eq!(failed.iter().map(|f| f.id.get()).collect::<Vec<_>>(), [6447, 6442]);
    assert_eq!(failed[1].failed_jobs, ["Fast Checks (fmt + static lints)", "Build - workspace"]);
    assert_eq!((failed[0].workflow.as_str(), failed[1].workflow.as_str()), ("build.yml", "ci.yml"));
}

#[test]
fn an_unfinished_run_is_ci_pending_exit_8() {
    let runs = [run(1, "ci.yml", "completed", "success"), run(2, "lint.yml", "waiting", "")];
    let views: Vec<RunView<'_>> = runs.iter().map(RunView::bare).collect();
    let err = view::verdict(&resolved(None), &views, None).unwrap_err();
    assert_eq!(err.exit_code(), 8);
    let ErrorKind::CiPending { target, pending, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!((target, pending.as_slice()), (&None, &["lint.yml".to_owned()][..]));
}

#[test]
fn skipped_counts_as_success() {
    let runs =
        [run(1, "ci.yml", "completed", "success"), run(2, "docs.yml", "completed", "skipped")];
    let views: Vec<RunView<'_>> = runs.iter().map(RunView::bare).collect();
    assert!(view::verdict(&resolved(None), &views, None).is_ok());
}

/// Bug this prevents: `--all`, a display flag, changing the exit code. A run that failed and
/// was rerun green is shown under `--all`, marked superseded, but the commit is green: exit 0
/// and no `next:` line, exactly as without `--all`.
#[test]
fn all_shows_a_superseded_failure_without_letting_it_into_the_verdict() {
    let runs = vec![timed(10, "ci.yml", "failure", 30), timed(12, "ci.yml", "success", 61)];
    let shown = select(&runs, true, None);
    let mut views: Vec<RunView<'_>> = shown.iter().copied().map(RunView::bare).collect();
    view::mark_superseded(&mut views, &runs, None);
    assert_eq!(
        views.iter().map(|v| (v.run.id.get(), v.superseded)).collect::<Vec<_>>(),
        [(10, true), (12, false)]
    );
    assert!(view::verdict(&resolved(None), &views, None).is_ok());
    assert_eq!(view::next_verb(&views), None);
    let out = view::render(&resolved(None), &views, &testing::term(), None);
    assert!(out.contains("ci.yml (superseded)"), "{out}");
    assert!(!out.contains("next:"), "{out}");
    insta::assert_snapshot!(out);
    // --json under --all lists every run, superseded included; the exit code above is unchanged.
    let json = json_of(&shown, "id,conclusion");
    assert!(json.contains("10") && json.contains("12"), "{json}");
}

/// The other direction: a green run superseded by a red rerun is still red under `--all`.
#[test]
fn all_still_fails_when_the_newest_run_failed() {
    let runs =
        vec![run(10, "ci.yml", "completed", "success"), run(12, "ci.yml", "completed", "failure")];
    let mut views: Vec<RunView<'_>> =
        select(&runs, true, None).into_iter().map(RunView::bare).collect();
    view::mark_superseded(&mut views, &runs, None);
    let err = view::verdict(&resolved(None), &views, None).unwrap_err();
    let ErrorKind::CiFailed { failed, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!(failed.iter().map(|f| f.id.get()).collect::<Vec<_>>(), [12]);
    assert_eq!(view::next_verb(&views), Some("logs"));
}

// ------------------------------------------------------------------------------- -R advice

fn rendered(err: &gitea_core::error::Error) -> String {
    gitea_core::error::render::render(err, gitea_core::error::render::Color::Never)
}

/// `err` as the user sees it: named, as every failure is on its way out, with the instance `r`
/// ran against.
fn rendered_on(err: gitea_core::error::Error, r: &Resolved) -> String {
    rendered(&err.on_instance(r.host.to_string()))
}

fn red_views(runs: &[ActionWorkflowRun]) -> Vec<RunView<'_>> {
    runs.iter().map(RunView::bare).collect()
}

/// Bug this prevents: the `next:` line and the error under it naming two different commands —
/// `next: gea ci logs` above `gea ci logs -R o/r`, or `-R` pasted after a URL that already
/// names its repository. Both now follow [`repo_flag`].
#[test]
fn error_advice_carries_r_exactly_when_the_next_line_does() {
    let runs = [run(1, "ci.yml", "completed", "failure")];
    let views = red_views(&runs);
    let check = |target: Option<&str>, globals: &GlobalOpts, want: &str| {
        let r = resolved(target);
        let err = view::verdict(&r, &views, repo_flag(&r, globals, FollowUp::Ci)).unwrap_err();
        let ErrorKind::CiFailed { repo, .. } = err.kind() else { panic!("{err:?}") };
        assert_eq!(repo.is_some(), want.contains(" -R "));
        let out = rendered_on(err, &r);
        let next = hint("logs", &r, globals);
        assert_eq!(next, want);
        assert!(out.contains(&format!("1. {want}  (")), "advice is not `{want}`:\n{out}");
    };
    let here = GlobalOpts::default();
    let flagged = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    // In a checkout, no -R: the repository comes from the checkout, where the command reruns.
    check(None, &here, "gea ci logs --host git.example.org");
    check(Some("2626"), &here, "gea ci logs 2626 --host git.example.org");
    // With -R, the advice keeps it.
    check(None, &flagged, "gea ci logs --host git.example.org -R o/r");
    check(Some("main"), &flagged, "gea ci logs main --host git.example.org -R o/r");
    // A URL names its repository; -R after it would be noise at best.
    let url = "https://git.example.org/o/r/pulls/7";
    check(Some(url), &flagged, &format!("gea ci logs {url} --host git.example.org"));
    check(Some(url), &here, &format!("gea ci logs {url} --host git.example.org"));
    // A scheme-relative URL names its repository too.
    let url = "//git.example.org/o/r/pulls/7";
    check(Some(url), &flagged, &format!("gea ci logs {url} --host git.example.org"));
}

/// Bug this prevents: a hint naming a pull request typed as a URL with credentials in it as
/// `https://<redacted>@…?token=<redacted>`, a command that cannot run when pasted, and a branch
/// with shell metacharacters printed bare. The `next:` line and the error's advice both drop the
/// credentials and quote what a shell would split.
#[test]
fn hints_and_advice_are_pasteable() {
    let runs = [run(1, "ci.yml", "completed", "failure")];
    let views = red_views(&runs);
    let g = GlobalOpts::default();
    for (selector, want) in [
        (
            "https://<redacted>@h/o/r/pulls/7?token=<redacted>",
            "gea ci logs https://h/o/r/pulls/7 --host git.example.org",
        ),
        (
            "https://<redacted>@h/o/r/pulls/7?token=<redacted>&tab=files",
            "gea ci logs 'https://h/o/r/pulls/7?tab=files' --host git.example.org",
        ),
        ("//<redacted>@h/o/r/pulls/7", "gea ci logs //h/o/r/pulls/7 --host git.example.org"),
        ("fix/$(rm -rf x)", "gea ci logs 'fix/$(rm -rf x)' --host git.example.org"),
        ("it's", r"gea ci logs 'it'\''s' --host git.example.org"),
    ] {
        let r = resolved(Some(selector));
        assert_eq!(hint("logs", &r, &g), want, "{selector}");
        let out = rendered_on(
            view::verdict(&r, &views, repo_flag(&r, &g, FollowUp::Ci)).unwrap_err(),
            &r,
        );
        assert!(out.contains(&format!("1. {want}  (")), "{selector}:\n{out}");
        assert!(!out.contains("gea ci rerun https://<redacted>"), "{out}");
    }
}

/// The same rule for pending and for no runs at all.
#[test]
fn pending_and_no_runs_advice_follow_the_same_r_rule() {
    let runs = [run(1, "ci.yml", "in_progress", "")];
    let views = red_views(&runs);
    let flagged = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    let here = GlobalOpts::default();
    let r = resolved(Some("main"));
    let out = rendered(&view::verdict(&r, &views, repo_flag(&r, &here, FollowUp::Ci)).unwrap_err());
    assert!(out.contains("1. gea ci watch main  ("), "{out}");
    let out =
        rendered(&view::verdict(&r, &views, repo_flag(&r, &flagged, FollowUp::Ci)).unwrap_err());
    assert!(out.contains("1. gea ci watch main --host git.example.org -R o/r  ("), "{out}");

    let out = rendered(&no_runs_error(&r, &here, None));
    assert!(out.contains("gea ci watch main --appear-timeout"), "{out}");
    let out = rendered(&no_runs_error(&r, &flagged, None));
    assert!(
        out.contains("gea ci watch main --host git.example.org -R o/r --appear-timeout"),
        "{out}"
    );
}

// ------------------------------------------------------------------------------------ logs

fn two_workflows() -> FakeTransport {
    // The workflow files the repository has: `nope.yml` is one with no run on the commit.
    let files = r#"[{"name":"ci.yml","path":".gitea/workflows/ci.yml","type":"file"},
        {"name":"release.yml","path":".gitea/workflows/release.yml","type":"file"},
        {"name":"nope.yml","path":".gitea/workflows/nope.yml","type":"file"}]"#;
    let fake = on(
        testing::transport(),
        "GET",
        "/api/v1/repos/o/r/contents/.gitea/workflows",
        Canned::json(200, files),
    );
    let fake = on(
        fake,
        "GET",
        "/api/v1/repos/o/r/contents/.github/workflows",
        Canned::json(404, r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#),
    );
    on(
        on(
            fake,
            "GET",
            &jobs_path(6442),
            Canned::json(
                200,
                jobs_body(&[
                    job(11, "build", "completed", "failure"),
                    job(12, "lint", "completed", "success"),
                ]),
            ),
        ),
        "GET",
        &jobs_path(6450),
        Canned::json(
            200,
            jobs_body(&[
                job(21, "build", "completed", "success"),
                job(22, "publish", "completed", "success"),
            ]),
        ),
    )
}

fn logs_runs() -> Vec<ActionWorkflowRun> {
    vec![
        run(6442, "ci.yml", "completed", "failure"),
        run(6450, "release.yml", "completed", "success"),
    ]
}

/// By default only failed jobs, and jobs are listed only for the runs that failed.
#[tokio::test]
async fn logs_default_to_the_failed_jobs_of_the_failed_runs() {
    let runs = logs_runs();
    let selected = select(&runs, false, None);
    let fake = Arc::new(two_workflows());
    let picked =
        logs::pick(&testing::api(fake.clone()), &slug(), &selected, false, None).await.unwrap();
    assert_eq!(picked.iter().map(|(_, j)| j.id.get()).collect::<Vec<_>>(), [11]);
    assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
}

#[tokio::test]
async fn logs_all_prints_every_job_of_every_run() {
    let runs = logs_runs();
    let selected = select(&runs, false, None);
    let picked =
        logs::pick(&testing::api(Arc::new(two_workflows())), &slug(), &selected, true, None)
            .await
            .unwrap();
    assert_eq!(picked.iter().map(|(_, j)| j.id.get()).collect::<Vec<_>>(), [11, 12, 21, 22]);
}

/// Bug this prevents: `--job build` silently picking one of two workflows' `build` jobs. It is
/// refused, and every candidate is labelled with its workflow so the next attempt can pass an id.
#[tokio::test]
async fn a_job_name_ambiguous_across_workflows_is_refused_with_labelled_candidates() {
    let runs = logs_runs();
    let selected = select(&runs, false, None);
    let api = testing::api(Arc::new(two_workflows()));
    let err = logs::pick(&api, &slug(), &selected, false, Some(&JobRef::Name("build".into())))
        .await
        .unwrap_err();
    assert_eq!(err.exit_code(), 2);
    let msg = err.to_string();
    assert!(
        msg.contains("ci.yml / build (id 11)") && msg.contains("release.yml / build (id 21)"),
        "{msg}"
    );

    // A unique name, or the id, picks across runs — including a run that passed.
    let picked = logs::pick(&api, &slug(), &selected, false, Some(&JobRef::Name("publish".into())))
        .await
        .unwrap();
    assert_eq!((picked[0].0.id.get(), picked[0].1.id.get()), (6450, 22));
    let picked = logs::pick(&api, &slug(), &selected, false, Some(&JobRef::Id(JobId::new(21))))
        .await
        .unwrap();
    assert_eq!(picked[0].1.name, "build");
}

/// Bug this prevents: `--job deploy` matching no job across two runs and answering "the run has
/// no jobs" or "the jobs are" as if one run had been searched. The hint says runs, and a
/// reporter with one line to spare keeps it: the jobs there are is the only useful detail.
#[tokio::test]
async fn a_job_missing_from_several_runs_says_runs_and_keeps_the_jobs_in_one_line() {
    let runs = logs_runs();
    let selected = select(&runs, false, None);
    assert!(selected.len() > 1, "the case is about several runs");
    let api = testing::api(Arc::new(two_workflows()));
    let err = logs::pick(&api, &slug(), &selected, false, Some(&JobRef::Name("deploy".into())))
        .await
        .unwrap_err();
    assert_eq!(err.exit_code(), 5, "{err}");
    let hint = err.ctx.hint.clone().unwrap_or_default();
    assert!(hint.starts_with("the jobs in the 2 runs searched are: "), "{hint}");
    assert!(!hint.contains("the run "), "{hint}");
    let line = gitea_core::error::render::error_line(&err);
    assert!(line.starts_with("there is no job \"deploy\"; the jobs in the 2 runs"), "{line}");
    assert!(line.contains("release.yml / build (id 21)"), "{line}");
    let refusal = crate::args::Refusal::from(err);
    assert!(refusal.to_string().contains("release.yml / build (id 21)"), "{refusal}");
}

#[test]
fn every_log_is_headed_with_its_workflow_run_and_job() {
    let runs = logs_runs();
    let picked = vec![
        (&runs[0], job(11, "build", "completed", "failure")),
        (&runs[1], job(21, "build", "completed", "success")),
    ];
    let out = logs::assemble(&picked, &["one".to_owned(), "two\n".to_owned()]);
    assert_eq!(
        out,
        "==> ci.yml / build (run 6442, job 11) <==\none\n==> release.yml / build (run 6450, job 21) <==\ntwo\n"
    );
}

// ----------------------------------------------------------------------------------- watch

fn poll(appear: u64) -> Poll<'static> {
    Poll {
        workflow: None,
        interval: Duration::from_secs(1),
        appear_timeout: Duration::from_secs(appear),
    }
}

/// Bug this prevents: a watch loop that re-polls without sleeping. Every poll that does not
/// return is followed by exactly one sleep of `--interval`, and each change is reported once.
#[tokio::test]
async fn watch_sleeps_between_every_poll_and_reports_each_change() {
    let replies = [
        vec![run(1, "ci.yml", "queued", ""), run(2, "lint.yml", "in_progress", "")],
        vec![run(1, "ci.yml", "in_progress", ""), run(2, "lint.yml", "in_progress", "")],
        vec![run(1, "ci.yml", "completed", "failure"), run(2, "lint.yml", "completed", "success")],
    ]
    .iter()
    .map(|r| Canned::json(200, runs_body(r)))
    .collect();
    let fake = Arc::new(testing::transport().on_sequence(testing::method("GET"), RUNS, replies));
    let slept = Cell::new(Vec::<Duration>::new());
    let mut said = Vec::new();
    let runs = follow(
        &testing::api(fake.clone()),
        &resolved(None),
        &poll(60),
        |d| {
            let mut v = slept.take();
            v.push(d);
            slept.set(v);
            std::future::ready(())
        },
        |line| said.push(line.to_owned()),
    )
    .await
    .unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(fake.call_count(), 3);
    assert_eq!(slept.take(), [Duration::from_secs(1); 2]);
    assert_eq!(
        said,
        [
            "ci.yml: queued → in_progress",
            "ci.yml: in_progress → failure",
            "lint.yml: in_progress → success"
        ]
    );
    assert!(fake.calls()[0].query.contains(&format!("head_sha={SHA}")));
}

/// Right after a push there may be no runs yet. The loop keeps polling — sleeping each time —
/// until `--appear-timeout`, then answers the empty list for `status` to report.
#[tokio::test]
async fn watch_waits_for_runs_to_appear_then_gives_up() {
    let fake = Arc::new(on_fn(testing::transport(), "GET", RUNS, |_| {
        Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#)
    }));
    let sleeps = Cell::new(0);
    let mut said = Vec::new();
    let runs = follow(
        &testing::api(fake.clone()),
        &resolved(None),
        &poll(2),
        |_| {
            sleeps.set(sleeps.get() + 1);
            std::future::ready(())
        },
        |line| said.push(line.to_owned()),
    )
    .await
    .unwrap();
    assert!(runs.is_empty());
    assert_eq!((fake.call_count(), sleeps.get()), (3, 2));
    assert_eq!(said.len(), 1, "announced once, not every poll: {said:?}");
    assert!(said[0].contains("waiting up to 2s"), "{said:?}");

    // Giving up is not success. Bug this prevents: `gea ci watch && gea pr merge` merging a
    // commit no workflow ever ran on, because an empty selection exited 0.
    let err = appeared(&runs, &resolved(Some("main")), &GlobalOpts::default(), None).unwrap_err();
    assert_eq!(err.exit_code(), 8);
    let ErrorKind::CiNoRuns { repo, target, sha, workflow, .. } = err.kind() else {
        panic!("{err:?}")
    };
    assert_eq!(
        (repo, target.as_deref(), sha.as_str(), workflow),
        (&None, Some("main"), SHA, &None)
    );
}

/// A `--workflow` that matches none of the commit's runs gives up the same way, and says which
/// workflow it was waiting for.
#[test]
fn watch_gives_up_on_a_workflow_filter_that_matches_nothing() {
    let runs = vec![run(1, "ci.yml", "completed", "success")];
    let err =
        appeared(&runs, &resolved(None), &GlobalOpts::default(), Some("nope.yml")).unwrap_err();
    assert_eq!(err.exit_code(), 8);
    let ErrorKind::CiNoRuns { workflow, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!(workflow.as_deref(), Some("nope.yml"));
    assert_eq!(appeared(&runs, &resolved(None), &GlobalOpts::default(), None).unwrap().len(), 1);
}

/// Bug this prevents: transitions matched across polls by display name. When a second
/// `ci.yml` (another ref, same event) appears, the first one's name gains a qualifier; matched by
/// name it would read as a brand-new run, and two same-named runs would swap transitions.
#[test]
fn watch_matches_runs_across_polls_by_identity_not_name() {
    let at = |id: i64, file_ref: &str, status: &str, conclusion: &str| {
        run_with(id, "x", "push", status, conclusion, json!({ "path": file_ref }))
    };
    let main_queued = at(1, "ci.yml@refs/heads/main", "queued", "");
    let before = states(&[&main_queued]);
    let main_running = at(1, "ci.yml@refs/heads/main", "in_progress", "");
    let tag_queued = at(2, "ci.yml@refs/tags/v1", "queued", "");
    let now = states(&[&main_running, &tag_queued]);
    assert_eq!(
        changes(&before, &now),
        ["ci.yml (push, main): queued → in_progress", "ci.yml (push, v1): queued"]
    );

    // Both present on both polls, only one moves: the transition lands on the right one.
    let tag_done = at(2, "ci.yml@refs/tags/v1", "completed", "failure");
    let later = states(&[&main_running, &tag_done]);
    assert_eq!(changes(&now, &later), ["ci.yml (push, v1): queued → failure"]);
}

/// **Security.** Bug this prevents: a run's status word, which the server sends, printed raw
/// in `ci watch`'s transition line, so a crafted one could drive the terminal. It is defanged
/// where the observation is made, as `pr checks --watch`'s is.
#[test]
fn watch_defangs_a_run_outcome() {
    let hostile = run(1, "ci.yml", "completed", "fail\x1b]0;x\x07");
    let now = states(&[&hostile]);
    assert_eq!(now[0].outcome, "fail^[]0;x^G");
}

/// A run that appears after a few empty polls is followed like any other.
#[tokio::test]
async fn watch_follows_a_run_that_appears_late() {
    let replies = vec![
        Canned::json(200, runs_body(&[])),
        Canned::json(200, runs_body(&[run(1, "ci.yml", "queued", "")])),
        Canned::json(200, runs_body(&[run(1, "ci.yml", "completed", "success")])),
    ];
    let fake = Arc::new(testing::transport().on_sequence(testing::method("GET"), RUNS, replies));
    let sleeps = Cell::new(0);
    let runs = follow(
        &testing::api(fake.clone()),
        &resolved(None),
        &poll(5),
        |_| {
            sleeps.set(sleeps.get() + 1);
            std::future::ready(())
        },
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(runs[0].conclusion, "success");
    assert_eq!((fake.call_count(), sleeps.get()), (3, 2));
}

/// An appear timeout of 0 gives up on the first empty poll, without sleeping.
#[tokio::test]
async fn watch_with_no_appear_timeout_gives_up_at_once() {
    let fake = Arc::new(on_fn(testing::transport(), "GET", RUNS, |_| {
        Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#)
    }));
    let sleeps = Cell::new(0);
    let runs = follow(
        &testing::api(fake.clone()),
        &resolved(None),
        &poll(0),
        |_| {
            sleeps.set(sleeps.get() + 1);
            std::future::ready(())
        },
        |_| {},
    )
    .await
    .unwrap();
    assert!(runs.is_empty());
    assert_eq!((fake.call_count(), sleeps.get()), (1, 0));
}

// ----------------------------------------------------------------------------------- rerun

/// Only the failed run is rerun, and through the failed-jobs route `run rerun --failed` uses.
#[tokio::test]
async fn rerun_hits_the_failed_jobs_route_for_failed_runs_only() {
    let fake = Arc::new(on(
        testing::transport(),
        "POST",
        &format!("{RUNS}/6442/rerun-failed-jobs"),
        testing::empty(),
    ));
    let runs = vec![
        run(6442, "ci.yml", "completed", "failure"),
        run(6443, "lint.yml", "in_progress", ""),
        run(6444, "docs.yml", "completed", "success"),
    ];
    let selected = select(&runs, false, None);
    let mut said = Vec::new();
    let reruns =
        rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |l| said.push(l.to_owned()))
            .await;
    assert_eq!(reruns.into_result(&resolved(None), None).unwrap(), 1);
    assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
    assert_eq!(said, ["reran failed jobs of ci.yml (run 6442)"]);
}

/// Bug this prevents: a run with no conclusion, or one this build cannot read, sent to the
/// rerun route, which Gitea refuses for a run that did not fail; and that one refusal stopping
/// the loop, so the failed runs after it were never rerun. Only a failed run is rerun, every one
/// is tried, and a refusal fails the command afterwards, said once: in that error, naming the
/// run, as the target executor lists a failed target, not as it happens as well.
#[tokio::test]
async fn every_failed_run_is_rerun_and_a_refusal_fails_the_command_after_the_rest() {
    let fake = on(
        testing::transport(),
        "POST",
        &format!("{RUNS}/6442/rerun-failed-jobs"),
        Canned::json(409, r#"{"message":"this run cannot be rerun"}"#),
    );
    let fake =
        Arc::new(on(fake, "POST", &format!("{RUNS}/6445/rerun-failed-jobs"), testing::empty()));
    let runs = vec![
        run(6442, "ci.yml", "completed", "failure"),
        run(6445, "lint.yml", "completed", "cancelled"),
        run(6446, "odd.yml", "completed", "stale"),
        run(6447, "none.yml", "completed", ""),
    ];
    let selected = select(&runs, false, None);
    let mut said = Vec::new();
    let reruns =
        rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |l| said.push(l.to_owned()))
            .await;
    assert_eq!(reruns.reran, 1);
    let paths: Vec<String> = fake.calls().into_iter().map(|c| c.path).collect();
    assert_eq!(
        paths,
        [format!("{RUNS}/6442/rerun-failed-jobs"), format!("{RUNS}/6445/rerun-failed-jobs")]
    );
    assert_eq!(said.len(), 3, "{said:?}");
    assert_eq!(said[0], "reran failed jobs of lint.yml (run 6445)");
    assert!(said[1].starts_with("skipped none.yml (run 6447): "), "{said:?}");
    assert!(said[2].starts_with("skipped odd.yml (run 6446): "), "{said:?}");
    // For a target pinned to a commit, the retry carries the note beside it.
    let note = "pinned to commit f36d1a7; pushes to the branch are not followed";
    let pinned = Resolved { note: Some(note.into()), ..resolved(Some(SHA)) };
    let err = reruns.into_result(&pinned, None).unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    let ErrorKind::TargetsFailed { failed, total, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!((failed.len(), *total), (1, 2), "{err}");
    let text = rendered(&err);
    assert_eq!(text.matches("ci.yml (run 6442)").count(), 1, "{text}");
    let retry = text.lines().find(|l| l.contains("gea ci rerun")).expect("a retry");
    assert!(!retry.contains("pinned"), "{text}");
    assert!(text.lines().any(|l| l.trim() == format!("note: {note}")), "{text}");
}

/// Bug this prevents: a refusal said as it happened, then lost when a refused token stopped
/// the loop on a later run, since the token's error is the answer. As the target executor
/// does, what failed before the stop and what was not tried are said beside that error.
#[tokio::test]
async fn a_refusal_before_a_stop_is_said_beside_it() {
    let fake = on(
        testing::transport(),
        "POST",
        &format!("{RUNS}/6442/rerun-failed-jobs"),
        Canned::json(409, r#"{"message":"this run cannot be rerun"}"#),
    );
    let fake = Arc::new(on(
        fake,
        "POST",
        &format!("{RUNS}/6446/rerun-failed-jobs"),
        Canned::json(401, r#"{"message":"token is required"}"#),
    ));
    let runs = vec![
        run(6442, "ci.yml", "completed", "failure"),
        run(6445, "lint.yml", "completed", "failure"),
        run(6446, "docs.yml", "completed", "failure"),
    ];
    let selected = select(&runs, false, None);
    let mut said = Vec::new();
    let reruns =
        rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |l| said.push(l.to_owned()))
            .await;
    assert_eq!(fake.call_count(), 2, "{:?}", fake.calls());
    let err = reruns.into_result(&resolved(None), None).unwrap_err();
    assert_eq!(err.exit_code(), 4, "{err}");
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].starts_with("failed: ci.yml (run 6442): "), "{said:?}");
    assert_eq!(
        said[1],
        "not tried: lint.yml (run 6445), which would fail the same way as docs.yml (run 6446)"
    );
}

/// Bug this prevents: `gea ci rerun` passing over a run whose conclusion it cannot read without a
/// word and exiting 0 with "no run failed", while `gea ci` fails the same commit for that run and
/// advises the rerun. The rerun says why it skips each such run, and when nothing could be rerun
/// it fails as `gea ci` does, with advice that does not send the reader back to `ci rerun`.
#[tokio::test]
async fn a_run_rerun_cannot_read_is_said_and_fails_when_nothing_was_rerun() {
    let runs =
        vec![run(6446, "odd.yml", "completed", "stale"), run(6447, "none.yml", "completed", "")];
    let selected = select(&runs, false, None);
    let fake = Arc::new(testing::transport());
    let mut said = Vec::new();
    let reruns =
        rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |l| said.push(l.to_owned()))
            .await;
    assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
    assert_eq!(said.len(), 2, "{said:?}");
    for (line, (file, id, conclusion)) in
        said.iter().zip([("none.yml", 6447, ""), ("odd.yml", 6446, "stale")])
    {
        assert!(line.starts_with(&format!("skipped {file} (run {id}): ")), "{line}");
        let reason = crate::args::actions::unreadable_reason(conclusion);
        assert!(line.contains(&reason), "{line}");
    }
    let err = reruns.into_result(&resolved(Some("main")), None).unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    let ErrorKind::CiFailed { failed, .. } = err.kind() else { panic!("{err:?}") };
    assert!(failed.iter().all(|f| f.unreadable.is_some()), "{failed:?}");
    let out = rendered(&err);
    assert!(!out.contains("gea ci rerun"), "{out}");

    // One run rerun beside them is a rerun that happened: the command succeeds.
    let fake = Arc::new(on(
        testing::transport(),
        "POST",
        &format!("{RUNS}/6442/rerun-failed-jobs"),
        testing::empty(),
    ));
    let runs = vec![
        run(6442, "ci.yml", "completed", "failure"),
        run(6446, "odd.yml", "completed", "stale"),
    ];
    let selected = select(&runs, false, None);
    let reruns = rerun_failed(&testing::api(fake), &slug(), &selected, |_| {}).await;
    assert_eq!(reruns.into_result(&resolved(Some("main")), None).unwrap(), 1);
}

/// `gea ci` names the reason in the advice too, so the two commands agree about such a run.
#[test]
fn ci_status_advice_explains_a_run_it_cannot_read_instead_of_a_rerun() {
    let runs = [run(6446, "odd.yml", "completed", "stale")];
    let views = red_views(&runs);
    let err = view::verdict(&resolved(Some("main")), &views, None).unwrap_err();
    let out = rendered(&err);
    assert!(!out.contains("gea ci rerun"), "{out}");
    // The advice is wrapped; the reason is read across its lines.
    let flat = out.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains(&crate::args::actions::unreadable_reason("stale")), "{out}");
}

/// Bug this prevents: a refused token, a missing permission, a rate limit or a failing server
/// on the first rerun reported once per failed run, each request sent anyway against a server
/// that had already said no to all of them. What every run would meet alike (`stops_the_reruns`,
/// which unlike several targets counts a 403 and every 5xx) is the command's answer at once;
/// the server refusing that one run moves the loop on to the next.
#[tokio::test]
async fn an_auth_failure_stops_the_reruns_at_once() {
    for (status, body) in [
        (401, r#"{"message":"token is required"}"#),
        (403, r#"{"message":"forbidden"}"#),
        (429, r#"{"message":"slow down"}"#),
        // Unlike several targets, a 403 and every 5xx stop the reruns too: a rerun permission
        // is the repository's, not one run's, and the next run would meet the same server.
        (500, "{}"),
        (501, "{}"),
        (502, "bad gateway"),
        (504, "gateway timeout"),
    ] {
        let fake = on(
            testing::transport(),
            "POST",
            &format!("{RUNS}/6442/rerun-failed-jobs"),
            Canned::json(status, body),
        );
        let fake =
            Arc::new(on(fake, "POST", &format!("{RUNS}/6445/rerun-failed-jobs"), testing::empty()));
        let runs = vec![
            run(6442, "ci.yml", "completed", "failure"),
            run(6445, "lint.yml", "completed", "cancelled"),
        ];
        let selected = select(&runs, false, None);
        let mut said = Vec::new();
        let reruns = rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |l| {
            said.push(l.to_owned())
        })
        .await;
        let paths: Vec<String> = fake.calls().into_iter().map(|c| c.path).collect();
        assert_eq!(paths, [format!("{RUNS}/6442/rerun-failed-jobs")], "{status}");
        assert_eq!(
            said,
            ["not tried: lint.yml (run 6445), which would fail the same way as ci.yml (run 6442)"],
            "{status}"
        );
        assert_eq!(reruns.reran, 0, "{status}");
        let err = reruns.into_result(&resolved(None), None).expect_err("stops at the first");
        assert_ne!(err.exit_code(), 0, "{status}");
    }
}

/// Bug this prevents: `gea ci rerun` forgetting the reruns that went through when the token or
/// the connection failed on a later run, so it printed no `next: gea ci watch …` for runs that
/// were running again. The loop still stops at that failure, which is the command's answer, but
/// the reruns before it are counted, and the hint is printed before the error.
#[tokio::test]
async fn an_auth_failure_after_a_rerun_keeps_the_rerun() {
    let fake = on(
        testing::transport(),
        "POST",
        &format!("{RUNS}/6442/rerun-failed-jobs"),
        testing::empty(),
    );
    let fake = on(
        fake,
        "POST",
        &format!("{RUNS}/6446/rerun-failed-jobs"),
        Canned::json(401, r#"{"message":"token is required"}"#),
    );
    let fake =
        Arc::new(on(fake, "POST", &format!("{RUNS}/6445/rerun-failed-jobs"), testing::empty()));
    let runs = vec![
        run(6442, "ci.yml", "completed", "failure"),
        run(6445, "lint.yml", "completed", "failure"),
        run(6446, "docs.yml", "completed", "failure"),
    ];
    let selected = select(&runs, false, None);
    let reruns = rerun_failed(&testing::api(fake.clone()), &slug(), &selected, |_| {}).await;
    let paths: Vec<String> = fake.calls().into_iter().map(|c| c.path).collect();
    assert_eq!(
        paths,
        [format!("{RUNS}/6442/rerun-failed-jobs"), format!("{RUNS}/6446/rerun-failed-jobs")]
    );
    assert_eq!(reruns.reran, 1);
    let err = reruns.into_result(&resolved(None), None).expect_err("the token failed");
    assert_eq!(err.exit_code(), 4, "{err}");
}

#[test]
fn run_ids_are_what_the_rerun_route_takes() {
    // `request_rerun` takes the run's database id, never its number.
    let r = run(6442, "ci.yml", "completed", "failure");
    assert_eq!(r.id, RunId::new(6442));
    assert_ne!(r.run_number, 6442);
}

/// Bug this prevents: `gea ci` exiting 0 for a run that finished with no conclusion or one this
/// build does not know, while `gea run view --exit-status` fails the same run. Both read one
/// verdict, so a script's "did it pass" gets the same answer from either.
#[test]
fn an_unreadable_conclusion_fails_as_run_exit_status_does() {
    for conclusion in ["", "stale", "action_required"] {
        let runs =
            [run(1, "ci.yml", "completed", "success"), run(2, "odd.yml", "completed", conclusion)];
        let views: Vec<RunView<'_>> = runs.iter().map(RunView::bare).collect();
        let err = view::verdict(&resolved(None), &views, None).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{conclusion:?}: {err}");
        let ErrorKind::CiFailed { failed, .. } = err.kind() else { panic!("{err:?}") };
        assert_eq!(failed.iter().map(|f| f.id.get()).collect::<Vec<_>>(), [2], "{conclusion:?}");
        assert_eq!(view::next_verb(&views), Some("logs"), "{conclusion:?}");
    }
}

/// Bug this prevents: `gea ci logs` wording a run with no readable conclusion as "concluded  but
/// no job in it failed", an empty conclusion in the middle of the sentence, while `gea ci` notes
/// the same run in other words. Both now say it in the one wording `unreadable_note` has.
#[test]
fn logs_words_an_unreadable_run_as_the_status_note_does() {
    for conclusion in ["", "stale"] {
        let runs = [run(7, "odd.yml", "completed", conclusion)];
        let selected: Vec<&ActionWorkflowRun> = runs.iter().collect();
        let said = logs::nothing_to_print(&resolved(None), &selected, false, None);
        let note = crate::args::actions::unreadable_note(7, conclusion);
        let reason = note.strip_prefix("note: run 7 ").expect("the note names the run");
        assert!(said.contains(reason), "{conclusion:?}: {said}");
        assert!(said.contains("`gea run view 7 --host git.example.org`"), "{conclusion:?}: {said}");
    }
    let runs = [run(8, "ci.yml", "completed", "cancelled")];
    let selected: Vec<&ActionWorkflowRun> = runs.iter().collect();
    let said = logs::nothing_to_print(&resolved(None), &selected, false, None);
    assert!(
        said.starts_with("ci.yml (run 8) concluded cancelled but no job in it failed"),
        "{said}"
    );
}

/// Bug this prevents: `gea ci logs -R o/r`, or `gea ci logs <pull request URL>`, naming
/// `gea run view 8`, which run from anywhere but the checkout reads another repository's run 8 or
/// none. A run id names no repository, so the command carries `-R` whenever the user named one,
/// always with the host, as saved, in `--host`.
#[test]
fn logs_names_run_view_with_the_repository_it_was_given() {
    let runs = [run(8, "ci.yml", "completed", "cancelled")];
    let selected: Vec<&ActionWorkflowRun> = runs.iter().collect();
    let flagged = GlobalOpts { repo: Some("o/r".parse().unwrap()), ..GlobalOpts::default() };
    let plain = GlobalOpts::default();
    let hosted = GlobalOpts { host: Some("other.example:3000".into()), ..GlobalOpts::default() };
    let url = Some("https://h/o/r/pulls/1");
    for (target, globals, host, want) in [
        (None, &flagged, "git.example.org", "`gea run view 8 --host git.example.org -R o/r`"),
        (None, &plain, "git.example.org", "`gea run view 8 --host git.example.org`"),
        (None, &plain, "other.example:3000", "`gea run view 8 --host other.example:3000`"),
        (url, &flagged, "git.example.org", "`gea run view 8 --host git.example.org -R o/r`"),
        (url, &plain, "other.example:3000", "`gea run view 8 --host other.example:3000 -R o/r`"),
        (None, &flagged, "h.example/gitea", "`gea run view 8 --host h.example/gitea -R o/r`"),
        (None, &hosted, "other.example:3000", "`gea run view 8 --host other.example:3000 -R o/r`"),
    ] {
        let host = gitea_core::config::HostKey::parse(host).unwrap();
        let resolved = Resolved { host, ..resolved(target) };
        let repo = repo_flag(&resolved, globals, FollowUp::Run);
        let said = logs::nothing_to_print(&resolved, &selected, false, repo.as_ref());
        assert!(said.contains(want), "{target:?} {}: {said}", resolved.host);
    }
}

// ------------------------------------------------------------------------- output contract

/// Every leaf, run whole: human (piped), `--json <fields>`, `--jq`, bare `--json`, the log text,
/// and the leaves that print no document.
#[test]
fn every_leaf_in_every_output_mode() {
    let runs = runs_body(&logs_runs());
    let fake = on_fn(two_workflows(), "GET", RUNS, move |call| testing::paged(call, &runs));
    let fake =
        on(fake, "GET", "/api/v1/repos/o/r/actions/jobs/11/logs", Canned::text(200, "boom\n"));
    let fake = on(fake, "POST", &format!("{RUNS}/6442/rerun-failed-jobs"), testing::empty());
    let fake = Arc::new(fake);

    let argv: [&[&str]; 13] = [
        &["ci", SHA],
        &["ci", SHA, "--json", "id,conclusion"],
        &["ci", "status", SHA, "--jq", ".[].id"],
        &["ci", "--json"],
        &["ci", SHA, "--workflow", "nope.yml", "--json", "id"],
        &["ci", "logs", SHA],
        &["ci", "logs", SHA, "--json"],
        &["ci", "logs", SHA, "--jq", "."],
        &["ci", "rerun", SHA],
        &["ci", "rerun", SHA, "--json", "id"],
        &["ci", "rerun", SHA, "--jq", "."],
        &["ci", "watch", SHA],
        &["ci", "watch", SHA, "--jq", ".[].id"],
    ];
    insta::assert_snapshot!(testing::output_report(&argv, &fake, testing::checkout));
}

/// Bug this prevents: `gea ci logs` for a commit with no matching run leaving an earlier run's
/// logs in `--output`'s file, read by a script as this commit's.
#[test]
fn logs_with_no_run_replace_an_old_output_file() {
    let runs = runs_body(&logs_runs());
    let fake = on_fn(two_workflows(), "GET", RUNS, move |call| testing::paged(call, &runs));
    let argv = ["ci", "logs", SHA, "--workflow", "nope.yml"];
    assert_eq!(testing::saved_over_stale(&argv, &Arc::new(fake), testing::checkout), "");
}

/// Bug this prevents: `gea ci logs` for a commit where nothing failed leaving an earlier run's
/// logs in `--output`'s file, read by a script as this commit's.
#[test]
fn logs_with_nothing_failed_replace_an_old_output_file() {
    let runs = runs_body(&logs_runs());
    let fake = on_fn(two_workflows(), "GET", RUNS, move |call| testing::paged(call, &runs));
    let argv = ["ci", "logs", SHA, "--workflow", "release.yml"];
    assert_eq!(testing::saved_over_stale(&argv, &Arc::new(fake), testing::checkout), "");
}

/// Bug this prevents: `gea ci rerun` with no run to look at, or no run that failed, leaving an
/// earlier rerun's `next:` line in `--output`'s file.
#[test]
fn rerun_with_nothing_to_rerun_replaces_an_old_output_file() {
    for workflow in ["nope.yml", "release.yml"] {
        let runs = runs_body(&logs_runs());
        let fake = on_fn(two_workflows(), "GET", RUNS, move |call| testing::paged(call, &runs));
        let argv = ["ci", "rerun", SHA, "--workflow", workflow];
        assert_eq!(
            testing::saved_over_stale(&argv, &Arc::new(fake), testing::checkout),
            "",
            "{workflow}"
        );
    }
}

/// Two runs refused are reported as the target executor reports several failed targets: exit 1,
/// naming each run and why, out of how many were tried. One refusal stays its own error.
#[tokio::test]
async fn several_refused_reruns_are_targets_failed() {
    let refuse = || Canned::json(409, r#"{"message":"this run cannot be rerun"}"#);
    let fake =
        on(testing::transport(), "POST", &format!("{RUNS}/6442/rerun-failed-jobs"), refuse());
    let fake = on(fake, "POST", &format!("{RUNS}/6445/rerun-failed-jobs"), refuse());
    let fake =
        Arc::new(on(fake, "POST", &format!("{RUNS}/6446/rerun-failed-jobs"), testing::empty()));
    let runs = vec![
        run(6442, "ci.yml", "completed", "failure"),
        run(6445, "lint.yml", "completed", "failure"),
        run(6446, "docs.yml", "completed", "failure"),
    ];
    let selected = select(&runs, false, None);
    let reruns = rerun_failed(&testing::api(fake), &slug(), &selected, |_| {}).await;
    assert_eq!(reruns.reran, 1);
    let err = reruns.into_result(&resolved(None), None).unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    let ErrorKind::TargetsFailed { failed, total, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!(*total, 3);
    let named: Vec<&str> = failed.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(named, ["ci.yml (run 6442)", "lint.yml (run 6445)"]);
}

/// Bug this prevents: the retry for several refused reruns naming the runs' labels
/// (`ci.yml (run 6442)`) as if `gea ci rerun` took them, unquoted. The retry is `gea ci rerun`
/// for the same target, which reruns whatever is still failed; refusals that share an exit
/// class keep it (`TargetsFailed`'s own tests pin the rule).
#[tokio::test]
async fn several_refused_reruns_retry_the_rerun_for_the_same_target() {
    let refuse = || Canned::json(409, r#"{"message":"this run cannot be rerun"}"#);
    let fake =
        on(testing::transport(), "POST", &format!("{RUNS}/6442/rerun-failed-jobs"), refuse());
    let fake = Arc::new(on(fake, "POST", &format!("{RUNS}/6445/rerun-failed-jobs"), refuse()));
    let runs = vec![
        run(6442, "ci.yml", "completed", "failure"),
        run(6445, "lint.yml", "completed", "failure"),
    ];
    let selected = select(&runs, false, None);
    let reruns = rerun_failed(&testing::api(fake), &slug(), &selected, |_| {}).await;
    let err = reruns.into_result(&resolved(Some("main")), None).unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    let ErrorKind::TargetsFailed { retry, .. } = err.kind() else { panic!("{err:?}") };
    assert_eq!(
        retry.as_ref().map(ToString::to_string).as_deref(),
        Some("gea ci rerun main --host git.example.org")
    );
    let text = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
    assert!(text.contains("1. gea ci rerun main --host git.example.org"), "{text}");
    assert!(!text.contains("1. ci.yml"), "{text}");
    // The retry reruns whatever is still failed for the target, not only the runs named.
    assert!(!text.contains("only these"), "{text}");
}

/// **Security.** Bug this prevents: a workflow file, a run's status or a failed job's name
/// reaching the terminal as the server sent them in `ci status`, which draws its own columns
/// past the table that would have defanged them.
#[test]
fn status_defangs_what_the_server_sent() {
    let h = testing::HOSTILE;
    let runs = [run(1, &format!("ci{h}.yml"), &format!("completed{h}"), "failure")];
    let mut view = RunView::bare(&runs[0]);
    view.failed_jobs =
        vec![serde_json::from_value(json!({"id": 7, "name": format!("build{h}")})).expect("a job")];
    let out = view::render(&resolved(None), &[view], &testing::plain_tty(), None);
    testing::assert_inert(&out);
}

/// Bug this prevents: `gea ci <sha> --workflow` naming a mistyped file saying "no run" of it and
/// exiting 0 for a commit whose CI failed. A file that is not there, at the commit or on the
/// default branch, is refused (exit 5); one that is there and did not run is still no run.
#[test]
fn a_workflow_that_is_not_there_is_never_a_pass() {
    let contents = "/api/v1/repos/o/r/contents/.gitea/workflows";
    let files = r#"[{"name":"ci.yml","path":".gitea/workflows/ci.yml","type":"file"},
        {"name":"docs.yml","path":".gitea/workflows/docs.yml","type":"file"}]"#;
    for (verb, given, code) in [
        ("status", "ci.yml", 1),
        ("status", "./.gitea/workflows/ci.yml", 1),
        ("status", "nope.yml", 5),
        ("status", ".gitea/workflows/nope.yml", 5),
        ("logs", "nope.yml", 5),
        ("rerun", "nope.yml", 5),
        // It is there, and did not run on this commit.
        ("status", "docs.yml", 0),
        ("rerun", "docs.yml", 0),
    ] {
        let fake = FakeTransport::new().fallback(Canned::json(
            404,
            r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
        ));
        let fake = on(
            fake,
            "GET",
            RUNS,
            Canned::json(200, runs_body(&[run(1, "ci.yml", "completed", "failure")])),
        );
        let fake = on(fake, "GET", &jobs_path(1), Canned::json(200, jobs_body(&[])));
        let fake = on(fake, "GET", contents, Canned::json(200, files));
        let argv = ["ci", verb, SHA, "--workflow", given, "-R", "o/r"];
        let result = testing::run_argv(&argv, Arc::new(fake), testing::checkout);
        let got = result.as_ref().map_or_else(gitea_core::Error::exit_code, |()| 0);
        assert_eq!(got, code, "{verb} {given}: {result:?}");
    }
}

/// Bug this prevents: a workflow refused as missing when gea could not tell, and a refusal
/// printed after the empty status view. Only directories that were listed without it refuse
/// the file; a listing refused (403) or failed leaves it unknown, and the refusal comes before
/// anything is printed.
#[test]
fn a_workflow_is_refused_only_when_it_is_known_not_to_be_there() {
    let contents = "/api/v1/repos/o/r/contents/.gitea/workflows";
    let runs = || Canned::json(200, runs_body(&[run(1, "ci.yml", "completed", "success")]));
    // Not listable: unknown, so the commit's status stands.
    let fake = FakeTransport::new().fallback(Canned::json(
        404,
        r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
    ));
    let fake = on(fake, "GET", RUNS, runs());
    let fake = on(fake, "GET", contents, Canned::json(403, r#"{"message":"forbidden"}"#));
    let argv = ["ci", "status", SHA, "--workflow", "nope.yml", "-R", "o/r"];
    testing::run_argv(&argv, Arc::new(fake), testing::checkout).expect("unknown is no refusal");
    // No workflow directory on either ref: unknown too.
    let fake = FakeTransport::new().fallback(Canned::json(
        404,
        r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
    ));
    let fake = on(fake, "GET", RUNS, runs());
    testing::run_argv(&argv, Arc::new(fake), testing::checkout).expect("unknown is no refusal");
    // Listed without it: refused, with nothing printed first.
    let fake = FakeTransport::new().fallback(Canned::json(
        404,
        r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
    ));
    let fake = on(fake, "GET", RUNS, runs());
    let files = r#"[{"name":"ci.yml","path":".gitea/workflows/ci.yml","type":"file"}]"#;
    let fake = on(fake, "GET", contents, Canned::json(200, files));
    let argv = ["ci", "status", SHA, "--workflow", "nope.yml", "--json", "id", "-R", "o/r"];
    let (result, out) = testing::run_captured(&argv, Arc::new(fake), testing::checkout);
    assert_eq!(result.unwrap_err().exit_code(), 5);
    assert_eq!(out, "", "nothing printed before the refusal");
}
