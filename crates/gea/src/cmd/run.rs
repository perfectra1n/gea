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
//! Every `<RUN>` positional is a [`RunRef`], resolved by [`resolve_run`] before anything else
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
//! # No `run cancel`
//!
//! Gitea 1.27's API has no route that cancels a run; only the web UI can. The command is absent
//! rather than present-and-failing, and `gea run view --web` opens the page that has the button.

use std::ops::ControlFlow;

use clap::{Args as ClapArgs, Subcommand};
use futures::{StreamExt, TryStreamExt};
use gitea_client::{Api, query};
use gitea_core::context::RepoContext;
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_core::http::{Request, encode};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::{JobId, RunId};
use gitea_model::{ActionRunner, ActionWorkflowJob, ActionWorkflowRun};

use crate::cmd::support::render::{Blank, YesNo};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

use crate::cmd::ci::target::Target;
use crate::cmd::run_ref::{Fallback, JobRef, RunRef, resolve_job, resolve_run};

use crate::args::{ActionsOutcome, OwnerScope, RunStatusFilter, RunnerStatus, UserArg, YesArg};
use crate::cmd::support;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{Emit, FieldTable, Prepared, Shown};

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
const RUNNER_FIELDS: FieldTable = FieldTable::Op("getRepoRunner");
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
    /// List the runners registered for this repository, an organization, you, or the instance
    Runners(RunnersArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(long, value_name = "FILE")]
    pub workflow: Option<String>,
    /// Only runs with this status or conclusion
    #[arg(long, value_name = "STATUS", value_enum)]
    pub status: Option<RunStatusFilter>,
    /// Only runs triggered by this event, e.g. `push`, `workflow_dispatch`
    #[arg(long, value_name = "EVENT")]
    pub event: Option<String>,
    /// Only runs on this branch
    #[arg(short = 'b', long, value_name = "BRANCH")]
    pub branch: Option<String>,
    /// Only runs for this commit
    #[arg(long, value_name = "SHA")]
    pub commit: Option<String>,
    /// Only runs triggered by this user
    #[arg(short = 'u', long, value_name = "LOGIN")]
    pub user: Option<UserArg>,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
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
}

#[derive(Debug, ClapArgs)]
pub struct OneArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
}

#[derive(Debug, ClapArgs)]
pub struct RerunArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
    /// Only the jobs that failed, and the jobs that depend on them
    #[arg(long, conflicts_with = "job")]
    pub failed: bool,
    /// Only this job, and the jobs that depend on it: its id, or its name (an unambiguous part
    /// of it)
    #[arg(short = 'j', long, value_name = "JOB")]
    pub job: Option<JobRef>,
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
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
    /// Only this job: its id, or its name (an unambiguous part of it)
    #[arg(short = 'j', long, value_name = "JOB")]
    pub job: Option<JobRef>,
    /// Only the logs of jobs that failed
    #[arg(long)]
    pub failed: bool,
}

#[derive(Debug, ClapArgs)]
pub struct WatchArgs {
    /// The run: an id (6442), a run number (#3623), or the run's URL
    pub run: RunRef,
    /// Seconds between polls
    #[arg(short = 'i', long, value_name = "SECONDS", default_value_t = 3,
          value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub interval: u64,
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
pub struct RunnersArgs {
    /// Runners of an organization instead of this repository
    #[arg(long, value_name = "ORG", conflicts_with_all = ["user", "admin"])]
    pub org: Option<String>,
    /// Your own runners instead of this repository's
    #[arg(long, conflicts_with = "admin")]
    pub user: bool,
    /// Every runner on the instance (admin only)
    #[arg(long)]
    pub admin: bool,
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
            Cmd::Delete(a) => delete(rt, globals, &api, a).await,
            Cmd::Logs(a) => logs(rt, emit, globals, &api, a).await,
            Cmd::Watch(a) => watch(rt, globals, &api, a).await,
            Cmd::Jobs(a) => jobs(rt, emit, globals, &api, a).await,
            Cmd::Artifacts(a) => artifacts(rt, emit, globals, &api, a).await,
            Cmd::Runners(a) => runners(rt, emit, globals, &api, a).await,
        }
    })
}

/// Which generated field table `--json` validates against, per subcommand.
fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => RUN_FIELDS,
        // `--log` turns the command into a text pump, which no output flag can apply to: refused
        // before the logs are downloaded rather than after.
        Cmd::View(a) if a.log || a.log_failed => FieldTable::Prose(LOGS_ARE_TEXT),
        Cmd::View(_) => RUN_FIELDS,
        Cmd::Jobs(_) => JOB_FIELDS,
        Cmd::Artifacts(_) => ARTIFACT_FIELDS,
        Cmd::Runners(_) => RUNNER_FIELDS,
        Cmd::Logs(_) => FieldTable::Prose(LOGS_ARE_TEXT),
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

/// The generated client takes run and job ids as `i32` — the spec declares them `integer` with no
/// format — while the ids themselves are `int64`. An id past `i32::MAX` is refused here with a
/// message rather than wrapped into someone else's run.
pub(crate) fn int(id: i64) -> Result<i32> {
    i32::try_from(id).map_err(|_| support::usage(format!("id {id} is out of range for this API")))
}

// ------------------------------------------------------------------------------------- list

