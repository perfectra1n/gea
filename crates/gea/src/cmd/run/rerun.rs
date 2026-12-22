//! `gea run rerun`, and the rerun request `gea ci rerun` shares.

use gitea_client::Api;
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::{JobId, RunId};
use gitea_model::ActionWorkflowJob;

use super::pick::{Pickable, run_or_pick};
use super::run_ref::{Fallback, JobRef, RunRef, resolve_job, resolve_run};
use super::*;
use crate::cmd::support;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn rerun(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &RerunArgs,
) -> Result<()> {
    let here = &here_for(rt, globals, args.run.as_ref())?;
    let slug = &here.slug;
    let given = run_or_pick(rt, api, slug, args.run.as_ref(), Pickable::Any).await?;
    let (run, what) = rerun_run(api, here, &given, args).await?;
    let watch = here.command(&format!("run watch {run}"));
    support::note(rt.term(), &format!("requested a rerun of {what}; follow it with `{watch}`"));
    Ok(())
}

/// Resolve the run and ask for the rerun; the rerun's run id and its description.
///
/// [`Fallback::Never`]: a rerun acts, so a bare id that is not a run must not quietly become the
/// run *numbered* that. Split from [`rerun()`] so a `FakeTransport` test can assert that no `POST`
/// is ever sent for such an id.
pub(super) async fn rerun_run(
    api: &Api,
    here: &RepoContext,
    given: &RunRef,
    args: &RerunArgs,
) -> Result<(RunId, String)> {
    let slug = &here.slug;
    let run = resolve_run(api, here, given, Fallback::Never).await?;
    // `--failed` is explicit, so it outranks a job URL; `--job` cannot be combined with it.
    let job = if !args.failed && (args.job.is_some() || given.url_job(here)?.is_some()) {
        let jobs = fetch_jobs(api, slug, run.id).await?;
        chosen_job(here, &jobs, given, args.job.as_ref())?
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
pub(super) fn chosen_job(
    here: &RepoContext,
    jobs: &[ActionWorkflowJob],
    run: &RunRef,
    job: Option<&JobRef>,
) -> Result<Option<JobId>> {
    if let Some(j) = job {
        return resolve_job(jobs, j).map(|j| Some(j.id));
    }
    run.url_job(here)?.map(|id| resolve_job(jobs, &JobRef::Id(id)).map(|j| j.id)).transpose()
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
/// Split out of [`rerun()`] so `gea ci rerun` takes the same route `run rerun --failed` does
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
