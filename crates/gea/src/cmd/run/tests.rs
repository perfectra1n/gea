//! Tests of the run verbs that predate the per-verb split.

use super::*;
use super::{delete::*, list::*, logs::*, render::*, rerun::*, runners::*, view::*};
use crate::args::{ActionsOutcome, RunStatusFilter, UserArg, YesArg};
use crate::cmd::support::Shown;
use crate::global::GlobalOpts;
use crate::output::Term;
use gitea_client::Api;
use gitea_core::error::ErrorKind;
use gitea_core::http::FakeTransport;
use gitea_core::http::transport::Canned;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::RunNumber;
use gitea_core::types::ids::{JobId, RunId};
use gitea_model::ActionRunnerLabel;
use gitea_model::{ActionRunner, ActionWorkflowJob, ActionWorkflowRun};
use std::sync::Arc;

fn api_for(fake: Arc<FakeTransport>) -> Api {
    // No retry: a retry would double every recorded call and make the assertions lie.
    crate::cmd::support::testing::api_at("https://git.example.org", fake)
}

fn runner(name: &str, labels: &[&str], status: &str) -> ActionRunner {
    ActionRunner {
        name: name.to_owned(),
        labels: labels
            .iter()
            .map(|s| ActionRunnerLabel { name: (*s).to_owned(), ..Default::default() })
            .collect(),
        status: status.into(),
        ..Default::default()
    }
}

fn job(name: &str, runs_on: &[&str], status: &str) -> ActionWorkflowJob {
    ActionWorkflowJob {
        name: name.to_owned(),
        labels: runs_on.iter().map(|s| (*s).to_owned()).collect(),
        status: status.to_owned(),
        ..Default::default()
    }
}

/// A finished job that ended with `conclusion`.
fn job_ended(name: &str, conclusion: &str) -> ActionWorkflowJob {
    ActionWorkflowJob { conclusion: conclusion.to_owned(), ..job(name, &[], "completed") }
}

fn no_filters() -> ListArgs {
    ListArgs { workflow: None, status: None, event: None, branch: None, commit: None, user: None }
}