async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let slug = slug(rt, globals)?;
    let (runs, total) = fetch_runs(api, slug, args, globals).await?;
    let runs = &runs;

    // A repository with Actions switched off answers with an empty list, which reads as "no runs
    // yet" and sends the user looking for a workflow bug that is not there.
    if runs.is_empty() {
        warn_if_actions_disabled(rt, api, slug).await;
        if let Some(note) = empty_branch_note(args, here(rt, globals)?) {
            support::note(rt.term(), &note);
        }
    }
    if runs.iter().any(|r| r.run_status().is_queued()) {
        support::note(
            rt.term(),
            "some runs are waiting for a runner. `gea run view <id>` names the labels each job \
             asks for, and `gea run runners` shows the labels your runners offer.",
        );
    }

    let drawn = *emit.term();
    emit.list_value(
        support::to_value(&runs)?,
        runs.len(),
        Shown::truncated("runs").total(total.and_then(|t| u64::try_from(t).ok())),
        |t| {
            t.headers(["STATUS", "TITLE", "WORKFLOW", "BRANCH", "EVENT", "ID", "NUMBER", "AGE"]);
            for r in runs {
                t.row([
                    support::render::state_cell(&drawn, outcome(&r.status, &r.conclusion)),
                    r.display_title.clone(),
                    workflow_file(&r.path).to_owned(),
                    r.head_branch.clone(),
                    r.event.clone(),
                    r.id.to_string(),
                    r.run_number.to_string(),
                    support::render::ago(r.started_at.as_ref(), Blank::Empty),
                ]);
            }
        },
    )
}

/// What to say when `--branch` matched nothing.
///
/// Gitea records no `head_branch` on a `pull_request` run — the branch filter compares against
/// that empty field, so a branch whose only CI is its pull request's lists nothing, and reads as
/// "CI never ran". `gea ci` finds those runs by commit instead, so the note names it — unless
/// `gea ci` would read the branch's name as a pull request number or a commit, which it tries
/// first: then the note says what to give it instead.
fn empty_branch_note(args: &ListArgs, here: &RepoContext) -> Option<String> {
    args.branch.as_ref().map(|b| match b.parse::<Target>() {
        Ok(Target::Branch(_)) => {
            let ci = here.command_with("ci", &[b]);
            format!("pull_request runs carry no branch on Gitea; `{ci}` finds them by commit")
        }
        Ok(Target::Pr(_) | Target::Commit(_)) | Err(_) => {
            let prs = here.command_with("pr list", &[]).flag_value("--head", b).flag("--state all");
            format!(
                "pull_request runs carry no branch on Gitea; gea ci finds them by commit, given \
                 the branch's pull request number, which `{prs}` shows"
            )
        }
    })
}

/// The runs listing, split out so a `FakeTransport` test can assert the query string without a
/// runtime. `--workflow` switches to the per-workflow route, because the repository-wide one has
/// no workflow filter.
async fn fetch_runs(
    api: &Api,
    slug: &RepoSlug,
    args: &ListArgs,
    globals: &GlobalOpts,
) -> Result<(Vec<ActionWorkflowRun>, Option<i64>)> {
    // The route wraps each page in `{total_count, workflow_runs}`, so `support::pages` walks it
    // until the limit is met; `total_count` is the size of the collection, which the banner
    // needs for `Showing 30 of 412`.
    let actor = match &args.user {
        Some(user) => Some(user.resolve(api).await?),
        None => None,
    };
    support::pages(globals, async |page, size| {
        let response = match &args.workflow {
            Some(file) => {
                let q = query::ActionsListWorkflowRunsQuery {
                    actor: actor.clone(),
                    branch: args.branch.clone(),
                    event: args.event.clone(),
                    head_sha: args.commit.clone(),
                    status: args.status.map(|s| s.as_query().to_owned()),
                    page: Some(page),
                    limit: Some(size),
                    ..Default::default()
                };
                api.workflow().runs(&slug.owner, &slug.name, file, &q).await?
            }
            None => {
                let q = query::GetWorkflowRunsQuery {
                    actor: actor.clone(),
                    branch: args.branch.clone(),
                    event: args.event.clone(),
                    head_sha: args.commit.clone(),
                    status: args.status.map(|s| s.as_query().to_owned()),
                    page: Some(page),
                    limit: Some(size),
                    ..Default::default()
                };
                api.run().list(&slug.owner, &slug.name, &q).await?
            }
        };
        Ok((response.workflow_runs, Some(response.total_count)))
    })
    .await
}

// ------------------------------------------------------------------------------------- view

async fn view(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ViewArgs,
) -> Result<()> {
    let here = here(rt, globals)?;
    let slug = &here.slug;

    // `--web` is settled before anything overlaps, because it needs the run's URL and nothing
    // else: opening a browser tab should not also cost a job listing that is never read. Same
    // discipline `repo view` applies to its README.
    if args.web {
        let run = resolve_run(api, here, &args.run, Fallback::ToNumber).await?;
        return support::Interact::of(rt).open(&support::WebUrl::from_server(&run.html_url));
    }

    // Every remaining path needs both.
    let (run, jobs) = fetch_view(api, here, &args.run).await?;

    if args.log || args.log_failed {
        let only = chosen_job(here, &jobs, &args.run, args.job.as_ref())?;
        print_logs(emit, api, slug, run.id, &jobs, only, args.log_failed).await?;
        return exit_status(args.exit_status, here, &run, &jobs);
    }

    let drawn = *emit.term();
    let mut rows = vec![
        ("title".to_owned(), run.display_title.clone()),
        (
            "status".to_owned(),
            support::render::state_cell(&drawn, outcome(&run.status, &run.conclusion)),
        ),
        ("workflow".to_owned(), workflow_file(&run.path).to_owned()),
        ("event".to_owned(), run.event.clone()),
        ("branch".to_owned(), run.head_branch.clone()),
        ("commit".to_owned(), run.head_sha.clone()),
        (
            "triggered by".to_owned(),
            run.trigger_actor.as_ref().map(|u| u.login.clone()).unwrap_or_default(),
        ),
        ("started".to_owned(), support::render::ago(run.started_at.as_ref(), Blank::Empty)),
        ("duration".to_owned(), duration(run.started_at.as_ref(), run.completed_at.as_ref())),
        ("attempt".to_owned(), run.run_attempt.to_string()),
        ("id".to_owned(), run.id.to_string()),
        ("number".to_owned(), run.run_number.to_string()),
        ("url".to_owned(), run.html_url.clone()),
    ];
    for job in &jobs {
        rows.push((
            format!("job {}", job.name),
            format!(
                "{} (id {}, runs-on {})",
                outcome(&job.status, &job.conclusion),
                job.id,
                labels(&job.labels)
            ),
        ));
    }

    emit.detail(support::to_value(&run)?, rows)?;

    // Only when something is actually stuck, because it costs requests.
    if jobs.iter().any(|j| j.run_status().is_queued()) {
        for line in diagnose_waiting(api, slug, &jobs).await {
            support::note(rt.term(), &line);
        }
    }
    exit_status(args.exit_status, here, &run, &jobs)
}

