//! `gea run` — Gitea Actions runs.
//!
//! # Why this group is not `gh run` with the names changed
//!
//! Gitea Actions differs from GitHub Actions in one way that dominates the design here:
//! **`runs-on` is a runner *label*, not a hosted image name.** GitHub guarantees that
//! `runs-on: ubuntu-latest` finds a machine; Gitea guarantees nothing at all. What a job gets
//! depends entirely on the labels the runner was registered with, and if no runner carries the
//! label the job does not fail — it **waits forever**, with no error anywhere in the API.
//!
//! That single fact is why:
//!
//! * [`runners`](Cmd::Runners) prints **labels** as a first-class column.
//! * `run view`, `run jobs` and `run watch` cross-reference each waiting job's labels against the
//!   runners that could serve the repository and say *why* the job is not moving. Without that,
//!   the honest answer `gea` could give a stuck user is a status column reading `queued` forever.
//! * `run list` notices waiting runs and points at the two commands that explain them.
//!
//! # Gitea lists runners per scope, not per reach
//!
//! `GET /repos/{owner}/{repo}/actions/runners` returns the runners registered *against that
//! repository* and nothing else — not the organization's, not the instance's, even though both
//! pick up the repository's jobs. So "which runner could take this job?" is answered here by
//! asking every scope the token can read (repository, then the owning organization, then the
//! instance for an administrator) and merging the answers. A scope the token cannot read is
//! skipped rather than failing the command, and the diagnosis says what it could not see.
//!
//! # Status and conclusion
//!
//! Gitea's API reports runs and jobs the way GitHub does: `status` is where it is in its life
//! (`queued`, `waiting`, `in_progress`, `completed`) and `conclusion` is how it ended (`success`,
//! `failure`, `cancelled`, `skipped`), set only once `status` is `completed`. The tables print one
//! column that reads the conclusion when there is one and the status otherwise, because "completed"
//! on its own answers nothing anyone asked.
//!
//! # Run ids
//!
//! `ActionWorkflowRun` carries both `id` (the database row, which the API path wants) and
//! `run_number` (the per-repository counter). The ID column prints the value the path wants, so
//! what you read is what you can pass back. `NUMBER` is printed alongside precisely because the
//! two differ once an instance has more than one repository, and mixing them up addresses a real
//! run belonging to someone else.
//!
//! Every `<RUN>` positional is a [`RunRef`], resolved by [`resolve_run`](run_ref::resolve_run) before anything else
//! happens, and accepts three forms:
//!
//! * `6442` — an id. **Only** if no run has that id (a 404) is it retried as a run number, and a
//!   note on stderr says so; an id that is neither is still the server's 404. `delete` and
//!   `rerun` never retry: a guess that acts on the wrong run cannot be taken back, so for them a
//!   missing id is the 404, with a note to type `#6442` if the number was meant.
//! * `#3623` — explicitly the run number, found by paging the run list newest first.
//! * the run's web URL, `…/actions/runs/6442[/jobs/33898]` — the id in it (never retried as a
//!   number: a URL's segment is always an id), and with `/jobs/<id>` that job, which
//!   `view --log`, `logs` and `rerun` act on unless `--job` says otherwise.
//!
//! `--job` is a [`JobRef`]: a job id, or a job's name — an exact match, else an unambiguous
//! substring. An ambiguous name is refused with the candidates listed, never guessed. See
//! `run_ref.rs` for both.
//!
//! # Cancelling
//!
//! `run cancel` asks the runner to stop the run (`POST …/cancel`), and `--hard` marks it
//! cancelled at once (`POST …/force-cancel`) for a runner that went away and will never answer.
//! A run that already finished is refused before either is sent.
//!
//! # Following, and a run picked rather than typed
//!
//! `run logs --follow` prints a running job's log as it grows, through the one log-tail loop in
//! [`follow`] that `workflow run --follow` uses too. Every verb but `delete` takes its RUN as
//! optional: on a terminal, leaving it out offers the newest runs to pick from ([`pick`]).

use clap::{Args as ClapArgs, Subcommand};
use gitea_core::context::RepoContext;
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;

use crate::global::GlobalOpts;
use crate::runtime::Runtime;

use crate::cmd::run_ref::{JobRef, RunRef};

use crate::args::{EndBound, LocalRev, RunStatusFilter, TimeBound, UserArg, YesArg};
use crate::cmd::support;
use crate::cmd::support::transfer::SaveArgs;
use crate::cmd::support::{Emit, FieldTable, Interval, Prepared, Timeout};
pub(crate) use log_shape::LogShape;