/// The request `run list` builds: path, and every filter as a query parameter. Bug this
/// prevents: a filter flag that parses and is then silently dropped, so the user reads a
/// list that does not match what they asked for.
#[tokio::test]
async fn list_sends_every_filter_as_a_query_parameter() {
    let fake = Arc::new(FakeTransport::new().on(
        "GET".parse().unwrap(),
        "/api/v1/repos/o/r/actions/runs",
        Canned::json(200, r#"{"total_count":1,"workflow_runs":[{"id":9,"status":"queued"}]}"#),
    ));
    let args = ListArgs {
        status: Some(RunStatusFilter::Queued),
        event: Some("push".into()),
        branch: Some("main".into()),
        commit: Some("deadbeef".into()),
        user: Some(UserArg::from("alice".to_owned())),
        ..no_filters()
    };
    let (runs, _) =
        fetch_runs(&api_for(fake.clone()), &RepoSlug::new("o", "r"), &args, &GlobalOpts::default())
            .await
            .unwrap();
    assert_eq!(runs.len(), 1);

    let q = fake.calls()[0].query.clone();
    let has = |pair: &str| q.split('&').any(|p| p == pair);
    assert!(has("status=queued"), "{q}");
    assert!(has("event=push"), "{q}");
    assert!(has("branch=main"), "{q}");
    assert!(has("head_sha=deadbeef"), "{q}");
    assert!(has("actor=alice"), "{q}");
    // The page size, not the limit: `-L` only says when the walk stops.
    assert!(has("limit=50") && has("page=1"), "{q}");
}

/// Bug this prevents: `--workflow` being sent as a query parameter the repository-wide route
/// does not have, which Gitea ignores — so the user reads every workflow's runs believing they
/// are one workflow's.
#[tokio::test]
async fn a_workflow_filter_uses_the_per_workflow_route() {
    let fake = Arc::new(FakeTransport::new().on(
        "GET".parse().unwrap(),
        "/api/v1/repos/o/r/actions/workflows/ci.yml/runs",
        Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#),
    ));
    let args = ListArgs { workflow: Some("ci.yml".into()), ..no_filters() };
    fetch_runs(&api_for(fake.clone()), &RepoSlug::new("o", "r"), &args, &GlobalOpts::default())
        .await
        .unwrap();
    assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
}

/// Bug this prevents: `--limit 2` returning the server's full page because the response is a
/// wrapper object rather than an array, so the paginator never sees it.
#[tokio::test]
async fn a_limit_trims_the_wrapped_run_list() {
    let fake = Arc::new(FakeTransport::new().on(
        "GET".parse().unwrap(),
        "/api/v1/repos/o/r/actions/runs",
        Canned::json(
            200,
            r#"{"total_count":9,"workflow_runs":[{"id":1},{"id":2},{"id":3},{"id":4}]}"#,
        ),
    ));
    let two = GlobalOpts { limit: Some(2), ..GlobalOpts::default() };
    let (runs, total) =
        fetch_runs(&api_for(fake), &RepoSlug::new("o", "r"), &no_filters(), &two).await.unwrap();
    assert_eq!(runs.len(), 2);
    // The banner still needs the real size of the collection.
    assert_eq!(total, Some(9));
}

/// Bug this prevents: `run list --paginate` showing one page of a repository's runs. The
/// wrapper object hides the list from the `Link`-following paginator, so the pages are walked
/// by number until `total_count` runs were seen.
#[tokio::test]
async fn paginate_walks_every_page_of_runs() {
    let fake = Arc::new(FakeTransport::new().on_fn(
        "GET".parse().unwrap(),
        "/api/v1/repos/o/r/actions/runs",
        |call| {
            let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let ids = [page * 2 - 1, page * 2].map(|id| format!(r#"{{"id":{id}}}"#)).join(",");
            Canned::json(200, format!(r#"{{"total_count":5,"workflow_runs":[{ids}]}}"#))
        },
    ));
    let all = GlobalOpts { paginate: true, ..GlobalOpts::default() };
    let (runs, total) =
        fetch_runs(&api_for(fake.clone()), &RepoSlug::new("o", "r"), &no_filters(), &all)
            .await
            .unwrap();
    assert_eq!(runs.iter().map(|r| r.id.get()).collect::<Vec<_>>(), [1, 2, 3, 4, 5, 6]);
    assert_eq!(total, Some(5));
    let pages: Vec<String> =
        fake.calls().iter().filter_map(|c| c.query_param("page").map(str::to_owned)).collect();
    assert_eq!(pages, ["1", "2", "3"], "stops once total_count runs were seen");
}

/// The whole point of the group. Bug this prevents: a run that waits forever because no
/// runner carries its label, with `gea` reporting nothing but `queued`.
#[test]
fn a_job_whose_label_no_runner_offers_is_explained_as_waiting_forever() {
    let line = explain_job(
        &job("build", &["ubuntu-latest"], "queued"),
        &[runner("shell", &["shell", "docker"], "online")],
    );
    assert!(line.contains("wait indefinitely"), "{line}");
    assert!(line.contains("ubuntu-latest"), "{line}");
    // And it says what *is* on offer, so the fix is one label away.
    assert!(line.contains("shell [shell,docker]"), "{line}");
}

/// A runner must carry *every* label a job asks for. Bug this prevents: an intersection test,
/// which would report "a runner could take it" for `runs-on: [docker, arm64]` when the only
/// runner is x86 docker — and the run would then wait forever anyway.
#[test]
fn a_partial_label_match_is_not_a_match() {
    let runners = [runner("x86", &["docker"], "online")];
    let line = explain_job(&job("build", &["docker", "arm64"], "queued"), &runners);
    assert!(line.contains("no runner matches all labels"), "{line}");

    let line = explain_job(&job("build", &["docker"], "queued"), &runners);
    assert!(line.contains("could take it"), "{line}");
}

/// A disabled runner takes no jobs, so it must not be offered as the one that "could take it".
#[test]
fn a_disabled_runner_is_not_a_match() {
    let mut r = runner("x86", &["docker"], "online");
    r.disabled = true;
    let line = explain_job(&job("build", &["docker"], "queued"), &[r]);
    assert!(line.contains("no runner matches all labels"), "{line}");
}

/// An offline runner is a different problem from a missing label, and the remedy is
/// different too ("start it" versus "register one"), so the message distinguishes them.
#[test]
fn an_offline_runner_is_reported_as_offline() {
    let line = explain_job(
        &job("build", &["docker"], "queued"),
        &[runner("nightly", &["docker"], "offline")],
    );
    assert!(line.contains("offline"), "{line}");
    assert!(line.contains("nightly"), "{line}");
}

/// Bug this prevents: diagnosing against the repository's runners only, which Gitea never
/// fills with the organization's or the instance's — so every job served by an org runner
/// would be reported as waiting forever.
#[tokio::test]
async fn the_diagnosis_merges_every_readable_scope_and_names_the_unreadable_ones() {
    let get = || "GET".parse().unwrap();
    let fake = Arc::new(
        FakeTransport::new()
            .on(get(), "/api/v1/repos/o/r/actions/runners", Canned::json(200, r#"{"runners":[]}"#))
            .on(
                get(),
                "/api/v1/orgs/o/actions/runners",
                Canned::json(
                    200,
                    r#"{"runners":[{"id":3,"name":"org-box","status":"online","labels":[{"name":"docker"}]}]}"#,
                ),
            )
            .on(get(), "/api/v1/admin/actions/runners", Canned::json(403, r#"{"message":"no"}"#)),
    );
    let api = api_for(fake);
    let slug = RepoSlug::new("o", "r");
    let lines = diagnose_waiting(&api, &slug, &[job("build", &["docker"], "queued")]).await;
    assert!(lines[0].contains("org-box could take it"), "{lines:?}");
    // A match was found, so what could not be read is irrelevant and not mentioned.
    assert_eq!(lines.len(), 1, "{lines:?}");

    let lines = diagnose_waiting(&api, &slug, &[job("build", &["arm64"], "queued")]).await;
    assert!(lines.iter().any(|l| l.contains("cannot list instance runners")), "{lines:?}");
}

/// `--exit-status` must be non-zero for a failed run and zero for a successful one, and must
/// not claim a still-running run failed.
///
/// Bug this prevents: a failed run exiting 2, which reads as a usage error. It is 1, as `gh`
/// exits, and the advice names the jobs that failed — cancelled and timed out ones included.
#[test]
fn exit_status_reflects_the_conclusion() {
    let slug = here();
    let failed = ActionWorkflowRun {
        status: "completed".into(),
        conclusion: "failure".into(),
        ..Default::default()
    };
    let jobs = [
        job_ended("build", "failure"),
        job_ended("lint", "success"),
        job_ended("deploy", "timed_out"),
    ];
    let err = exit_status(true, &slug, &failed, &jobs).unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    assert!(err.to_string().contains("failure"), "{err}");
    match &*err.kind {
        ErrorKind::RunFailed { failed_jobs, repo, .. } => {
            assert_eq!(failed_jobs, &["build", "deploy"]);
            assert_eq!(repo.as_ref(), Some(&slug.repo_ref()));
        }
        other => panic!("expected RunFailed, got {other:?}"),
    }
    // Without the flag, a failed run is still a successful *command*.
    assert!(exit_status(false, &slug, &failed, &jobs).is_ok());

    let ok = ActionWorkflowRun {
        status: "completed".into(),
        conclusion: "success".into(),
        ..Default::default()
    };
    assert!(exit_status(true, &slug, &ok, &[]).is_ok());

    // Bug this prevents: a skipped or neutral run failing `--exit-status` while `gea ci`
    // does not count the same run as failed. Both fail on exactly the same conclusions.
    let ended = |conclusion: &str| ActionWorkflowRun {
        status: "completed".into(),
        conclusion: conclusion.into(),
        ..Default::default()
    };
    for conclusion in ["success", "skipped", "neutral"] {
        let run = ended(conclusion);
        assert!(exit_status(true, &slug, &run, &[]).is_ok(), "{conclusion}");
        assert_ne!(run.verdict(), crate::args::actions::Verdict::Failed, "{conclusion}");
    }
    for conclusion in ["failure", "cancelled", "timed_out"] {
        let run = ended(conclusion);
        let err = exit_status(true, &slug, &run, &[]).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{conclusion}: {err}");
        assert_eq!(run.verdict(), crate::args::actions::Verdict::Failed, "{conclusion}");
    }
    // Bug this prevents: a finished run with no conclusion, or one this build does not
    // know, passing `--exit-status`, so a script's "did it pass" heard yes for an answer
    // nobody could read.
    for conclusion in ["", "stale", "action_required"] {
        let err = exit_status(true, &slug, &ended(conclusion), &[]).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{conclusion:?}: {err}");
        assert_ne!(
            ended(conclusion).verdict(),
            crate::args::actions::Verdict::Passed,
            "{conclusion:?}"
        );
    }

    let running = ActionWorkflowRun { status: "in_progress".into(), ..Default::default() };
    let err = exit_status(true, &slug, &running, &[]).unwrap_err();
    assert!(err.to_string().contains("has not finished"), "{err}");
}

/// Bug this prevents: `run watch --exit-status` returning zero for a failed run, which turns
/// a red pipeline into a green CI step.
#[tokio::test]
async fn watch_returns_non_zero_for_a_failed_run() {
    let fake = Arc::new(FakeTransport::new().on(
        "GET".parse().unwrap(),
        "/api/v1/repos/o/r/actions/runs/7",
        Canned::json(
            200,
            r#"{"id":7,"status":"completed","conclusion":"failure","path":"ci.yml@refs/heads/main"}"#,
        ),
    ));
    let api = api_for(fake.clone());
    let run = api.run().view("o", "r", 7).await.unwrap();
    assert!(run.run_status().is_finished());
    let err = exit_status(true, &here(), &run, &[]).unwrap_err();
    assert_eq!(err.exit_code(), 1, "{err}");
    assert_eq!(fake.call_count(), 1);
}

/// Bug this prevents: a zero or negative `--interval`, which would poll in a tight loop and
/// look like a client-side denial of service to the instance.
#[test]
fn the_watch_interval_cannot_be_zero() {
    use clap::{CommandFactory, Parser};
    #[derive(Parser)]
    struct Harness {
        #[command(subcommand)]
        command: Cmd,
    }
    assert!(
        Harness::command().try_get_matches_from(["gea", "watch", "1", "--interval", "0"]).is_err()
    );
    let m = Harness::try_parse_from(["gea", "watch", "1"]).unwrap();
    let Cmd::Watch(w) = m.command else { panic!("watch") };
    assert_eq!(w.interval, 3);
}

/// Bug this prevents: `run view` growing a second round trip for the jobs it was always going
/// to ask for.
#[tokio::test]
async fn view_asks_for_the_run_and_its_jobs_exactly_once_each() {
    let fake = Arc::new(
        FakeTransport::new()
            .on(
                "GET".parse().unwrap(),
                "/api/v1/repos/o/r/actions/runs/7",
                Canned::json(200, r#"{"id":7,"display_title":"CI"}"#),
            )
            .on(
                "GET".parse().unwrap(),
                "/api/v1/repos/o/r/actions/runs/7/jobs",
                Canned::json(200, r#"{"total_count":1,"jobs":[{"id":11,"name":"build"}]}"#),
            ),
    );
    let (run, jobs) =
        fetch_view(&api_for(fake.clone()), &here(), &RunRef::Bare(RunId::new(7))).await.unwrap();
    assert_eq!(run.id.get(), 7);
    assert_eq!(jobs.len(), 1);
    assert_eq!(fake.call_count(), 2, "{:?}", fake.calls());
}

fn paths(fake: &FakeTransport) -> Vec<String> {
    fake.calls().into_iter().map(|c| c.path).collect()
}

const RUNS_PAGE: &str = r#"{"total_count":2,"workflow_runs":[{"id":6443,"run_number":3624},{"id":6442,"run_number":3623}]}"#;
const JOBS_6442: &str = r#"{"total_count":3,"jobs":[{"id":21,"name":"build (linux)"},{"id":22,"name":"build (macos)"},{"id":23,"name":"lint"}]}"#;

/// `run view '#3623'`: the number is found in the run list, and the jobs are then read by the
/// id it resolved to — never by the number, which is some other run's id or none at all.
#[tokio::test]
async fn view_accepts_a_run_number_by_listing_runs_then_reading_by_id() {
    let get = || "GET".parse().unwrap();
    let fake = Arc::new(
        FakeTransport::new()
            .on(get(), "/api/v1/repos/o/r/actions/runs", Canned::json(200, RUNS_PAGE))
            .on(get(), "/api/v1/repos/o/r/actions/runs/6442/jobs", Canned::json(200, JOBS_6442)),
    );
    let r: RunRef = "#3623".parse().unwrap();
    let (run, jobs) = fetch_view(&api_for(fake.clone()), &here(), &r).await.unwrap();
    assert_eq!((run.id.get(), run.run_number), (6442, 3623));
    assert_eq!(jobs.len(), 3);
    assert_eq!(
        paths(&fake),
        ["/api/v1/repos/o/r/actions/runs", "/api/v1/repos/o/r/actions/runs/6442/jobs"]
    );
}

/// A pasted run URL is its id: one read of the run, one of its jobs, nothing else.
#[tokio::test]
async fn view_accepts_a_run_url() {
    let get = || "GET".parse().unwrap();
    let fake = Arc::new(
        FakeTransport::new()
            .on(
                get(),
                "/api/v1/repos/o/r/actions/runs/6442",
                Canned::json(200, r#"{"id":6442,"run_number":3623}"#),
            )
            .on(get(), "/api/v1/repos/o/r/actions/runs/6442/jobs", Canned::json(200, JOBS_6442)),
    );
    let r: RunRef = "https://git.example.org/o/r/actions/runs/6442/jobs/23".parse().unwrap();
    let (run, jobs) = fetch_view(&api_for(fake.clone()), &here(), &r).await.unwrap();
    assert_eq!(run.id.get(), 6442);
    assert_eq!(fake.call_count(), 2, "{:?}", fake.calls());
    // And the URL's `/jobs/23` is job 23 (an id, as Gitea 1.27 links it), for `view --log` and
    // `logs`.
    assert_eq!(chosen_job(&here(), &jobs, &r, None).unwrap(), Some(JobId::new(23)));
}

/// Bug this prevents: a run URL on another instance shown, rerun or deleted as the run with
/// its id here, which is some other run. Every route refuses it before any request.
#[tokio::test]
async fn a_run_url_on_another_instance_sends_nothing() {
    let fake = Arc::new(FakeTransport::new());
    let api = api_for(fake.clone());
    let r: RunRef = "https://other.example/o/r/actions/runs/6442/jobs/23".parse().unwrap();
    let usage = |e: gitea_core::error::Error| assert_eq!(e.exit_code(), 2, "{e}");
    usage(fetch_view(&api, &here(), &r).await.unwrap_err());
    let yes = YesArg { yes: true };
    usage(delete_runs(&api, &here(), std::slice::from_ref(&r), yes, |_| {}).await.unwrap_err());
    for failed in [false, true] {
        let args = RerunArgs { run: r.clone(), failed, job: None };
        usage(rerun_run(&api, &here(), &args).await.unwrap_err());
    }
    usage(chosen_job(&here(), &jobs_6442(), &r, None).unwrap_err());
    assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
}

/// The reported bug: `gea run view 3623`, typed from the NUMBER column, was a bare 404. The
/// id is tried first; on its 404 the run numbered 3623 is used, and its jobs — not the jobs
/// of the id that did not exist — are what is shown.
#[tokio::test]
async fn view_falls_back_from_a_missing_id_to_the_run_number() {
    let get = || "GET".parse().unwrap();
    let missing = || Canned::json(404, r#"{"message":"run not found"}"#);
    let fake = Arc::new(
        FakeTransport::new()
            .on(get(), "/api/v1/repos/o/r/actions/runs/3623", missing())
            .on(get(), "/api/v1/repos/o/r/actions/runs/3623/jobs", missing())
            .on(get(), "/api/v1/repos/o/r/actions/runs", Canned::json(200, RUNS_PAGE))
            .on(get(), "/api/v1/repos/o/r/actions/runs/6442/jobs", Canned::json(200, JOBS_6442)),
    );
    let (run, jobs) =
        fetch_view(&api_for(fake.clone()), &here(), &RunRef::Bare(RunId::new(3623))).await.unwrap();
    assert_eq!(run.id.get(), 6442);
    assert_eq!(jobs.iter().map(|j| j.id.get()).collect::<Vec<_>>(), [21, 22, 23]);
    // The run itself is never read a second time by its resolved id.
    assert!(!paths(&fake).iter().any(|p| p == "/api/v1/repos/o/r/actions/runs/6442"));
}

fn here() -> gitea_core::context::RepoContext {
    crate::cmd::support::testing::here("o", "r")
}

fn jobs_6442() -> Vec<ActionWorkflowJob> {
    serde_json::from_str::<gitea_model::ActionWorkflowJobsResponse>(JOBS_6442).unwrap().jobs
}

/// `run logs 6442 --job lint`: a name nobody has to look up an id for.
#[test]
fn logs_job_picks_the_job_by_name() {
    let jobs = jobs_6442();
    let pick = |s: &str| {
        chosen_job(&here(), &jobs, &RunRef::Bare(RunId::new(6442)), Some(&s.parse().unwrap()))
    };
    assert_eq!(pick("lint").unwrap(), Some(JobId::new(23)));
    assert_eq!(pick("MACOS").unwrap(), Some(JobId::new(22)));
    assert_eq!(pick("21").unwrap(), Some(JobId::new(21)));
    // No `--job` and no job URL: every job.
    assert_eq!(chosen_job(&here(), &jobs, &RunRef::Bare(RunId::new(6442)), None).unwrap(), None);
}

/// Bug this prevents: `--job build` silently printing one of a matrix's two `build` jobs.
#[test]
fn an_ambiguous_job_name_is_refused_naming_the_candidates() {
    let jobs = jobs_6442();
    let err = chosen_job(
        &here(),
        &jobs,
        &RunRef::Bare(RunId::new(6442)),
        Some(&"build".parse().unwrap()),
    )
    .unwrap_err();
    assert_eq!(err.exit_code(), 2, "{err:?}");
    let msg = err.to_string();
    assert!(msg.contains("build (linux) (id 21)"), "{msg}");
    assert!(msg.contains("build (macos) (id 22)"), "{msg}");
}

/// Both a job URL and `--job`: the flag is the deliberate choice, so it wins.
#[test]
fn job_flag_wins_over_a_job_url() {
    let jobs = jobs_6442();
    let r: RunRef = "https://git.example.org/o/r/actions/runs/6442/jobs/21".parse().unwrap();
    assert_eq!(chosen_job(&here(), &jobs, &r, None).unwrap(), Some(JobId::new(21)));
    assert_eq!(
        chosen_job(&here(), &jobs, &r, Some(&"lint".parse().unwrap())).unwrap(),
        Some(JobId::new(23))
    );
    let past: RunRef = "https://git.example.org/o/r/actions/runs/6442/jobs/9".parse().unwrap();
    assert_eq!(chosen_job(&here(), &jobs, &past, None).unwrap_err().exit_code(), 5);
}

/// Bug this prevents: `run list --branch feature` printing nothing for a branch whose only CI
/// is its pull request's, which Gitea files under no branch at all.
#[test]
fn an_empty_branch_listing_points_at_gea_ci() {
    let args = ListArgs { branch: Some("feature".into()), ..no_filters() };
    let note = empty_branch_note(&args, &here()).unwrap();
    assert!(note.contains("pull_request runs carry no branch"), "{note}");
    assert!(note.contains("`gea ci feature --host git.example.org -R o/r`"), "{note}");
    assert_eq!(empty_branch_note(&no_filters(), &here()), None);
}

/// Run 6442 is gone; the run *numbered* 6442 is some other run (id 9001).
fn id_6442_gone_but_numbered_6442_exists() -> Arc<FakeTransport> {
    let get = || "GET".parse().unwrap();
    Arc::new(
        FakeTransport::new()
            .on(
                get(),
                "/api/v1/repos/o/r/actions/runs/6442",
                Canned::json(404, r#"{"message":"run not found"}"#),
            )
            .on(
                get(),
                "/api/v1/repos/o/r/actions/runs",
                Canned::json(
                    200,
                    r#"{"total_count":1,"workflow_runs":[{"id":9001,"run_number":6442}]}"#,
                ),
            )
            .on(get(), "/api/v1/repos/o/r/actions/runs/9001/jobs", Canned::json(200, JOBS_6442))
            .on("DELETE".parse().unwrap(), "/api/v1/repos/o/r/actions/runs/9001", Canned::new(204)),
    )
}

/// Only `GET`s: the command found nothing to act on, and acted on nothing.
fn assert_read_only(fake: &FakeTransport) {
    let acted: Vec<_> = fake.calls().into_iter().filter(|c| c.method != "GET").collect();
    assert!(acted.is_empty(), "{acted:?}");
}

/// The bug this prevents: `gea run delete 6442 --yes`, run a second time after 6442 is gone,
/// falling back to the run numbered #6442 and deleting it — an unrelated run, with `--yes`
/// having skipped the prompt that would have named it.
#[tokio::test]
async fn delete_never_falls_back_from_a_missing_id_to_a_run_number() {
    let fake = id_6442_gone_but_numbered_6442_exists();
    let yes = YesArg { yes: true };
    let err = delete_runs(
        &api_for(fake.clone()),
        &here(),
        &[RunRef::Bare(RunId::new(6442))],
        yes,
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(err.exit_code(), 5, "{err:?}");
    assert_read_only(&fake);

    // `#6442` is explicit, and still reaches the run by its number.
    let mut gone = Vec::new();
    delete_runs(
        &api_for(fake.clone()),
        &here(),
        &[RunRef::Number(RunNumber::new(6442))],
        yes,
        |run| gone.push(run.id.get()),
    )
    .await
    .unwrap();
    assert_eq!(gone, [9001]);
}

/// As for `delete`: a rerun of the wrong run burns runner time and posts statuses onto a
/// commit nobody asked about.
#[tokio::test]
async fn rerun_never_falls_back_from_a_missing_id_to_a_run_number() {
    let fake = id_6442_gone_but_numbered_6442_exists();
    for failed in [false, true] {
        let args = RerunArgs { run: RunRef::Bare(RunId::new(6442)), failed, job: None };
        let err = rerun_run(&api_for(fake.clone()), &here(), &args).await.unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err:?}");
    }
    assert_read_only(&fake);
}

/// The confirmation names the run that will actually be deleted, whichever form was typed.
#[test]
fn the_delete_prompt_names_the_resolved_id_and_number() {
    let run = ActionWorkflowRun {
        id: RunId::new(6442),
        run_number: 3623,
        path: "ci.yml@refs/heads/main".into(),
        ..Default::default()
    };
    assert_eq!(
        delete_prompt(&run, &RepoSlug::new("o", "r")),
        "delete run 6442 (#3623, ci.yml) of o/r and its logs"
    );
}

/// Every `<RUN>` takes all three forms on the command line, and a fourth is refused with a
/// message naming them — not the old "is not a number".
#[test]
fn run_positionals_take_ids_numbers_and_urls() {
    use clap::Parser;
    #[derive(Parser)]
    struct Harness {
        #[command(subcommand)]
        command: Cmd,
    }
    let m = Harness::try_parse_from(["gea", "view", "#3623", "--log", "-j", "lint"]).unwrap();
    let Cmd::View(v) = m.command else { panic!("view") };
    assert_eq!(v.run, RunRef::Number(RunNumber::new(3623)));
    assert_eq!(v.job, Some(JobRef::Name("lint".into())));
    for sub in ["view", "rerun", "delete", "logs", "watch", "jobs", "artifacts"] {
        let ok =
            Harness::try_parse_from(["gea", sub, "https://git.example.org/o/r/actions/runs/7"]);
        assert!(ok.is_ok(), "{sub}");
        let Err(err) = Harness::try_parse_from(["gea", sub, "run-seven"]) else {
            panic!("{sub} accepted a non-run")
        };
        assert!(err.to_string().contains("a run number (`#3623`)"), "{sub}: {err}");
    }
}

/// Bug this prevents: a matrix build bigger than one page losing its later jobs — and with
/// them, `run logs --failed` reporting that nothing failed.
#[tokio::test]
async fn every_page_of_jobs_is_read() {
    let fake = Arc::new(FakeTransport::new().on_sequence(
        "GET".parse().unwrap(),
        "/api/v1/repos/o/r/actions/runs/7/jobs",
        vec![
            Canned::json(200, r#"{"total_count":2,"jobs":[{"id":1}]}"#),
            Canned::json(200, r#"{"total_count":2,"jobs":[{"id":2}]}"#),
        ],
    ));
    let jobs = fetch_jobs(&api_for(fake.clone()), &RepoSlug::new("o", "r"), RunId::new(7)).await;
    let jobs = jobs.unwrap();
    assert_eq!(
        crate::cmd::support::testing::page_requests(&fake, "/api/v1/repos/o/r/actions/runs/7/jobs"),
        ["page=1 limit=50", "page=2 limit=50"],
        "until total_count jobs were seen"
    );
    assert_eq!(jobs.len(), 2);
}

/// Bug this prevents: a twelve-job matrix costing twelve serial round trips, each log then
/// landing under a *different* job's `==>` header.
#[tokio::test]
async fn every_jobs_log_is_fetched_once_as_text_and_stays_in_job_order() {
    let get = || "GET".parse().unwrap();
    let fake = Arc::new(
        FakeTransport::new()
            .on(get(), "/api/v1/repos/o/r/actions/jobs/11/logs", Canned::text(200, "first\n"))
            .on(get(), "/api/v1/repos/o/r/actions/jobs/12/logs", Canned::text(200, "second\n"))
            .on(get(), "/api/v1/repos/o/r/actions/jobs/13/logs", Canned::text(200, "third\n")),
    );
    let jobs = [
        ActionWorkflowJob { id: JobId::new(11), name: "build".into(), ..Default::default() },
        ActionWorkflowJob { id: JobId::new(12), name: "test".into(), ..Default::default() },
        ActionWorkflowJob { id: JobId::new(13), name: "lint".into(), ..Default::default() },
    ];
    let wanted: Vec<&ActionWorkflowJob> = jobs.iter().collect();
    let logs = fetch_logs(&api_for(fake.clone()), &RepoSlug::new("o", "r"), &wanted).await.unwrap();
    assert_eq!(logs, ["first\n", "second\n", "third\n"]);
    assert_eq!(fake.call_count(), wanted.len(), "{:?}", fake.calls());
}

/// The byte-for-byte shape `run logs` has always printed, now that `gea ci logs` shares the
/// assembly. Bug this prevents: a header glued onto the previous job's last line because that
/// log did not end in a newline, or a header appearing for a run with a single job.
#[test]
fn logs_concatenate_under_their_headers_and_always_end_in_a_newline() {
    let build = ActionWorkflowJob {
        id: JobId::new(11),
        name: "build".into(),
        status: "completed".into(),
        conclusion: "failure".into(),
        ..Default::default()
    };
    let out = concat_logs([
        (Some(job_header(&build)), "no newline at the end"),
        (Some("==> next".to_owned()), "line\n"),
        (None, "bare"),
    ]);
    assert_eq!(out, "==> build (job 11, failure)\nno newline at the end\n==> next\nline\nbare\n");
}

/// Bug this prevents: `run logs --failed` answering "no job in this run failed" for a run
/// whose only bad job was cancelled or timed out — the very command the failed run's advice
/// tells the user to run.
#[test]
fn failed_logs_include_cancelled_and_timed_out_jobs() {
    let jobs = [
        job_ended("build", "failure"),
        job_ended("lint", "success"),
        job_ended("deploy", "cancelled"),
        job_ended("e2e", "timed_out"),
        job_ended("docs", "skipped"),
    ];
    let names = |picked: Vec<&ActionWorkflowJob>| -> Vec<String> {
        picked.into_iter().map(|j| j.name.clone()).collect()
    };
    assert_eq!(names(logged_jobs(&jobs, None, true)), ["build", "deploy", "e2e"]);
    assert_eq!(names(logged_jobs(&jobs, None, false)).len(), jobs.len());
}

#[test]
fn statuses_read_as_their_conclusion_once_there_is_one() {
    assert_eq!(outcome("completed", "failure"), "failure");
    assert_eq!(outcome("queued", ""), "queued");
    assert_eq!(workflow_file("ci.yml@refs/heads/main"), "ci.yml");
    assert_eq!(workflow_file("ci.yml"), "ci.yml");
}

#[test]
fn sizes_and_durations_are_human_readable() {
    assert_eq!(size(0), "0 B");
    assert_eq!(size(1023), "1023 B");
    assert_eq!(size(1024), "1.0 KiB");
    assert_eq!(size(1024 * 1024 * 3 / 2), "1.5 MiB");
    assert_eq!(format_seconds(0), "");
    assert_eq!(format_seconds(9), "9s");
    assert_eq!(format_seconds(125), "2m05s");
    assert_eq!(duration(None, None), "");
}

/// Snapshot of both output modes for the same data, so a column reorder or a TSV regression
/// shows up as a diff rather than as a broken pipeline in someone's script.
#[test]
fn run_list_output_goldens() {
    let runs: Vec<ActionWorkflowRun> = vec![
        ActionWorkflowRun {
            id: RunId::new(9),
            run_number: 2,
            status: "queued".into(),
            display_title: "add the emitter".into(),
            path: "ci.yml@refs/heads/main".into(),
            head_branch: "main".into(),
            event: "push".into(),
            ..Default::default()
        },
        ActionWorkflowRun {
            id: RunId::new(8),
            run_number: 1,
            status: "completed".into(),
            conclusion: "failure".into(),
            display_title: "fix the table".into(),
            path: "release.yml@refs/tags/v1.2.0".into(),
            head_branch: String::new(),
            event: "workflow_dispatch".into(),
            ..Default::default()
        },
    ];
    let mut report = String::new();
    for (label, term, globals) in [
        ("human/tty", Term::tty(100), GlobalOpts::default()),
        ("human/piped", Term::piped(), GlobalOpts::default()),
        (
            "json/piped",
            Term::piped(),
            GlobalOpts { json: Some("id,status,conclusion".into()), ..Default::default() },
        ),
    ] {
        let out = crate::cmd::support::testing::emitted(&globals, RUN_FIELDS, &term, |e| {
            e.list_value(
                serde_json::to_value(&runs).unwrap(),
                runs.len(),
                Shown::truncated("runs").total(Some(7)),
                |t| {
                    t.headers([
                        "STATUS", "TITLE", "WORKFLOW", "BRANCH", "EVENT", "ID", "NUMBER", "AGE",
                    ]);
                    for r in &runs {
                        t.row([
                            outcome(&r.status, &r.conclusion).to_owned(),
                            r.display_title.clone(),
                            workflow_file(&r.path).to_owned(),
                            r.head_branch.clone(),
                            r.event.clone(),
                            r.id.to_string(),
                            r.run_number.to_string(),
                            String::new(),
                        ]);
                    }
                },
            )
        });
        report.push_str(&format!("== {label}\n{}", out));
    }
    insta::assert_snapshot!(report);
}

/// Bug this prevents: `run list -u @me` asking for runs by a user called `@me`.
#[tokio::test]
async fn a_user_filter_of_at_me_is_the_authenticated_user() {
    let fake = Arc::new(
        FakeTransport::new()
            .on(
                "GET".parse().unwrap(),
                "/api/v1/user",
                Canned::json(200, r#"{"id":1,"login":"tester"}"#),
            )
            .on(
                "GET".parse().unwrap(),
                "/api/v1/repos/o/r/actions/runs",
                Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#),
            ),
    );
    let args = ListArgs { user: Some(UserArg::Me), ..no_filters() };
    fetch_runs(&api_for(fake.clone()), &RepoSlug::new("o", "r"), &args, &GlobalOpts::default())
        .await
        .unwrap();
    let q = fake.calls()[1].query.clone();
    assert!(q.split('&').any(|p| p == "actor=tester"), "{q}");
}

/// Bug this prevents: `gea --host other.example run view 6442 -R o/r --exit-status` advising
/// `gea run view 6442 -R o/r --log-failed`, which reaches the default host. The advice names
/// the host the run is on, as saved.
#[test]
fn a_failed_run_advises_its_own_host() {
    let failed = ActionWorkflowRun {
        id: RunId::new(6442),
        status: "completed".into(),
        conclusion: "failure".into(),
        ..Default::default()
    };
    let err = exit_status(true, &here(), &failed, &[]).unwrap_err();
    let out = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
    let scope = format!(" --host {} -R o/r", here().host);
    assert!(out.contains(&format!("gea run view 6442{scope} --log-failed")), "{out}");
    assert!(out.contains(&format!("gea run logs 6442{scope}")), "{out}");
}

/// Bug this prevents: `run list --branch 2024` suggesting `gea ci 2024`, which reads digits
/// as pull request 2024 and hex as a commit before it reads a branch. A branch `gea ci`
/// would take for something else gets no command, only what to give it instead.
#[test]
fn an_empty_listing_of_a_branch_gea_ci_reads_otherwise_names_no_command() {
    for branch in ["2024", "#7", "deadbeef", "a1b2c3d"] {
        let args = ListArgs { branch: Some(branch.into()), ..no_filters() };
        let note = empty_branch_note(&args, &here()).unwrap();
        assert!(note.contains("pull_request runs carry no branch"), "{branch}: {note}");
        assert!(!note.contains(&format!("ci {branch}")), "{branch}: {note}");
        assert!(!note.contains("ci '"), "{branch}: {note}");
        let pr_list = format!(
            "`gea pr list --host git.example.org -R o/r --head {} --state all`",
            gitea_core::dry_run::shell_word(branch)
        );
        assert!(note.contains(&pr_list), "{branch}: {note}");
    }
}

/// Bug this prevents: a hint whose flag value starts with `-` (`--head -x`) or holds a blank
/// pasting as something else. Built with `flag_value`, each pastes back to the value given.
#[test]
fn a_hints_flag_values_parse_back_as_given() {
    use crate::cmd::support::testing::{leaf_values, parse_back};
    for head in ["feature", "-x", "-x y", "a b", "it's", "--state"] {
        let line =
            here().command_with("pr list", &[]).flag_value("--head", head).flag("--state all");
        let m = parse_back(&line.to_string()).unwrap_or_else(|e| panic!("{line}: {e}"));
        assert_eq!(leaf_values(&m, &["pr", "list"], "head"), [head], "{line}");
        assert_eq!(leaf_values(&m, &["pr", "list"], "state"), ["all"], "{line}");
    }
}

/// Bug this prevents: a workflow file with an `@` in its name split at that `@`, so
/// `deploy@prod.yml@main` read as the workflow `deploy` on the ref `prod.yml@main`. The ref is
/// what follows the `@` before `refs/`, or else the last `@`; a ref may contain one too.
#[test]
fn a_run_path_splits_at_the_ref_not_the_first_at() {
    let parts = |p| {
        let w = WorkflowPath::parse(p);
        (w.file, w.git_ref)
    };
    assert_eq!(parts("deploy@prod.yml@main"), ("deploy@prod.yml", Some("main")));
    assert_eq!(
        parts("deploy@prod.yml@refs/heads/main"),
        ("deploy@prod.yml", Some("refs/heads/main"))
    );
    assert_eq!(parts("ci.yml@refs/heads/me@work"), ("ci.yml", Some("refs/heads/me@work")));
    assert_eq!(parts("ci.yml@refs/heads/main"), ("ci.yml", Some("refs/heads/main")));
    assert_eq!(parts("ci.yml"), ("ci.yml", None));
    // Nothing either side of the `@` is not a part: the ref is absent, the file is the path.
    assert_eq!(parts("ci.yml@"), ("ci.yml", None));
    assert_eq!(parts("@main"), ("@main", None));
    assert_eq!(workflow_file("deploy@prod.yml@main"), "deploy@prod.yml");
}