/// `--exit-status`: [`ErrorKind::RunFailed`] (exit 1, as `gh` exits) for a run whose
/// [`Verdict`](crate::args::Verdict) fails, the rule `gea ci` exits by, naming the `jobs` that
/// failed. `jobs` may be empty when the caller did not fetch them; the advice then names the run
/// alone. An unreadable conclusion fails after [`unreadable_note`](crate::args::actions::unreadable_note).
fn exit_status(
    wanted: bool,
    here: &RepoContext,
    run: &ActionWorkflowRun,
    jobs: &[ActionWorkflowJob],
) -> Result<()> {
    use crate::args::Verdict;
    if !wanted {
        return Ok(());
    }
    match run.verdict() {
        Verdict::Passed => return Ok(()),
        Verdict::Pending => {
            return Err(support::usage(format!(
                "run {} has not finished yet (status {}); --exit-status reports a conclusion, \
                 so either wait for it with `{}` or drop the flag",
                run.id,
                run.status,
                here.command_with(&format!("run watch {}", run.id), &[]).flag("--exit-status")
            )));
        }
        Verdict::Unreadable => {
            support::warn(&crate::args::actions::unreadable_note(run.id, &run.conclusion));
        }
        Verdict::Failed => {}
    }
    Err(Error::new(ErrorKind::RunFailed {
        repo: Some(here.repo_ref()),
        run: run.id.to_string(),
        conclusion: run.conclusion.clone(),
        failed_jobs: jobs
            .iter()
            .filter(|j| j.conclusion().is_failure())
            .map(|j| j.name.clone())
            .collect(),
        url: Some(run.html_url.clone()).filter(|u| !u.is_empty()),
    }))
}

// -------------------------------------------------------------------------- rerun / delete

async fn rerun(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &RerunArgs) -> Result<()> {
    let here = here(rt, globals)?;
    let (run, what) = rerun_run(api, here, args).await?;
    let watch = here.command(&format!("run watch {run}"));
    support::note(rt.term(), &format!("requested a rerun of {what}; follow it with `{watch}`"));
    Ok(())
}

/// Resolve the run and ask for the rerun; the rerun's run id and its description.
///
/// [`Fallback::Never`]: a rerun acts, so a bare id that is not a run must not quietly become the
/// run *numbered* that. Split from [`rerun`] so a `FakeTransport` test can assert that no `POST`
/// is ever sent for such an id.
async fn rerun_run(api: &Api, here: &RepoContext, args: &RerunArgs) -> Result<(RunId, String)> {
    let slug = &here.slug;
    let run = resolve_run(api, here, &args.run, Fallback::Never).await?;
    // `--failed` is explicit, so it outranks a job URL; `--job` cannot be combined with it.
    let job = if !args.failed && (args.job.is_some() || args.run.url_job(&here.host)?.is_some()) {
        let jobs = fetch_jobs(api, slug, run.id).await?;
        chosen_job(here, &jobs, &args.run, args.job.as_ref())?
    } else {
        None
    };
    let scope = match (job, args.failed) {
        (Some(job), _) => Rerun::Job(job),
        (None, true) => Rerun::Failed,
        (None, false) => Rerun::All,
    };
    Ok((run.id, request_rerun(api, slug, run.id, scope).await?))
}

/// The job a command should act on: `--job` when given, otherwise the job a pasted
/// `…/jobs/<id>` URL points at, otherwise none (every job).
///
/// `--job` wins over the URL because it is the more deliberate of the two: the URL is whatever
/// page happened to be open.
fn chosen_job(
    here: &RepoContext,
    jobs: &[ActionWorkflowJob],
    run: &RunRef,
    job: Option<&JobRef>,
) -> Result<Option<JobId>> {
    if let Some(j) = job {
        return resolve_job(jobs, j).map(|j| Some(j.id));
    }
    run.url_job(&here.host)?.map(|id| resolve_job(jobs, &JobRef::Id(id)).map(|j| j.id)).transpose()
}

/// Which part of a finished run to run again — the three routes Gitea has for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rerun {
    /// The whole run.
    All,
    /// Only the jobs that failed, and the jobs that depend on them. What `gea ci rerun` asks for.
    Failed,
    /// One job, and the jobs that depend on it.
    Job(JobId),
}

/// Ask for a rerun, and say in words what was asked for.
///
/// Split out of [`rerun`] so `gea ci rerun` takes the same route `run rerun --failed` does
/// rather than a copy of it that could drift, and so the description in the note is the same
/// sentence in both.
pub(crate) async fn request_rerun(
    api: &Api,
    slug: &RepoSlug,
    run: RunId,
    scope: Rerun,
) -> Result<String> {
    let id = int(run.get())?;
    let runs = api.run();
    Ok(match scope {
        Rerun::Job(job) => {
            runs.rerun_job(&slug.owner, &slug.name, id, int(job.get())?).await?;
            format!("job {job} of run {run}")
        }
        Rerun::Failed => {
            runs.rerun_failed(&slug.owner, &slug.name, id).await?;
            format!("the failed jobs of run {run}")
        }
        Rerun::All => {
            runs.rerun(&slug.owner, &slug.name, id).await?;
            format!("run {run}")
        }
    })
}

async fn delete(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &DeleteArgs) -> Result<()> {
    delete_runs(api, here(rt, globals)?, std::slice::from_ref(&args.run), args.yes, |run| {
        support::note(rt.term(), &format!("deleted run {} (#{})", run.id, run.run_number));
    })
    .await
}

