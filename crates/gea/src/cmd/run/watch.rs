//! `gea run watch`.

use gitea_client::Api;
use gitea_core::error::Result;

use super::run_ref::{Fallback, resolve_run};
use super::view::exit_status;
use super::*;
use crate::args::ActionsOutcome;
use crate::cmd::support;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// Poll a run until it finishes.
///
/// Two properties are asserted by tests rather than assumed:
///
/// * **It does not spin.** Every iteration that does not return sleeps for `--interval`, whose
///   parser refuses zero, so the worst case is one request per second rather than a busy loop
///   hammering the instance.
/// * **It is interruptible.** No `SIGINT` handler is installed, so Ctrl-C keeps its default
///   disposition and kills the process immediately — including in the middle of a sleep.
pub(super) async fn watch(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &WatchArgs,
) -> Result<()> {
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
