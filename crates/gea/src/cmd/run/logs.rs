//! `gea run logs`, and the job-log fetching `run view --log` and `gea ci logs` share.

use std::ops::ControlFlow;

use futures::{StreamExt, TryStreamExt};
use gitea_client::{Api, query};
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::{JobId, RunId};
use gitea_model::{ActionWorkflowJob, ActionWorkflowRun};

use super::follow::{Followed, Tail, follow_jobs};
use super::log_shape::{failed_steps, for_terminal, shape};
use super::pick::{Pickable, run_or_pick};
use super::rerun::chosen_job;
use super::run_ref::{Fallback, RunRef, resolve_run};
use super::*;
use crate::args::ActionsOutcome;
use crate::cmd::support;
use crate::cmd::support::{Emit, Ticker, Timeout};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

pub(super) async fn logs(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &LogsArgs,
) -> Result<()> {
    let here = here(rt, globals)?;
    let slug = &here.slug;
    let given = run_or_pick(rt, api, slug, args.run.as_ref(), Pickable::Any).await?;
    let (run, jobs) = fetch_view(api, here, &given).await?;
    let only = chosen_job(here, &jobs, &given, args.job.as_ref())?;
    if args.follow {
        return follow(emit, api, slug, &run, &jobs, only, args).await;
    }
    let pick = Pick { only, failed: args.failed, shape: args.shape };
    print_logs(emit, api, slug, run.id, &jobs, &pick).await
}

/// `run logs --follow`: every job (or `--job`'s), tailed in job order until each finishes.
async fn follow(
    emit: &mut Emit,
    api: &Api,
    slug: &RepoSlug,
    run: &ActionWorkflowRun,
    jobs: &[ActionWorkflowJob],
    only: Option<JobId>,
    args: &LogsArgs,
) -> Result<()> {
    let followed: Vec<ActionWorkflowJob> =
        jobs.iter().filter(|j| only.is_none_or(|id| j.id == id)).cloned().collect();
    if followed.is_empty() {
        return Err(support::usage(format!(
            "run {} has no jobs yet; follow it with `gea run watch {}`",
            run.id, run.id
        )));
    }
    let timeout = args.timeout.unwrap_or(Timeout::NEVER);
    let mut ticker = Ticker::start(args.interval, timeout)?;
    let tail = Tail { api, slug, run: run.id, stamps: args.shape.timestamps };
    let term = *emit.term();
    let followed = follow_jobs(
        &tail,
        &followed,
        &mut ticker,
        &mut |text| emit.text(&for_terminal(&term, text)),
        &|line| support::note(&term, line),
    )
    .await?;
    match followed {
        Followed::Done => Ok(()),
        Followed::TimedOut => Err(Error::new(ErrorKind::StillPending {
            what: format!("run {}", run.id),
            waited: ticker.waited(),
            resume: {
                let words = format!("run logs {} --follow", run.id);
                let cmd = gitea_core::error::render::command_with(&words, &[], None, Some(slug))
                    .flag_value("--timeout", &timeout.to_string());
                match only {
                    Some(j) => cmd.flag_value("--job", &j.to_string()),
                    None => cmd,
                }
            },
        })),
    }
}

/// Which jobs' logs to print, and how.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Pick {
    /// Only this job (`--job`, or a pasted job URL).
    pub only: Option<JobId>,
    /// Only the jobs that failed, and of each, the failed steps' lines (`--failed`,
    /// `--log-failed`).
    pub failed: bool,
    pub shape: LogShape,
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
    pick: &Pick,
) -> Result<()> {
    let wanted = logged_jobs(jobs, pick.only, pick.failed);
    if wanted.is_empty() {
        let why = match (pick.only, pick.failed) {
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
    let term = *emit.term();
    let shaped: Vec<String> = wanted
        .iter()
        .zip(&logs)
        .map(|(job, text)| {
            // `--job` asked for one job, so it is printed whole.
            let steps = if pick.failed && pick.only.is_none() {
                let (windows, names) = failed_steps(job);
                if !names.is_empty() {
                    support::note(
                        &term,
                        &defang_line(&format!("{}: failed steps: {}", job.name, names.join(", "))),
                    );
                }
                windows
            } else {
                Vec::new()
            };
            shape(text, &pick.shape, &steps)
        })
        .collect();

    // A header per job, because a concatenation with no separators is unreadable once a run has
    // three jobs — and none for a run of one job, where it would only be noise above the log.
    let headed = jobs.len() > 1;
    let sections = wanted
        .iter()
        .zip(&shaped)
        .map(|(job, text)| (headed.then(|| job_header(job)), text.as_str()));
    emit.text(&for_terminal(&term, &concat_logs(sections)))
}

/// The jobs whose logs `run logs` prints: `only` that one, and with `failed_only` just the ones
/// that ended badly — by the same rule that makes the run itself a failure.
pub(super) fn logged_jobs(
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
pub(super) fn job_header(job: &ActionWorkflowJob) -> String {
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
    Ok(String::from_utf8_lossy(&job_log_bytes(api, slug, job).await?).into_owned())
}

/// One job's log as the server sent it, for [`super::follow`], which compares snapshots by byte.
pub(crate) async fn job_log_bytes(api: &Api, slug: &RepoSlug, job: JobId) -> Result<Vec<u8>> {
    let (_, mut body) = api.job().logs(&slug.owner, &slug.name, int(job.get())?).await?;
    let mut buf = Vec::new();
    while let Some(chunk) = body.next().await {
        buf.extend_from_slice(&chunk?);
    }
    Ok(buf)
}