mod artifacts;
mod cancel;
mod delete;
mod download;
pub(crate) mod follow;
mod jobs;
mod list;
pub(crate) mod log_shape;
mod logs;
pub(crate) mod pick;
mod render;
mod rerun;
pub(crate) mod run_ref;
mod runners;
mod view;
pub(crate) mod watch;

#[cfg(test)]
mod tests;

use artifacts::artifacts;
use cancel::cancel;
use delete::delete;
use download::download;
use jobs::jobs;
use list::list;
use logs::logs;
pub(crate) use logs::{Pick, concat_logs, fetch_jobs, fetch_logs, fetch_view, print_logs};
pub(crate) use render::{
    WorkflowPath, duration, labels, outcome, warn_if_actions_disabled, workflow_file,
};
use rerun::rerun;
pub(crate) use rerun::{Rerun, request_rerun};
use runners::runners;
pub(crate) use runners::{diagnose_waiting, list_runners};
pub(crate) use view::exit_status;
use view::view;
use watch::watch;

/// How many job logs [`print_logs`] fetches at once.
///
/// Bounded rather than "one per job": a matrix build has dozens of jobs, and an unbounded burst
/// against a self-hosted instance behind a reverse proxy trips its rate limit — after which
/// `gitea_core::http`'s retry layer spends the whole win back in backoff.
pub(crate) const LOG_CONCURRENCY: usize = 6;

/// The field tables `--json` validates against. Items, never the envelopes the list endpoints
/// wrap them in, because what the commands print is the items.
pub(crate) const RUN_FIELDS: FieldTable = FieldTable::Op("GetWorkflowRun");
pub(crate) const JOB_FIELDS: FieldTable = FieldTable::Op("getWorkflowJob");
const ARTIFACT_FIELDS: FieldTable = FieldTable::Op("getArtifact");
const RUNNER_FIELDS: FieldTable = crate::cmd::runner::RUNNER_FIELDS;
/// Why a log pump has no `--json` fields.
pub(crate) const LOGS_ARE_TEXT: &str = "job logs are text, not a JSON document";

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List Actions runs in this repository
    List(ListArgs),
    /// Show one run, its jobs, and why any of them is waiting
    View(ViewArgs),
    /// Run a finished run again, or only its failed jobs, or one job
    Rerun(RerunArgs),
    /// Cancel a run that has not finished
    Cancel(CancelArgs),
    /// Delete a finished run
    Delete(DeleteArgs),
    /// Print the logs of a run's jobs
    Logs(LogsArgs),
    /// Follow a run until it finishes
    Watch(WatchArgs),
    /// List the jobs of a run, with the labels each one asks for
    Jobs(OneArgs),
    /// List artifacts of a run, or of the whole repository
    Artifacts(ArtifactsArgs),
    /// Download a run's artifacts, or its log archive
    Download(DownloadArgs),
    /// List the runners registered for this repository, an organization, you, or the instance
    /// (also `gea runner list`)
    Runners(RunnersArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Maximum number of runs (also settable as --limit)
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,
    /// Only runs of this workflow: its file (`ci.yml`) or its `name:`
    #[arg(short = 'W', long, value_name = "WORKFLOW", value_parser = crate::cmd::workflow::workflow_arg)]
    pub workflow: Option<String>,
    /// Only runs with this status or conclusion; several (`-s failure,cancelled`) match any
    #[arg(short = 's', long, value_name = "STATUS", value_enum, value_delimiter = ',')]
    pub status: Vec<RunStatusFilter>,
    /// Only runs triggered by this event, e.g. `push`, `workflow_dispatch`
    #[arg(long, value_name = "EVENT")]
    pub event: Option<String>,
    /// Only runs on this branch
    #[arg(short = 'b', long, value_name = "BRANCH")]
    pub branch: Option<String>,
    /// Only runs of this commit: a SHA, short or whole, or a revision such as `HEAD`
    #[arg(long, value_name = "REV")]
    pub commit: Option<LocalRev>,
    /// Only runs triggered by this user; `@me` for yourself
    #[arg(short = 'u', long, value_name = "LOGIN")]
    pub user: Option<UserArg>,
    /// Only runs created at or after this: a date, an RFC 3339 instant, or a duration ago (`24h`)
    #[arg(long, value_name = "WHEN")]
    pub since: Option<TimeBound>,
    /// Only runs created up to this point, same formats as --since; a date includes that day
    #[arg(long, value_name = "WHEN")]
    pub until: Option<EndBound>,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
    /// Print the run's logs instead of its summary
    #[arg(long)]
    pub log: bool,
    /// Print only the logs of the jobs that failed
    #[arg(long = "log-failed")]
    pub log_failed: bool,
    /// Only this job: its id, or its name (an unambiguous part of it)
    #[arg(short = 'j', long, value_name = "JOB")]
    pub job: Option<JobRef>,
    /// Exit non-zero unless the run passed (success, skipped or neutral)
    #[arg(long = "exit-status")]
    pub exit_status: bool,
    /// Open the run in a browser instead
    #[arg(short = 'w', long)]
    pub web: bool,
    /// Show the run alone: no job rows, and one request instead of two
    #[arg(long = "no-jobs", conflicts_with_all = ["log", "log_failed", "job"])]
    pub no_jobs: bool,
    #[command(flatten)]
    pub shape: LogShape,
}

