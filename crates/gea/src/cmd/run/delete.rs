//! `gea run delete`.

use gitea_client::Api;
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_model::ActionWorkflowRun;

use super::run_ref::{Fallback, RunRef, resolve_run};
use super::*;
use crate::args::YesArg;
use crate::cmd::support;
use crate::cmd::support::targets::Plan;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn delete(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &DeleteArgs,
) -> Result<()> {
    delete_runs(
        api,
        &here_for(rt, globals, Some(&args.run))?,
        std::slice::from_ref(&args.run),
        args.yes,
        |run| {
            support::note(rt.term(), &format!("deleted run {} (#{})", run.id, run.run_number));
        },
    )
    .await
}

/// Resolve every run, confirm once, delete each, and tell `deleted` about each one that went.
///
/// Resolved before the prompt, so what is confirmed is the run that will go — by its id and its
/// number, whichever of the two the user typed. [`Fallback::Never`], because `--yes` skips that
/// prompt: `gea run delete 6442 --yes` run a second time, after 6442 is gone, would otherwise
/// delete the unrelated run numbered #6442. Split from [`delete()`] (with the report passed in) so
/// a `FakeTransport` test can assert no `DELETE` is ever sent for such an id.
pub(super) async fn delete_runs(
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

pub(super) fn delete_prompt(run: &ActionWorkflowRun, slug: &RepoSlug) -> String {
    format!(
        "delete run {} (#{}, {}) of {slug} and its logs",
        run.id,
        run.run_number,
        crate::output::table::defang_line(workflow_file(&run.path))
    )
}
