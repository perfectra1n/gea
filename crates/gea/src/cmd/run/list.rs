//! `gea run list`.

use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_model::ActionWorkflowRun;

use super::*;
use crate::args::ActionsOutcome;
use crate::cmd::ci::target::Target;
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
        if let Some(note) = empty_branch_note(args, here(rt, globals)?) {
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

    let drawn = *emit.term();
    emit.list_value(
        support::to_value(&runs)?,
        runs.len(),
        Shown::truncated("runs").total(total.and_then(|t| u64::try_from(t).ok())),
        |t| {
            t.headers(["STATUS", "TITLE", "WORKFLOW", "BRANCH", "EVENT", "ID", "NUMBER", "AGE"]);
            for r in runs {
                t.row([
                    support::render::state_cell(&drawn, outcome(&r.status, &r.conclusion)),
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
/// "CI never ran". `gea ci` finds those runs by commit instead, so the note names it — unless
/// `gea ci` would read the branch's name as a pull request number or a commit, which it tries
/// first: then the note says what to give it instead.
pub(super) fn empty_branch_note(args: &ListArgs, here: &RepoContext) -> Option<String> {
    args.branch.as_ref().map(|b| match b.parse::<Target>() {
        Ok(Target::Branch(_)) => {
            let ci = here.command_with("ci", &[b]);
            format!("pull_request runs carry no branch on Gitea; `{ci}` finds them by commit")
        }
        Ok(Target::Pr(_) | Target::Commit(_)) | Err(_) => {
            let prs = here.command_with("pr list", &[]).flag_value("--head", b).flag("--state all");
            format!(
                "pull_request runs carry no branch on Gitea; gea ci finds them by commit, given \
                 the branch's pull request number, which `{prs}` shows"
            )
        }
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
    // until the limit is met; `total_count` is the size of the collection, which the banner
    // needs for `Showing 30 of 412`.
    let actor = match &args.user {
        Some(user) => Some(user.resolve(api).await?),
        None => None,
    };
    support::pages(globals, async |page, size| {
        let response = match &args.workflow {
            Some(file) => {
                let q = query::ActionsListWorkflowRunsQuery {
                    actor: actor.clone(),
                    branch: args.branch.clone(),
                    event: args.event.clone(),
                    head_sha: args.commit.clone(),
                    status: args.status.map(|s| s.as_query().to_owned()),
                    page: Some(page),
                    limit: Some(size),
                    ..Default::default()
                };
                api.workflow().runs(&slug.owner, &slug.name, file, &q).await?
            }
            None => {
                let q = query::GetWorkflowRunsQuery {
                    actor: actor.clone(),
                    branch: args.branch.clone(),
                    event: args.event.clone(),
                    head_sha: args.commit.clone(),
                    status: args.status.map(|s| s.as_query().to_owned()),
                    page: Some(page),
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
