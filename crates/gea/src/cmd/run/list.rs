//! `gea run list`.

use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_model::ActionWorkflowRun;

use super::*;
use crate::args::ActionsOutcome;
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::{Emit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

pub(super) async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let slug = slug(rt, globals)?;
    let (runs, total) = fetch_runs(api, slug, args, globals).await?;
    let runs = &runs;

    // A repository with Actions switched off answers with an empty list, which reads as "no runs
    // yet" and sends the user looking for a workflow bug that is not there.
    if runs.is_empty() {
        warn_if_actions_disabled(rt, api, slug).await;
        if let Some(note) = empty_branch_note(args) {
            support::note(rt.term(), &note);
        }
    }
    if runs.iter().any(|r| r.run_status().is_queued()) {
        support::note(
            rt.term(),
            "some runs are waiting for a runner. `gea run view <id>` names the labels each job \
             asks for, and `gea run runners` shows the labels your runners offer.",
        );
    }

    emit.list_value(
        support::to_value(&runs)?,
        runs.len(),
        Shown::truncated("runs").total(total.and_then(|t| u64::try_from(t).ok())),
        |t| {
            t.headers(["STATUS", "TITLE", "WORKFLOW", "BRANCH", "EVENT", "ID", "NUMBER", "AGE"]);
            for r in runs {
                t.row([
                    support::render::state_cell(rt.term(), outcome(&r.status, &r.conclusion)),
                    r.display_title.clone(),
                    workflow_file(&r.path).to_owned(),
                    r.head_branch.clone(),
                    r.event.clone(),
                    r.id.to_string(),
                    r.run_number.to_string(),
                    support::render::ago(r.started_at.as_ref(), Blank::Empty),
                ]);
            }
        },
    )
}

/// What to say when `--branch` matched nothing.
///
/// Gitea records no `head_branch` on a `pull_request` run — the branch filter compares against
/// that empty field, so a branch whose only CI is its pull request's lists nothing, and reads as
/// "CI never ran". `gea ci` finds those runs by commit instead, so the note names it.
pub(super) fn empty_branch_note(args: &ListArgs) -> Option<String> {
    args.branch.as_ref().map(|b| {
        format!("pull_request runs carry no branch on Gitea; `gea ci {b}` finds them by commit")
    })
}

/// The runs listing, split out so a `FakeTransport` test can assert the query string without a
/// runtime. `--workflow` switches to the per-workflow route, because the repository-wide one has
/// no workflow filter.
pub(super) async fn fetch_runs(
    api: &Api,
    slug: &RepoSlug,
    args: &ListArgs,
    globals: &GlobalOpts,
) -> Result<(Vec<ActionWorkflowRun>, Option<i64>)> {
    // The route wraps each page in `{total_count, workflow_runs}`, so `support::pages` walks it
    // for `--paginate` and trims the one page otherwise. The server clamps `limit` to
    // `max_response_items` but never *below* what we asked for, so the trim only trims;
    // `total_count` is the size of the collection, which the banner needs for `Showing 30 of 412`.
    support::pages(globals, async |page, size| {
        let response = match &args.workflow {
            Some(file) => {
                let q = query::ActionsListWorkflowRunsQuery {
                    actor: args.user.clone(),
                    branch: args.branch.clone(),
                    event: args.event.clone(),
                    head_sha: args.commit.clone(),
                    status: args.status.map(|s| s.as_query().to_owned()),
                    page,
                    limit: Some(size),
                    ..Default::default()
                };
                api.workflow().runs(&slug.owner, &slug.name, file, &q).await?
            }
            None => {
                let q = query::GetWorkflowRunsQuery {
                    actor: args.user.clone(),
                    branch: args.branch.clone(),
                    event: args.event.clone(),
                    head_sha: args.commit.clone(),
                    status: args.status.map(|s| s.as_query().to_owned()),
                    page,
                    limit: Some(size),
                    ..Default::default()
                };
                api.run().list(&slug.owner, &slug.name, &q).await?
            }
        };
        Ok((response.workflow_runs, Some(response.total_count)))
    })
    .await
}
