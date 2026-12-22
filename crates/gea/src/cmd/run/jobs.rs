//! `gea run jobs`.

use crate::output::table::Cell;
use gitea_client::Api;
use gitea_core::error::Result;

use super::pick::{Pickable, run_or_pick};
use super::*;
use crate::args::ActionsOutcome;
use crate::cmd::support;
use crate::cmd::support::{Emit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn jobs(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &OneArgs,
) -> Result<()> {
    let here = &here_for(rt, globals, args.run.as_ref())?;
    let slug = &here.slug;
    let given = run_or_pick(rt, api, slug, args.run.as_ref(), Pickable::Any).await?;
    let (_, jobs) = fetch_view(api, here, &given).await?;
    let drawn = *emit.term();
    emit.list_value(support::to_value(&jobs)?, jobs.len(), Shown::truncated("jobs"), |t| {
        t.headers(["ID", "NAME", "STATUS", "RUNS-ON", "ATTEMPT", "RUNNER"]);
        for j in &jobs {
            t.row([
                Cell::name(j.id.to_string()),
                Cell::name(j.name.clone()),
                support::render::state_cell(&drawn, outcome(&j.status, &j.conclusion)),
                Cell::name(labels(&j.labels)),
                Cell::name(j.run_attempt.to_string()),
                Cell::name(j.runner_name.clone()),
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
