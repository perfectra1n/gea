//! `gea run runners`, and the diagnosis of a job that waits for a runner.

use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_model::{ActionRunner, ActionWorkflowJob};

use super::*;
use crate::args::{ActionsOutcome, OwnerScope, RunnerStatus};
use crate::cmd::support;
use crate::cmd::support::render::YesNo;
use crate::cmd::support::{Emit, Shown};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

pub(super) async fn runners(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &RunnersArgs,
) -> Result<()> {
    let limit = support::Window::new(None, globals).cap();
    let scope = OwnerScope::from_flags(args.org.as_deref(), args.user, args.admin, || {
        slug(rt, globals).cloned()
    })?;
    let mut items: Vec<ActionRunner> = match &scope {
        OwnerScope::Global => {
            let q = query::GetAdminRunnersQuery::default();
            api.admin().get_admin_runners(&q).await?.runners
        }
        OwnerScope::Me => {
            let q = query::GetUserRunnersQuery::default();
            api.user().get_user_runners(&q).await?.runners
        }
        OwnerScope::Org(org) => {
            let q = query::GetOrgRunnersQuery::default();
            api.org().get_org_runners(org, &q).await?.runners
        }
        OwnerScope::Repo(slug) => {
            let q = query::GetRepoRunnersQuery::default();
            api.repo().get_repo_runners(&slug.owner, &slug.name, &q).await?.runners
        }
    };
    items.truncate(limit);

    emit.list_value(support::to_value(&items)?, items.len(), Shown::truncated("runners"), |t| {
        t.headers(["ID", "NAME", "STATUS", "LABELS", "BUSY", "DISABLED"]);
        for r in &items {
            t.row([
                r.id.to_string(),
                defang_line(&r.name),
                support::render::state_cell(rt.term(), defang_line(&r.status)),
                defang_line(&labels(&runner_labels(r))),
                support::render::yes_no(r.busy, YesNo::YesBlank).to_owned(),
                support::render::yes_no(r.disabled, YesNo::YesBlank).to_owned(),
            ]);
        }
    })?;
    if items.is_empty() && matches!(scope, OwnerScope::Repo(_)) {
        support::note(
            rt.term(),
            "no runner is registered against this repository. Gitea lists organization and \
             instance runners separately — try `gea run runners --org <owner>` or `--admin` — and \
             if none of those carry the labels your workflows' `runs-on:` values name, jobs will \
             wait forever. Register one with `act_runner register`.",
        );
    }
    Ok(())
}

/// A runner's label names. Gitea sends them as objects (`{id, name, type}`), but only the name is
/// what `runs-on:` matches against.
pub(super) fn runner_labels(r: &ActionRunner) -> Vec<String> {
    r.labels.iter().map(|l| l.name.clone()).collect()
}

// -------------------------------------------------------------------------------- diagnosis

/// Every runner this token can see that could serve `slug`: the repository's own, the owning
/// organization's, and the instance's. See the module docs for why this takes three calls.
///
/// Each scope is best-effort. A diagnosis is a courtesy: a token that cannot list organization
/// or instance runners still gets its real output, plus a line saying what was not looked at.
pub(super) async fn candidate_runners(
    api: &Api,
    slug: &RepoSlug,
) -> (Vec<ActionRunner>, Vec<&'static str>) {
    // All bound up front: each is borrowed by a future the `join!` below holds across awaits.
    let (repos, orgs, admin) = (api.repo(), api.org(), api.admin());
    let (rq, oq, aq) = (
        query::GetRepoRunnersQuery::default(),
        query::GetOrgRunnersQuery::default(),
        query::GetAdminRunnersQuery::default(),
    );
    let (repo, org, admin) = futures::join!(
        repos.get_repo_runners(&slug.owner, &slug.name, &rq),
        orgs.get_org_runners(&slug.owner, &oq),
        admin.get_admin_runners(&aq),
    );
    let mut runners: Vec<ActionRunner> = Vec::new();
    let mut unseen = Vec::new();
    for (scope, got) in [("repository", repo), ("organization", org), ("instance", admin)] {
        match got {
            Ok(r) => {
                for runner in r.runners {
                    // The admin listing repeats every repository and organization runner.
                    if !runners.iter().any(|x| x.id == runner.id) {
                        runners.push(runner);
                    }
                }
            }
            Err(_) => unseen.push(scope),
        }
    }
    (runners, unseen)
}

/// Explain, in words, why each waiting job is waiting.
///
/// This is the command group's reason to exist. Gitea will not tell you that a job's
/// `runs-on:` label matches no runner — the job simply sits in `queued` with no error, no
/// warning, and a green API response. So: fetch the runners that could serve this repository and
/// compare label sets.
///
/// A runner can take a job only if it carries **every** label the job asks for, which is why the
/// check is a superset test rather than an intersection.
pub(crate) async fn diagnose_waiting(
    api: &Api,
    slug: &RepoSlug,
    jobs: &[ActionWorkflowJob],
) -> Vec<String> {
    let (runners, unseen) = candidate_runners(api, slug).await;
    let mut lines: Vec<String> = jobs
        .iter()
        .filter(|j| j.run_status().is_queued())
        .map(|j| explain_job(j, &runners))
        .collect();
    // Only worth saying when nothing matched: if a runner could take the job, what we could not
    // see does not change the answer.
    if !unseen.is_empty() && lines.iter().any(|l| l.contains("no runner matches")) {
        lines.push(format!(
            "(this token cannot list {} runners, so a matching runner registered there would not \
             have been seen)",
            unseen.join(" or ")
        ));
    }
    // Job names, labels and runner names are all text somebody else chose.
    lines.iter().map(|l| defang_line(l)).collect()
}

pub(super) fn explain_job(job: &ActionWorkflowJob, runners: &[ActionRunner]) -> String {
    let wanted = &job.labels;
    if wanted.is_empty() {
        return format!("job {} is {} and declares no runs-on labels", job.name, job.status);
    }
    let matching: Vec<&ActionRunner> = runners
        .iter()
        .filter(|r| !r.disabled)
        .filter(|r| wanted.iter().all(|l| r.labels.iter().any(|rl| &rl.name == l)))
        .collect();

    if matching.is_empty() {
        let offered: Vec<String> = runners
            .iter()
            .map(|r| format!("{} [{}]", r.name, runner_labels(r).join(",")))
            .collect();
        let have = if offered.is_empty() {
            "no runner is visible to this repository".to_owned()
        } else {
            format!("visible runners offer: {}", offered.join("; "))
        };
        return format!(
            "job {} requires runs-on {}, but no runner matches all labels. The job will wait indefinitely. {have}",
            job.name,
            labels(wanted),
        );
    }
    if matching.iter().all(|r| RunnerStatus::from(r.status.as_str()) == RunnerStatus::Offline) {
        return format!(
            "job {} wants runs-on {}, and the only runner(s) with those labels are offline: {}",
            job.name,
            labels(wanted),
            matching.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    format!(
        "job {} wants runs-on {} and {} could take it; it is queued behind other work",
        job.name,
        labels(wanted),
        matching.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", ")
    )
}