#[derive(Debug, ClapArgs)]
pub struct OneArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
}

#[derive(Debug, ClapArgs)]
pub struct RerunArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
    /// Only the jobs that failed, and the jobs that depend on them
    #[arg(long, conflicts_with = "job")]
    pub failed: bool,
    /// Only this job, and the jobs that depend on it: its id, or its name (an unambiguous part
    /// of it)
    #[arg(short = 'j', long, value_name = "JOB")]
    pub job: Option<JobRef>,
}

#[derive(Debug, ClapArgs)]
pub struct CancelArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
    /// Mark the run cancelled at once, without waiting for its runner to acknowledge
    #[arg(long)]
    pub hard: bool,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct LogsArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
    /// Only this job: its id, or its name (an unambiguous part of it)
    #[arg(short = 'j', long, value_name = "JOB")]
    pub job: Option<JobRef>,
    /// Only the jobs that failed, and of each only the steps that failed
    #[arg(long)]
    pub failed: bool,
    #[command(flatten)]
    pub shape: LogShape,
    /// Follow the logs: wait for the jobs to start, and print new lines until they finish
    #[arg(short = 'f', long = "follow", conflicts_with_all = ["failed", "tail"])]
    pub follow: bool,
    /// How long to wait between polls while following (`5`, `5s`, `1m`)
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = "3", requires = "follow")]
    pub interval: Interval,
    /// Stop following after this long, exiting 8 (`10m`, `1h`; `0` waits for ever)
    #[arg(long, value_name = "DURATION", requires = "follow")]
    pub timeout: Option<Timeout>,
}

#[derive(Debug, ClapArgs)]
pub struct WatchArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
    /// How long to wait between polls (`5`, `5s`, `1m`)
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = "3")]
    pub interval: Interval,
    /// Stop waiting after this long, exiting 8 (`10m`, `1h`; `0` waits for ever)
    #[arg(long, value_name = "DURATION")]
    pub timeout: Option<Timeout>,
    /// Refuse, exiting 1, unless the run is of this commit: a SHA, short or whole, or a revision
    /// such as `HEAD`
    #[arg(long = "expect-head", value_name = "REV")]
    pub expect_head: Option<LocalRev>,
    /// Exit non-zero unless the run passed (success, skipped or neutral)
    #[arg(long = "exit-status")]
    pub exit_status: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ArtifactsArgs {
    /// Only artifacts of this run: an id (6442), a run number (#3623), or the run's URL; omit for
    /// the whole repository
    pub run: Option<RunRef>,
    /// Only artifacts with this name
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DownloadArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL; omit to pick one
    pub run: Option<RunRef>,
    /// Only the artifact with this name. Repeatable
    #[arg(short = 'n', long, value_name = "NAME")]
    pub name: Vec<String>,
    /// Save each artifact as its ZIP archive instead of unpacking it
    #[arg(long, conflicts_with = "logs")]
    pub zip: bool,
    /// Download the run's log archive (a ZIP of every job's log) instead of its artifacts
    #[arg(long, conflicts_with = "name")]
    pub logs: bool,
    #[command(flatten)]
    pub dest: SaveArgs,
}

