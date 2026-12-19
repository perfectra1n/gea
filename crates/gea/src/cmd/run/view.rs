//! `gea run view`, and the `--exit-status` verdict `watch` shares.

use gitea_client::Api;
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_model::{ActionWorkflowJob, ActionWorkflowRun};

use super::rerun::chosen_job;
use super::run_ref::{Fallback, resolve_run};
use super::*;
use crate::args::ActionsOutcome;
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::cmd::support::render::Blank;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn view(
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

/// `--exit-status`: [`ErrorKind::RunFailed`] (exit 1, as `gh` exits) for a run that finished
/// unsuccessfully, naming the `jobs` that failed. `jobs` may be empty when the caller did not
/// fetch them; the advice then names the run alone.
pub(super) fn exit_status(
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
