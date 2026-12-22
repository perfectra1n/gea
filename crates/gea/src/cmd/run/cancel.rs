//! `gea run cancel`.
//!
//! Two routes: `POST …/runs/{run}/cancel` asks the runner to stop the run's jobs and waits for it
//! to say so, and `POST …/runs/{run}/force-cancel` (`--hard`) marks the run cancelled at once,
//! for a runner that went away and will never acknowledge. A run that has already finished is
//! refused before either is sent, so a dry run's preview is honest about what would happen.

use gitea_client::Api;
use gitea_core::context::RepoContext;
use gitea_core::error::Result;
use gitea_model::ActionWorkflowRun;

use super::pick::{Pickable, run_or_pick};
use super::run_ref::{Fallback, RunRef, resolve_run};
use super::{CancelArgs, here_for, int};
use crate::args::ActionsOutcome;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn cancel(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &CancelArgs,
) -> Result<()> {
    let here = &here_for(rt, globals, args.run.as_ref())?;
    let slug = &here.slug;
    let run = run_or_pick(rt, api, slug, args.run.as_ref(), Pickable::Unfinished).await?;
    let cancelled = cancel_run(api, here, &run, args.hard).await?;
    support::note(
        rt.term(),
        &format!(
            "requested cancellation of run {}; follow it with `{}`",
            cancelled.id,
            here.command(&format!("run watch {}", cancelled.id))
        ),
    );
    // A person has the note; a script asked for the run the server answered with.
    if emit.machine() { emit.json(&cancelled) } else { Ok(()) }
}

/// Resolve the run and cancel it; what the server answered.
///
/// [`Fallback::Never`]: a cancel acts, so a bare id that is not a run must not quietly become the
/// run *numbered* that. Split from [`cancel`] so a `FakeTransport` test can assert the route and
/// that nothing is posted for a finished run.
pub(super) async fn cancel_run(
    api: &Api,
    here: &RepoContext,
    r: &RunRef,
    hard: bool,
) -> Result<ActionWorkflowRun> {
    let slug = &here.slug;
    let run = resolve_run(api, here, r, Fallback::Never).await?;
    if run.run_status().is_finished() {
        return Err(support::usage(format!(
            "run {} already finished ({}); nothing to cancel",
            run.id,
            crate::output::table::defang_line(super::outcome(&run.status, &run.conclusion))
        )));
    }
    let (repo, id) = (api.repo(), int(run.id.get())?);
    if hard {
        repo.force_cancel_workflow_run(&slug.owner, &slug.name, id).await
    } else {
        repo.cancel_workflow_run(&slug.owner, &slug.name, id).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;
    use gitea_core::types::ids::RunId;

    use super::*;
    use crate::cmd::support::testing::{self, on};

    const RUNNING: &str = r#"{"id":7,"status":"in_progress"}"#;

    fn running() -> Arc<gitea_core::http::FakeTransport> {
        let fake = on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/7",
            Canned::json(200, RUNNING),
        );
        let fake =
            on(fake, "POST", "/api/v1/repos/o/r/actions/runs/7/cancel", Canned::json(200, RUNNING));
        Arc::new(on(
            fake,
            "POST",
            "/api/v1/repos/o/r/actions/runs/7/force-cancel",
            Canned::json(200, RUNNING),
        ))
    }

    #[tokio::test]
    async fn cancel_posts_to_cancel_and_hard_to_force_cancel() {
        for (hard, path) in [
            (false, "POST /api/v1/repos/o/r/actions/runs/7/cancel"),
            (true, "POST /api/v1/repos/o/r/actions/runs/7/force-cancel"),
        ] {
            let fake = running();
            let api = testing::api(Arc::clone(&fake));
            cancel_run(&api, &testing::here("o", "r"), &RunRef::Bare(RunId::new(7)), hard)
                .await
                .unwrap();
            assert_eq!(testing::requests(&fake), ["GET /api/v1/repos/o/r/actions/runs/7", path]);
        }
    }

    /// Bug this prevents: a cancel posted for a run that already ended, which Gitea answers with
    /// a conflict that names nothing the user typed.
    #[tokio::test]
    async fn a_finished_run_is_refused_before_any_post() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/7",
            Canned::json(200, r#"{"id":7,"status":"completed","conclusion":"success"}"#),
        ));
        let err = cancel_run(
            &testing::api(Arc::clone(&fake)),
            &testing::here("o", "r"),
            &RunRef::Bare(RunId::new(7)),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("run 7 already finished (success)"), "{err}");
        assert!(fake.calls().iter().all(|c| c.method == "GET"));
    }

    /// The `Fallback::Never` contract: run 6442 is gone, and the run numbered 6442 is another run
    /// that must not be cancelled in its place.
    #[tokio::test]
    async fn a_bare_id_that_is_not_a_run_is_not_retried_as_a_number() {
        let fake = on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/6442",
            Canned::json(
                404,
                r#"{"message":"run not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let fake = Arc::new(on(
            fake,
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(
                200,
                r#"{"total_count":1,"workflow_runs":[{"id":9001,"run_number":6442,"status":"queued"}]}"#,
            ),
        ));
        let err = cancel_run(
            &testing::api(Arc::clone(&fake)),
            &testing::here("o", "r"),
            &RunRef::Bare(RunId::new(6442)),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        assert!(fake.calls().iter().all(|c| c.method == "GET"));
    }
}