#[derive(Debug, ClapArgs)]
pub struct RunnersArgs {
    #[command(flatten)]
    pub scope: crate::cmd::runner::ScopeArgs,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so `gea run list --json` needs no host, no token and no network.
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list(rt, emit, globals, &api, a).await,
            Cmd::View(a) => view(rt, emit, globals, &api, a).await,
            Cmd::Rerun(a) => rerun(rt, globals, &api, a).await,
            Cmd::Cancel(a) => cancel(rt, emit, globals, &api, a).await,
            Cmd::Delete(a) => delete(rt, globals, &api, a).await,
            Cmd::Logs(a) => logs(rt, emit, globals, &api, a).await,
            Cmd::Watch(a) => watch(rt, globals, &api, a).await,
            Cmd::Jobs(a) => jobs(rt, emit, globals, &api, a).await,
            Cmd::Artifacts(a) => artifacts(rt, emit, globals, &api, a).await,
            Cmd::Download(a) => download(rt, emit, globals, &api, a).await,
            Cmd::Runners(a) => runners(rt, emit, globals, &api, a).await,
        }
    })
}

/// Which generated field table `--json` validates against, per subcommand.
fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) | Cmd::Cancel(_) => RUN_FIELDS,
        // `--log` turns the command into a text pump, which no output flag can apply to: refused
        // before the logs are downloaded rather than after.
        Cmd::View(a) if a.log || a.log_failed => FieldTable::Prose(LOGS_ARE_TEXT),
        Cmd::View(_) => RUN_FIELDS,
        Cmd::Jobs(_) => JOB_FIELDS,
        Cmd::Artifacts(_) => ARTIFACT_FIELDS,
        Cmd::Runners(_) => RUNNER_FIELDS,
        Cmd::Logs(_) => FieldTable::Prose(LOGS_ARE_TEXT),
        Cmd::Download(_) => {
            FieldTable::Prose("this command writes files and reports them, and prints no document")
        }
        Cmd::Rerun(_) | Cmd::Delete(_) | Cmd::Watch(_) => {
            FieldTable::Prose("this command reports on stderr and prints no document")
        }
    }
}

fn slug<'a>(rt: &'a Runtime, globals: &GlobalOpts) -> Result<&'a RepoSlug> {
    Ok(&here(rt, globals)?.slug)
}

/// The repository the command works in, and the instance it is on, which a run URL is checked
/// against.
fn here<'a>(rt: &'a Runtime, globals: &GlobalOpts) -> Result<&'a RepoContext> {
    rt.repo(globals)
}

/// [`here`], for a command given `run`: a run URL on this instance names its own repository,
/// by the rule a pull request URL follows (`resolve::repo_for_url`). It wins over the
/// checkout's remotes, and must agree with a repository named outright.
fn here_for(rt: &Runtime, globals: &GlobalOpts, run: Option<&RunRef>) -> Result<RepoContext> {
    match run {
        Some(RunRef::Url(url)) => {
            let on = url.clone().on(rt.host())?;
            crate::cmd::support::resolve::repo_for_url(rt, globals, url.as_str(), &on.slug)
        }
        Some(RunRef::Bare(_) | RunRef::Number(_)) | None => here(rt, globals).cloned(),
    }
}