/// Resolve every run, confirm once, delete each, and tell `deleted` about each one that went.
///
/// Resolved before the prompt, so what is confirmed is the run that will go — by its id and its
/// number, whichever of the two the user typed. [`Fallback::Never`], because `--yes` skips that
/// prompt: `gea run delete 6442 --yes` run a second time, after 6442 is gone, would otherwise
/// delete the unrelated run numbered #6442. Split from [`delete`] (with the report passed in) so
/// a `FakeTransport` test can assert no `DELETE` is ever sent for such an id.
async fn delete_runs(
    api: &Api,
    here: &RepoContext,
    runs: &[RunRef],
    yes: YesArg,
    mut deleted: impl FnMut(&ActionWorkflowRun),
) -> Result<()> {
    let slug = &here.slug;
    let plan = Plan::resolve(
        runs,
        async |r: &RunRef| resolve_run(api, here, r, Fallback::Never).await,
        |run| run.id,
    )
    .await?;
    plan.confirm(yes, |run| delete_prompt(run, slug))?;
    plan.run(async |run| {
        api.run().delete(&slug.owner, &slug.name, int(run.id.get())?).await?;
        deleted(&run);
        Ok(())
    })
    .await
}

fn delete_prompt(run: &ActionWorkflowRun, slug: &RepoSlug) -> String {
    format!(
        "delete run {} (#{}, {}) of {slug} and its logs",
        run.id,
        run.run_number,
        workflow_file(&run.path)
    )
}

// ------------------------------------------------------------------------------------- logs

async fn logs(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &LogsArgs,
) -> Result<()> {
    let here = here(rt, globals)?;
    let slug = &here.slug;
    let (run, jobs) = fetch_view(api, here, &args.run).await?;
    let only = chosen_job(here, &jobs, &args.run, args.job.as_ref())?;
    print_logs(emit, api, slug, run.id, &jobs, only, args.failed).await
}

/// Concatenate the per-job plaintext logs.
///
/// Gitea has no run-level log route at all, only one per job, so walking the jobs is the only way
/// to get a run's logs — and it produces something you can pipe into `grep -n`, which is the whole
/// reason a porcelain command exists here rather than `gea raw job logs` once per job.
pub(crate) async fn print_logs(
    emit: &mut Emit,
    api: &Api,
    slug: &RepoSlug,
    run: RunId,
    jobs: &[ActionWorkflowJob],
    only: Option<JobId>,
    failed_only: bool,
) -> Result<()> {
    let wanted = logged_jobs(jobs, only, failed_only);
    if wanted.is_empty() {
        let why = match (only, failed_only) {
            (Some(id), true) => format!("job {id} did not fail"),
            (Some(id), false) => format!("this run has no job {id}"),
            (None, true) => "no job in this run failed".to_owned(),
            (None, false) => "this run has no jobs yet".to_owned(),
        };
        let list = gitea_core::error::render::command(
            &format!("run jobs {run}"),
            crate::session::instance().as_deref(),
            Some(slug),
        );
        return Err(support::usage(format!("{why}; `{list}` lists the jobs and their ids")));
    }

    let logs = fetch_logs(api, slug, &wanted).await?;

    // A header per job, because a concatenation with no separators is unreadable once a run has
    // three jobs — and none for a run of one job, where it would only be noise above the log.
    let headed = jobs.len() > 1;
    let sections = wanted
        .iter()
        .zip(&logs)
        .map(|(job, text)| (headed.then(|| job_header(job)), text.as_str()));
    emit.text(&concat_logs(sections))
}

/// The jobs whose logs `run logs` prints: `only` that one, and with `failed_only` just the ones
/// that ended badly — by the same rule that makes the run itself a failure.
fn logged_jobs(
    jobs: &[ActionWorkflowJob],
    only: Option<JobId>,
    failed_only: bool,
) -> Vec<&ActionWorkflowJob> {
    jobs.iter()
        .filter(|j| only.is_none_or(|id| j.id == id))
        .filter(|j| !failed_only || j.conclusion().is_failure())
        .collect()
}

/// `run logs`' per-job header: `==> build (job 11, failure)`. Prefixed with `==>` like `tail -f`
/// on several files.
fn job_header(job: &ActionWorkflowJob) -> String {
    format!("==> {} (job {}, {})", job.name, job.id, outcome(&job.status, &job.conclusion))
}

