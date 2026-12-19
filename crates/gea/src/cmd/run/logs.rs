//! `gea run logs`, and the job-log fetching `run view --log` and `gea ci logs` share.

use std::ops::ControlFlow;

use futures::{StreamExt, TryStreamExt};
use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::{JobId, RunId};
use gitea_model::{ActionWorkflowJob, ActionWorkflowRun};

use super::rerun::chosen_job;
use super::run_ref::{Fallback, RunRef, resolve_run};
use super::*;
use crate::args::ActionsOutcome;
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::global::GlobalOpts;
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
    let (_, mut body) = api.job().logs(&slug.owner, &slug.name, int(job.get())?).await?;
    let mut buf = Vec::new();
    while let Some(chunk) = body.next().await {
        buf.extend_from_slice(&chunk?);
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}