/// The generated client takes run and job ids as `i32` — the spec declares them `integer` with no
/// format — while the ids themselves are `int64`. An id past `i32::MAX` is refused here with a
/// message rather than wrapped into someone else's run.
pub(crate) fn int(id: i64) -> Result<i32> {
    i32::try_from(id).map_err(|_| support::usage(format!("id {id} is out of range for this API")))
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const RUN: &str = r#"{"id":7,"run_number":3,"display_title":"Add a thing","status":"completed","conclusion":"success","path":"ci.yml@refs/heads/main","event":"push","head_branch":"main","head_sha":"abc123","run_attempt":1,"html_url":"https://forge.test/o/r/actions/runs/3"}"#;
    const JOBS: &str = r#"{"total_count":2,"jobs":[{"id":11,"name":"build","status":"completed","conclusion":"success","labels":["ubuntu-latest"],"run_attempt":1,"runner_name":"r1"},{"id":12,"name":"test","status":"completed","conclusion":"success","labels":["ubuntu-latest"],"run_attempt":1,"runner_name":"r1"}]}"#;
    const ARTIFACTS: &str = r#"{"total_count":1,"artifacts":[{"id":5,"name":"dist","size_in_bytes":2048,"expired":false,"workflow_run":{"id":7}}]}"#;
    const RUNNERS: &str = r#"{"total_count":1,"runners":[{"id":2,"name":"r1","status":"online","busy":false,"disabled":false,"labels":[{"id":1,"name":"ubuntu-latest","type":"custom"}]}]}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, the log text,
    /// and the leaves that print no document.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(200, format!(r#"{{"total_count":1,"workflow_runs":[{RUN}]}}"#)),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/empty/actions/runs",
            Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/empty",
            Canned::json(200, r#"{"id":2,"full_name":"o/empty","has_actions":true}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/actions/runs/7", Canned::json(200, RUN));
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/actions/runs/7/jobs", Canned::json(200, JOBS));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/jobs/11/logs",
            Canned::text(200, "building\n"),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/jobs/12/logs",
            Canned::text(200, "testing\n"),
        );
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/actions/runs/7", t::empty());
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/actions/artifacts", Canned::json(200, ARTIFACTS));
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/actions/runners", Canned::json(200, RUNNERS));

        let runs: [&[&str]; 22] = [
            &["run", "list"],
            &["run", "list", "--json", "id,status"],
            &["run", "list", "--jq", ".[].display_title"],
            &["run", "list", "--json"],
            &["run", "list", "-R", "o/empty"],
            &["run", "list", "-R", "o/empty", "--json", "id"],
            &["run", "view", "7"],
            &["run", "view", "7", "--json", "id,conclusion"],
            &["run", "view", "7", "--log"],
            &["run", "view", "7", "--log", "--json", "id"],
            &["run", "logs", "7"],
            &["run", "logs", "7", "--job", "11"],
            &["run", "logs", "7", "--jq", "."],
            &["run", "logs", "7", "--json"],
            &["run", "jobs", "7"],
            &["run", "jobs", "7", "--json", "id,name"],
            &["run", "artifacts"],
            &["run", "artifacts", "--jq", ".[].name"],
            &["run", "runners"],
            &["run", "runners", "--json", "name,status"],
            &["run", "delete", "7", "--yes", "--json"],
            &["run", "watch", "7", "--jq", "."],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }

    /// Bug this prevents: `run artifacts` and `run runners` making one request and cutting its
    /// answer, so `--paginate` and a `--limit` past Gitea's first page showed that page alone.
    #[test]
    fn artifacts_and_runners_walk_every_page() {
        fn two_pages(
            key: &'static str,
        ) -> impl Fn(&gitea_core::http::transport::RecordedCall) -> Canned {
            move |call| {
                let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let items = match page {
                    1 => r#"{"id":1,"name":"a"},{"id":2,"name":"b"}"#,
                    2 => r#"{"id":3,"name":"c"},{"id":4,"name":"d"}"#,
                    _ => "",
                };
                Canned::json(200, format!(r#"{{"total_count":4,"{key}":[{items}]}}"#))
            }
        }
        for (argv, path, key) in [
            (&["run", "artifacts"][..], "/api/v1/repos/o/r/actions/artifacts", "artifacts"),
            (&["run", "runners"][..], "/api/v1/repos/o/r/actions/runners", "runners"),
        ] {
            let fake = Arc::new(t::on_fn(t::transport(), "GET", path, two_pages(key)));
            let mut all = argv.to_vec();
            all.extend(["--paginate", "--jq", ".[].id"]);
            let (result, out) = t::run_captured(&all, Arc::clone(&fake), t::checkout);
            result.unwrap_or_else(|e| panic!("{all:?}: {e}"));
            assert_eq!(out, "1\n2\n3\n4\n", "{all:?}");
            assert_eq!(t::page_requests(&fake, path), ["page=1 limit=50", "page=2 limit=50"]);

            let fake = Arc::new(t::on_fn(t::transport(), "GET", path, two_pages(key)));
            let mut three = argv.to_vec();
            three.extend(["--limit", "3", "--jq", ".[].id"]);
            let (result, out) = t::run_captured(&three, Arc::clone(&fake), t::checkout);
            result.unwrap_or_else(|e| panic!("{three:?}: {e}"));
            assert_eq!(out, "1\n2\n3\n", "{three:?}");
        }
    }

    /// Bug this prevents: `run logs 7 --jq .` downloading every job's log and only then refusing a
    /// filter that could never apply to text.
    #[test]
    fn the_log_leaves_refuse_machine_flags_before_any_request() {
        let runs: [&[&str]; 6] = [
            &["run", "logs", "7", "--jq", "."],
            &["run", "logs", "7", "--template", "{{.}}"],
            &["run", "view", "7", "--log", "--jq", "."],
            &["run", "view", "7", "--log-failed", "--template", "{{.}}"],
            &["ci", "logs", "--jq", "."],
            &["ci", "logs", "--template", "{{.}}"],
        ];
        for argv in runs {
            let fake = Arc::new(t::transport());
            let result = t::run_argv(argv, Arc::clone(&fake), t::checkout);
            assert_eq!(result.err().map(|e| e.exit_code()), Some(2), "{argv:?}");
            assert!(fake.calls().is_empty(), "{argv:?} sent {:?}", fake.calls());
        }
    }
}
