//! `gea run view`, and the `--exit-status` verdict `watch` shares.

use gitea_client::Api;
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_model::{ActionWorkflowJob, ActionWorkflowRun};

use super::pick::{Pickable, run_or_pick};
use super::rerun::chosen_job;
use super::run_ref::{Fallback, resolve_run};
use super::*;
use crate::args::ActionsOutcome;
use crate::cmd::support;
use crate::cmd::support::Emit;
use crate::cmd::support::render::{Blank, fact};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::Cell;
use crate::output::table::defang_line;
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
    if !(args.log || args.log_failed) && (args.shape.timestamps || args.shape.tail.is_some()) {
        return Err(support::usage(format!(
            "--timestamps and --tail shape a log; add --log or --log-failed, or use `{}`",
            here.command("run logs")
        )));
    }
    let given = run_or_pick(rt, api, slug, args.run.as_ref(), Pickable::Any).await?;

    // `--web` is settled before anything overlaps, because it needs the run's URL and nothing
    // else: opening a browser tab should not also cost a job listing that is never read. Same
    // discipline `repo view` applies to its README. `--no-jobs` is the same single read.
    if args.web || args.no_jobs {
        let run = resolve_run(api, here, &given, Fallback::ToNumber).await?;
        if args.web {
            return support::Interact::of(rt).open(&support::WebUrl::from_server(&run.html_url));
        }
        let rows = run_rows(emit.term(), &run);
        emit.detail(support::to_value(&run)?, rows)?;
        return exit_status(args.exit_status, here, &run, &[]);
    }

    // Every remaining path needs both.
    let (run, jobs) = fetch_view(api, here, &given).await?;

    if args.log || args.log_failed {
        let only = chosen_job(here, &jobs, &given, args.job.as_ref())?;
        let pick = Pick { only, failed: args.log_failed, shape: args.shape };
        print_logs(emit, api, slug, run.id, &jobs, &pick).await?;
        return exit_status(args.exit_status, here, &run, &jobs);
    }

    let mut rows = run_rows(emit.term(), &run);
    for job in &jobs {
        let (key, value) = fact(
            &format!("job {}", defang_line(&job.name)),
            format!(
                "{} (id {}, runs-on {})",
                outcome(&job.status, &job.conclusion),
                job.id,
                labels(&job.labels)
            ),
        );
        rows.push((key, value.into()));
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

/// The run's own rows of `run view`, every value the server sent defanged.
fn run_rows(term: &Term, run: &ActionWorkflowRun) -> Vec<(String, Cell)> {
    let rows = vec![
        fact("title", &run.display_title),
        fact("workflow", workflow_file(&run.path)),
        fact("event", &run.event),
        fact("branch", &run.head_branch),
        fact("commit", &run.head_sha),
        fact(
            "triggered by",
            run.trigger_actor.as_ref().map(|u| u.login.as_str()).unwrap_or_default(),
        ),
        ("started".to_owned(), support::render::ago(run.started_at.as_ref(), Blank::Empty)),
        ("duration".to_owned(), duration(run.started_at.as_ref(), run.completed_at.as_ref())),
        ("attempt".to_owned(), run.run_attempt.to_string()),
        ("id".to_owned(), run.id.to_string()),
        ("number".to_owned(), run.run_number.to_string()),
        fact("url", &run.html_url),
    ];
    let mut rows: Vec<(String, Cell)> = rows.into_iter().map(|(k, v)| (k, v.into())).collect();
    let status = support::render::state_cell(term, outcome(&run.status, &run.conclusion));
    rows.insert(1, ("status".to_owned(), status));
    rows
}

/// `--exit-status`: [`ErrorKind::RunFailed`] (exit 1, as `gh` exits) for a run that finished
/// unsuccessfully, naming the `jobs` that failed. `jobs` may be empty when the caller did not
/// fetch them; the advice then names the run alone.
pub(crate) fn exit_status(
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
                defang_line(&run.status),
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
        // Everything here is the server's text, and the error is printed to a terminal.
        conclusion: defang_line(&run.conclusion),
        failed_jobs: jobs
            .iter()
            .filter(|j| j.conclusion().is_failure())
            .map(|j| defang_line(&j.name))
            .collect(),
        url: Some(defang_line(&run.html_url)).filter(|u| !u.is_empty()),
    }))
}