/// Join job logs into one text stream, each under its header line when it has one.
///
/// Every log is made to end in a newline, so the next header always starts a line of its own
/// even when a step's last output had none. Split out of [`print_logs`] so `gea ci logs`, whose
/// header also names the workflow (`==> ci.yml / build (run 6442, job 11) <==`), shares the
/// assembly and differs only in the words.
pub(crate) fn concat_logs<'a>(
    sections: impl IntoIterator<Item = (Option<String>, &'a str)>,
) -> String {
    let mut out = String::new();
    for (header, text) in sections {
        if let Some(h) = header {
            out.push_str(&h);
            out.push('\n');
        }
        out.push_str(text);
        if !text.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// A run's jobs, every page of them.
///
/// The endpoint wraps the list in `{total_count, jobs}` and pages it, so a matrix build larger
/// than the default page would otherwise lose jobs silently — and `run logs --failed` would then
/// report "no job failed" for a run whose failing job sat on page two.
pub(crate) async fn fetch_jobs(
    api: &Api,
    slug: &RepoSlug,
    run: RunId,
) -> Result<Vec<ActionWorkflowJob>> {
    const PAGE: i32 = 50;
    let run = int(run.get())?;
    let mut jobs = Vec::new();
    support::envelope(
        None,
        async |page| {
            let q = query::ListWorkflowRunJobsQuery {
                page: Some(page),
                limit: Some(PAGE),
                ..Default::default()
            };
            let resp = api.run().jobs(&slug.owner, &slug.name, run, &q).await?;
            Ok((resp.jobs, resp.total_count))
        },
        |page| {
            jobs.extend(page);
            ControlFlow::Continue(())
        },
    )
    .await?;
    Ok(jobs)
}

/// The run a [`RunRef`] names, and its jobs — each fetched once.
///
/// When the reference carries an id (a bare number or a URL), the run is resolved and the jobs of
/// that id are read **concurrently**, since the id is very likely right. Only when resolution fell
/// back to a run *number* — so the resolved id differs from the one guessed — are the guessed
/// jobs discarded and the real run's read. `#N` has no id to guess, so it resolves first.
///
/// `join!` rather than `try_join!` — and then unwrapped in a fixed order. `try_join!` returns
/// whichever error *arrived* first, so a run that is both gone and unreadable would report a
/// different reason depending on the network; unwrapping `run` first keeps the message stable.
/// Split out from [`view`] so a `FakeTransport` test can assert the requests without a
/// [`Runtime`].
pub(crate) async fn fetch_view(
    api: &Api,
    here: &RepoContext,
    r: &RunRef,
) -> Result<(ActionWorkflowRun, Vec<ActionWorkflowJob>)> {
    let slug = &here.slug;
    let guess = match r {
        RunRef::Bare(id) => *id,
        // Checked before either request: a URL on another instance names no run here.
        RunRef::Url(url) => url.clone().on(&here.host)?.page.run,
        RunRef::Number(_) => {
            let run = resolve_run(api, here, r, Fallback::ToNumber).await?;
            let jobs = fetch_jobs(api, slug, run.id).await?;
            return Ok((run, jobs));
        }
    };
    let (run, jobs) =
        futures::join!(resolve_run(api, here, r, Fallback::ToNumber), fetch_jobs(api, slug, guess));
    let run = run?;
    if run.id == guess {
        return Ok((run, jobs?));
    }
    let jobs = fetch_jobs(api, slug, run.id).await?;
    Ok((run, jobs))
}

/// Every wanted job's log, [`LOG_CONCURRENCY`] at a time, **in `wanted` order**.
///
/// `buffered` rather than `buffer_unordered`: the logs are zipped straight back onto `wanted` to
/// build the output, and an unordered stream would file each job's log under a different job's
/// `==>` header.
pub(crate) async fn fetch_logs(
    api: &Api,
    slug: &RepoSlug,
    wanted: &[&ActionWorkflowJob],
) -> Result<Vec<String>> {
    futures::stream::iter(wanted.iter().map(|job| job_log(api, slug, job.id)))
        .buffered(LOG_CONCURRENCY)
        .try_collect()
        .await
}

/// One job's log as text, decoded lossily: a log can carry any bytes a step printed, and failing
/// the whole command over one of them would be worse than a replacement character.
pub(crate) async fn job_log(api: &Api, slug: &RepoSlug, job: JobId) -> Result<String> {
    let (_, mut body) = api.job().logs(&slug.owner, &slug.name, int(job.get())?).await?;
    let mut buf = Vec::new();
    while let Some(chunk) = body.next().await {
        buf.extend_from_slice(&chunk?);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

// ------------------------------------------------------------------------------------ watch

/// Poll a run until it finishes.
///
/// Two properties are asserted by tests rather than assumed:
///
/// * **It does not spin.** Every iteration that does not return sleeps for `--interval`, whose
///   parser refuses zero, so the worst case is one request per second rather than a busy loop
///   hammering the instance.
/// * **It is interruptible.** No `SIGINT` handler is installed, so Ctrl-C keeps its default
///   disposition and kills the process immediately — including in the middle of a sleep.
async fn watch(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &WatchArgs) -> Result<()> {
    let here = here(rt, globals)?;
    let slug = &here.slug;
    let interval = std::time::Duration::from_secs(args.interval);
    // The first poll is the resolution itself; every later one is by the resolved id.
    let mut run = resolve_run(api, here, &args.run, Fallback::ToNumber).await?;
    let id = int(run.id.get())?;
    let mut announced_wait = false;

    loop {
        if run.run_status().is_finished() {
            support::note(
                rt.term(),
                &format!(
                    "run {} ({}) finished: {}",
                    run.id,
                    workflow_file(&run.path),
                    outcome(&run.status, &run.conclusion)
                ),
            );
            // The jobs are not fetched here: a finished watch should cost one request.
            return exit_status(args.exit_status, here, &run, &[]);
        }

        // Diagnose once, not every poll: a run waiting on a label nobody offers will still be
        // waiting on the next poll, and repeating the explanation every three seconds is noise.
        if !announced_wait && run.run_status().is_queued() {
            let jobs = fetch_jobs(api, slug, run.id).await?;
            for line in diagnose_waiting(api, slug, &jobs).await {
                support::note(rt.term(), &line);
            }
            announced_wait = true;
        }
        support::note(rt.term(), &format!("run {} is {} …", run.id, run.status));
        tokio::time::sleep(interval).await;
        run = api.run().view(&slug.owner, &slug.name, id).await?;
    }
}

// ------------------------------------------------------------------------------------- jobs

async fn jobs(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &OneArgs,
) -> Result<()> {
    let here = here(rt, globals)?;
    let slug = &here.slug;
    let (_, jobs) = fetch_view(api, here, &args.run).await?;
    let drawn = *emit.term();
    emit.list_value(support::to_value(&jobs)?, jobs.len(), Shown::truncated("jobs"), |t| {
        t.headers(["ID", "NAME", "STATUS", "RUNS-ON", "ATTEMPT", "RUNNER"]);
        for j in &jobs {
            t.row([
                j.id.to_string(),
                j.name.clone(),
                support::render::state_cell(&drawn, outcome(&j.status, &j.conclusion)),
                labels(&j.labels),
                j.run_attempt.to_string(),
                j.runner_name.clone(),
            ]);
        }
    })?;
    if jobs.iter().any(|j| j.run_status().is_queued()) {
        for line in diagnose_waiting(api, slug, &jobs).await {
            support::note(rt.term(), &line);
        }
    }
    Ok(())
}

// -------------------------------------------------------------------------------- artifacts

async fn artifacts(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ArtifactsArgs,
) -> Result<()> {
    let here = here(rt, globals)?;
    let slug = &here.slug;
    let (owner, name) = (encode::seg(&slug.owner)?, encode::seg(&slug.name)?);
    let route = match &args.run {
        Some(r) => {
            let run = resolve_run(api, here, r, Fallback::ToNumber).await?;
            let path = format!("/repos/{owner}/{name}/actions/runs/{}/artifacts", run.id.get());
            query::GetArtifactsOfRunQuery { name: args.name.clone() }
                .apply(Request::get(path).scope("read:repository"))
        }
        None => {
            let path = format!("/repos/{owner}/{name}/actions/artifacts");
            query::GetArtifactsQuery { name: args.name.clone() }
                .apply(Request::get(path).scope("read:repository"))
        }
    };
    let (items, _) = support::pages(globals, async |page, size| {
        let response: gitea_model::ActionArtifactsResponse =
            api.client().json(paged(route.clone(), page, size)).await?;
        Ok((response.artifacts, Some(response.total_count)))
    })
    .await?;

    emit.list_value(support::to_value(&items)?, items.len(), Shown::truncated("artifacts"), |t| {
        t.headers(["ID", "NAME", "SIZE", "RUN", "EXPIRED", "AGE"]);
        for a in &items {
            t.row([
                a.id.to_string(),
                a.name.clone(),
                size(a.size_in_bytes),
                a.workflow_run.as_ref().map(|r| r.id.to_string()).unwrap_or_default(),
                support::render::yes_no(a.expired, YesNo::YesBlank).to_owned(),
                support::render::ago(a.created_at.as_ref(), Blank::Empty),
            ]);
        }
    })
}

// ---------------------------------------------------------------------------------- runners

async fn runners(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &RunnersArgs,
) -> Result<()> {
    let scope = OwnerScope::from_flags(args.org.as_deref(), args.user, args.admin, || {
        slug(rt, globals).cloned()
    })?;
    let (items, _) = list_runners(api, globals, &scope, None, |_| true).await?;

    let drawn = *emit.term();
    emit.list_value(support::to_value(&items)?, items.len(), Shown::truncated("runners"), |t| {
        t.headers(["ID", "NAME", "STATUS", "LABELS", "BUSY", "DISABLED"]);
        for r in &items {
            t.row([
                r.id.to_string(),
                r.name.clone(),
                support::render::state_cell(&drawn, &r.status),
                labels(&runner_labels(r)),
                support::render::yes_no(r.busy, YesNo::YesBlank).to_owned(),
                support::render::yes_no(r.disabled, YesNo::YesBlank).to_owned(),
            ]);
        }
    })?;
    if items.is_empty() && matches!(scope, OwnerScope::Repo(_)) {
        support::note(
            rt.term(),
            "no runner is registered against this repository. Gitea lists organization and \
             instance runners separately — try `gea run runners --org <owner>` or `--admin` — and \
             if none of those carry the labels your workflows' `runs-on:` values name, jobs will \
             wait forever. Register one with `act_runner register`.",
        );
    }
    Ok(())
}

/// The runners `scope` can use, walked page by page under `-L`/`--paginate`, keeping those
/// `keep` accepts before the window is cut; `disabled` is the route's own filter. Answers the
/// runners and the size of the whole (unfiltered) collection.
pub(crate) async fn list_runners(
    api: &Api,
    globals: &GlobalOpts,
    scope: &OwnerScope,
    disabled: Option<bool>,
    keep: impl Fn(&ActionRunner) -> bool,
) -> Result<(Vec<ActionRunner>, Option<i64>)> {
    let route = match scope {
        OwnerScope::Global => query::GetAdminRunnersQuery { disabled }
            .apply(Request::get("/admin/actions/runners").scope("read:admin")),
        OwnerScope::Me => query::GetUserRunnersQuery { disabled }
            .apply(Request::get("/user/actions/runners").scope("read:user")),
        OwnerScope::Org(org) => query::GetOrgRunnersQuery { disabled }.apply(
            Request::get(format!("/orgs/{}/actions/runners", encode::seg(org)?))
                .scope("read:organization"),
        ),
        OwnerScope::Repo(slug) => {
            let path = format!(
                "/repos/{}/{}/actions/runners",
                encode::seg(&slug.owner)?,
                encode::seg(&slug.name)?
            );
            query::GetRepoRunnersQuery { disabled }
                .apply(Request::get(path).scope("read:repository"))
        }
    };
    support::pages_where(
        globals,
        async |page, size| {
            let response: gitea_model::ActionRunnersResponse =
                api.client().json(paged(route.clone(), page, size)).await?;
            Ok((response.runners, Some(response.total_count)))
        },
        keep,
    )
    .await
}

/// Page `page` of `size` items of an Actions route that wraps its pages in `{total_count,
/// <items>}` and whose API description declares no `page` or `limit` (the runner and artifact
/// lists). Gitea reads both there as on every list, but the generated operation has no way to
/// send them, so the request is built here: the route's path and token scope, its filters through
/// the generated query struct, and the page on top.
fn paged(route: Request, page: i32, size: i32) -> Request {
    route.query("page", page).query("limit", size)
}

/// A runner's label names. Gitea sends them as objects (`{id, name, type}`), but only the name is
/// what `runs-on:` matches against.
fn runner_labels(r: &ActionRunner) -> Vec<String> {
    r.labels.iter().map(|l| l.name.clone()).collect()
}

// -------------------------------------------------------------------------------- diagnosis

/// Every runner this token can see that could serve `slug`: the repository's own, the owning
/// organization's, and the instance's. See the module docs for why this takes three calls.
///
/// Each scope is best-effort. A diagnosis is a courtesy: a token that cannot list organization
/// or instance runners still gets its real output, plus a line saying what was not looked at.
async fn candidate_runners(api: &Api, slug: &RepoSlug) -> (Vec<ActionRunner>, Vec<&'static str>) {
    // All bound up front: each is borrowed by a future the `join!` below holds across awaits.
    let (repos, orgs, admin) = (api.repo(), api.org(), api.admin());
    let (rq, oq, aq) = (
        query::GetRepoRunnersQuery::default(),
        query::GetOrgRunnersQuery::default(),
        query::GetAdminRunnersQuery::default(),
    );
    let (repo, org, admin) = futures::join!(
        repos.get_repo_runners(&slug.owner, &slug.name, &rq),
        orgs.get_org_runners(&slug.owner, &oq),
        admin.get_admin_runners(&aq),
    );
    let mut runners: Vec<ActionRunner> = Vec::new();
    let mut unseen = Vec::new();
    for (scope, got) in [("repository", repo), ("organization", org), ("instance", admin)] {
        match got {
            Ok(r) => {
                for runner in r.runners {
                    // The admin listing repeats every repository and organization runner.
                    if !runners.iter().any(|x| x.id == runner.id) {
                        runners.push(runner);
                    }
                }
            }
            Err(_) => unseen.push(scope),
        }
    }
    (runners, unseen)
}

/// Explain, in words, why each waiting job is waiting.
///
/// This is the command group's reason to exist. Gitea will not tell you that a job's
/// `runs-on:` label matches no runner — the job simply sits in `queued` with no error, no
/// warning, and a green API response. So: fetch the runners that could serve this repository and
/// compare label sets.
///
/// A runner can take a job only if it carries **every** label the job asks for, which is why the
/// check is a superset test rather than an intersection.
pub(crate) async fn diagnose_waiting(
    api: &Api,
    slug: &RepoSlug,
    jobs: &[ActionWorkflowJob],
) -> Vec<String> {
    let (runners, unseen) = candidate_runners(api, slug).await;
    let mut lines: Vec<String> = jobs
        .iter()
        .filter(|j| j.run_status().is_queued())
        .map(|j| explain_job(j, &runners))
        .collect();
    // Only worth saying when nothing matched: if a runner could take the job, what we could not
    // see does not change the answer.
    if !unseen.is_empty() && lines.iter().any(|l| l.contains("no runner matches")) {
        lines.push(format!(
            "(this token cannot list {} runners, so a matching runner registered there would not \
             have been seen)",
            unseen.join(" or ")
        ));
    }
    lines
}

fn explain_job(job: &ActionWorkflowJob, runners: &[ActionRunner]) -> String {
    let wanted = &job.labels;
    if wanted.is_empty() {
        return format!("job {} is {} and declares no runs-on labels", job.name, job.status);
    }
    let matching: Vec<&ActionRunner> = runners
        .iter()
        .filter(|r| !r.disabled)
        .filter(|r| wanted.iter().all(|l| r.labels.iter().any(|rl| &rl.name == l)))
        .collect();

    if matching.is_empty() {
        let offered: Vec<String> = runners
            .iter()
            .map(|r| format!("{} [{}]", r.name, runner_labels(r).join(",")))
            .collect();
        let have = if offered.is_empty() {
            "no runner is visible to this repository".to_owned()
        } else {
            format!("visible runners offer: {}", offered.join("; "))
        };
        return format!(
            "job {} requires runs-on {}, but no runner matches all labels. The job will wait indefinitely. {have}",
            job.name,
            labels(wanted),
        );
    }
    if matching.iter().all(|r| RunnerStatus::from(r.status.as_str()) == RunnerStatus::Offline) {
        return format!(
            "job {} wants runs-on {}, and the only runner(s) with those labels are offline: {}",
            job.name,
            labels(wanted),
            matching.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    format!(
        "job {} wants runs-on {} and {} could take it; it is queued behind other work",
        job.name,
        labels(wanted),
        matching.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
    )
}

/// Warn when the repository has Actions turned off, which makes every listing empty.
pub(crate) async fn warn_if_actions_disabled(rt: &Runtime, api: &Api, slug: &RepoSlug) {
    let Ok(repo) = api.repo().get(&slug.owner, &slug.name).await else { return };
    if !repo.has_actions {
        support::note(
            rt.term(),
            &format!(
                "Actions is disabled for {slug}. Enable it in the repository's settings, or with \
                 `gea repo edit --enable-actions`."
            ),
        );
    }
}

// ----------------------------------------------------------------------------------- helpers

/// What to print in a STATUS column: how it ended when it has ended, where it is otherwise.
pub(crate) fn outcome<'a>(status: &'a str, conclusion: &'a str) -> &'a str {
    if conclusion.is_empty() { status } else { conclusion }
}

/// A run's `path`, which Gitea spells `<workflow file>@<ref>`, in its two parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkflowPath<'a> {
    /// The workflow file: `ci.yml`, `deploy@prod.yml`.
    pub file: &'a str,
    /// The ref the run was for, as Gitea gave it (`refs/heads/main`); `None` when there is none.
    pub git_ref: Option<&'a str>,
}

impl<'a> WorkflowPath<'a> {
    /// Split `path` at the `@` that starts the ref. Both a file name and a ref may contain an
    /// `@`, so it is the one before `refs/` when there is one (a ref Gitea gives in full), and
    /// otherwise the last. The server wrote it, so nothing is refused: a part that would be
    /// empty is no part, and the ref is then absent, with the whole path as the file.
    pub(crate) fn parse(path: &'a str) -> Self {
        let at = path.find("@refs/").or_else(|| path.rfind('@'));
        let parts = at
            .and_then(|i| path.split_at_checked(i))
            .map(|(file, rest)| (file, rest.strip_prefix('@').unwrap_or(rest)));
        match parts {
            Some((file, git_ref)) if !file.is_empty() && !git_ref.is_empty() => {
                Self { file, git_ref: Some(git_ref) }
            }
            Some((file, _)) if !file.is_empty() => Self { file, git_ref: None },
            _ => Self { file: path, git_ref: None },
        }
    }
}

/// `ci.yml` from the run's `path`: [`WorkflowPath::file`].
pub(crate) fn workflow_file(path: &str) -> &str {
    WorkflowPath::parse(path).file
}

/// Labels as `a, b`, or a dash when there are none. A dash rather than an empty cell because in
/// this table an empty `RUNS-ON` is itself the bug being looked for.
pub(crate) fn labels(labels: &[String]) -> String {
    if labels.is_empty() { "-".to_owned() } else { labels.join(", ") }
}

/// Wall-clock time between two timestamps, or nothing when either is unset — which is what a run
/// that has not started, or not finished, reports.
pub(crate) fn duration(
    started: Option<&gitea_core::types::Timestamp>,
    completed: Option<&gitea_core::types::Timestamp>,
) -> String {
    let (Some(s), Some(c)) = (started, completed) else { return String::new() };
    if s.is_unset() || c.is_unset() {
        return String::new();
    }
    format_seconds(c.as_jiff().as_second() - s.as_jiff().as_second())
}

fn format_seconds(seconds: i64) -> String {
    if seconds <= 0 {
        return String::new();
    }
    let (m, s) = (seconds / 60, seconds % 60);
    if m == 0 { format!("{s}s") } else { format!("{m}m{s:02}s") }
}

/// Bytes as `1.4 MiB`. Binary units, because that is what Gitea's own UI shows.
fn size(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::Term;
    use gitea_core::http::transport::Canned;
    use gitea_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use gitea_core::types::ids::RunNumber;
    use gitea_model::ActionRunnerLabel;
    use std::sync::Arc;

    fn api_for(fake: Arc<FakeTransport>) -> Api {
        Api::new(
            Client::builder("https://git.example.org", Auth::token("t"))
                .transport(fake)
                // A retry would double every recorded call and make the assertions lie.
                .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("a well-formed base URL"),
        )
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
        ListArgs {
            workflow: None,
            status: None,
            event: None,
            branch: None,
            commit: None,
            user: None,
        }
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
        let (runs, _) = fetch_runs(
            &api_for(fake.clone()),
            &RepoSlug::new("o", "r"),
            &args,
            &GlobalOpts::default(),
        )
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
            fetch_runs(&api_for(fake), &RepoSlug::new("o", "r"), &no_filters(), &two)
                .await
                .unwrap();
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
            Harness::command()
                .try_get_matches_from(["gea", "watch", "1", "--interval", "0"])
                .is_err()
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
        let (run, jobs) = fetch_view(
            &api_for(fake.clone()),
            &crate::cmd::support::testing::here("o", "r"),
            &RunRef::Bare(RunId::new(7)),
        )
        .await
        .unwrap();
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
                .on(
                    get(),
                    "/api/v1/repos/o/r/actions/runs/6442/jobs",
                    Canned::json(200, JOBS_6442),
                ),
        );
        let r: RunRef = "#3623".parse().unwrap();
        let (run, jobs) =
            fetch_view(&api_for(fake.clone()), &crate::cmd::support::testing::here("o", "r"), &r)
                .await
                .unwrap();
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
                .on(
                    get(),
                    "/api/v1/repos/o/r/actions/runs/6442/jobs",
                    Canned::json(200, JOBS_6442),
                ),
        );
        let r: RunRef = "https://git.example.org/o/r/actions/runs/6442/jobs/23".parse().unwrap();
        let (run, jobs) =
            fetch_view(&api_for(fake.clone()), &crate::cmd::support::testing::here("o", "r"), &r)
                .await
                .unwrap();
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
        let usage = |e: Error| assert_eq!(e.exit_code(), 2, "{e}");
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
                .on(
                    get(),
                    "/api/v1/repos/o/r/actions/runs/6442/jobs",
                    Canned::json(200, JOBS_6442),
                ),
        );
        let (run, jobs) = fetch_view(
            &api_for(fake.clone()),
            &crate::cmd::support::testing::here("o", "r"),
            &RunRef::Bare(RunId::new(3623)),
        )
        .await
        .unwrap();
        assert_eq!(run.id.get(), 6442);
        assert_eq!(jobs.iter().map(|j| j.id.get()).collect::<Vec<_>>(), [21, 22, 23]);
        // The run itself is never read a second time by its resolved id.
        assert!(!paths(&fake).iter().any(|p| p == "/api/v1/repos/o/r/actions/runs/6442"));
    }

    fn here() -> RepoContext {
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
        assert_eq!(
            chosen_job(&here(), &jobs, &RunRef::Bare(RunId::new(6442)), None).unwrap(),
            None
        );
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
                .on(
                    "DELETE".parse().unwrap(),
                    "/api/v1/repos/o/r/actions/runs/9001",
                    Canned::new(204),
                ),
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
            &crate::cmd::support::testing::here("o", "r"),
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
            &crate::cmd::support::testing::here("o", "r"),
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
            let err = rerun_run(
                &api_for(fake.clone()),
                &crate::cmd::support::testing::here("o", "r"),
                &args,
            )
            .await
            .unwrap_err();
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
        let jobs =
            fetch_jobs(&api_for(fake.clone()), &RepoSlug::new("o", "r"), RunId::new(7)).await;
        let jobs = jobs.unwrap();
        assert_eq!(
            crate::cmd::support::testing::page_requests(
                &fake,
                "/api/v1/repos/o/r/actions/runs/7/jobs"
            ),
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
        let logs =
            fetch_logs(&api_for(fake.clone()), &RepoSlug::new("o", "r"), &wanted).await.unwrap();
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
        assert_eq!(
            out,
            "==> build (job 11, failure)\nno newline at the end\n==> next\nline\nbare\n"
        );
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
