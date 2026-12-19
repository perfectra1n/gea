//! `gea run jobs`.

use gitea_client::Api;
use gitea_core::error::Result;

use super::pick::{Pickable, run_or_pick};
use super::*;
use crate::args::ActionsOutcome;
use crate::cmd::support;
use crate::cmd::support::{Emit, Shown};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

pub(super) async fn jobs(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &OneArgs,
) -> Result<()> {
    let slug = slug(rt, globals)?;
    let given = run_or_pick(rt, api, slug, args.run.as_ref(), Pickable::Any).await?;
    let (_, jobs) = fetch_view(api, slug, &given).await?;
    emit.list_value(support::to_value(&jobs)?, jobs.len(), Shown::truncated("jobs"), |t| {
        t.headers(["ID", "NAME", "STATUS", "RUNS-ON", "ATTEMPT", "RUNNER"]);
        for j in &jobs {
            t.row([
                j.id.to_string(),
                defang_line(&j.name),
                support::render::state_cell(
                    rt.term(),
                    defang_line(outcome(&j.status, &j.conclusion)),
                ),
                defang_line(&labels(&j.labels)),
                j.run_attempt.to_string(),
                defang_line(&j.runner_name),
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
