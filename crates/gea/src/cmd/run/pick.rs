//! The run a verb acts on when none was typed: one picked from the newest, on a terminal.
//!
//! `gea run view` with no RUN is "show me the run I just pushed", and making the user copy an id
//! out of `gea run list` first is friction a terminal can remove. Off a terminal (a script,
//! `--no-input`, `prompt = "disabled"`), nothing can be picked, and the refusal names the
//! positional and the command that lists runs.
//!
//! `run delete` never picks: choosing something to destroy from a menu is too easy to get wrong.

use crate::output::table::Cell;
use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::RunId;
use gitea_model::ActionWorkflowRun;

use super::render::{outcome, workflow_file};
use super::run_ref::RunRef;
use crate::args::ActionsOutcome;
use crate::cmd::support::interact::{self, Needed};
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::{self, usage};
use crate::output::table::{defang_line, defang_prose_line};
use crate::runtime::Runtime;

/// How many of the newest runs the picker offers.
const OFFERED: i32 = 10;

/// What the picker asks for, in the words its refusal uses: a RUN, and the command that lists
/// the runs of `slug` on this instance.
fn needed(slug: &RepoSlug) -> String {
    let list = gitea_core::error::render::command(
        "run list",
        crate::session::instance().as_deref(),
        Some(slug),
    );
    format!("a RUN (an id, a #number or a URL; `{list}` lists them)")
}

/// Which runs a verb can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pickable {
    /// Any run: `view`, `logs`, `jobs`, `rerun`, `download`.
    Any,
    /// Only runs that have not finished: `watch` and `cancel` have nothing to do with the rest.
    Unfinished,
}

/// The run a verb acts on: the one typed, else one picked from the newest [`OFFERED`].
pub(crate) async fn run_or_pick(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    given: Option<&RunRef>,
    pickable: Pickable,
) -> Result<RunRef> {
    if let Some(run) = given {
        return Ok(run.clone());
    }
    if !support::can_prompt(rt) {
        let why = interact::why_not_asked(Some((rt.config(), Some(rt.host().as_str()))));
        return Err(usage(format!("pass {}: gea cannot ask for one, as {why}", needed(slug))));
    }
    let q =
        query::GetWorkflowRunsQuery { page: Some(1), limit: Some(OFFERED), ..Default::default() };
    let runs = api.run().list(&slug.owner, &slug.name, &q).await?.workflow_runs;
    let choices = pick_choices(&runs, pickable);
    if choices.is_empty() {
        return Err(usage(match pickable {
            Pickable::Any => format!("no runs in {slug}"),
            Pickable::Unfinished => {
                format!("no unfinished runs among the newest {OFFERED} in {slug}; pass a RUN")
            }
        }));
    }
    // Each label is built from defanged parts (see `pick_choices`): drawn as it is.
    let labels: Vec<Cell> = choices.iter().map(|(_, label)| Cell::drawn(label.as_str())).collect();
    let needed = needed(slug);
    let chosen = interact::select(Needed::Flag(&needed), "Select a run", &labels)?;
    choices
        .get(chosen)
        .map(|(id, _)| RunRef::Bare(*id))
        .ok_or_else(|| usage("the picker answered with a run it did not offer"))
}

/// The runs on offer and how each is labelled:
/// `failure Fix the table · ci.yml · main (run 6442, 3 minutes ago)`.
pub(crate) fn pick_choices(runs: &[ActionWorkflowRun], pickable: Pickable) -> Vec<(RunId, String)> {
    runs.iter()
        .filter(|r| pickable == Pickable::Any || !r.run_status().is_finished())
        .map(|r| {
            let label = format!(
                "{} {} · {} · {} (run {}, {})",
                defang_line(outcome(&r.status, &r.conclusion)),
                defang_prose_line(&r.display_title),
                defang_line(workflow_file(&r.path)),
                defang_line(&r.head_branch),
                r.id,
                render::ago(r.started_at.as_ref(), Blank::Dash),
            );
            (r.id, label)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::cmd::support::testing;

    fn run(id: i64, status: &str, conclusion: &str) -> ActionWorkflowRun {
        ActionWorkflowRun {
            id: RunId::new(id),
            status: status.into(),
            conclusion: conclusion.into(),
            display_title: format!("title {id}"),
            path: "ci.yml@refs/heads/main".into(),
            head_branch: "main".into(),
            ..Default::default()
        }
    }

    /// `watch` and `cancel` have nothing to do with a finished run, so none is offered.
    #[test]
    fn pick_offers_only_unfinished_runs_for_watch() {
        let runs =
            [run(3, "in_progress", ""), run(2, "completed", "failure"), run(1, "queued", "")];
        let ids =
            |p| pick_choices(&runs, p).into_iter().map(|(id, _)| id.get()).collect::<Vec<_>>();
        assert_eq!(ids(Pickable::Unfinished), [3, 1]);
        assert_eq!(ids(Pickable::Any), [3, 2, 1]);
        let (_, label) = &pick_choices(&runs, Pickable::Any)[1];
        assert_eq!(label, "failure title 2 · ci.yml · main (run 2, -)");
    }

    /// A run title is the commit message someone else wrote: it reaches the picker defanged.
    #[test]
    fn a_label_cannot_carry_an_escape_sequence() {
        let mut hostile = run(1, "queued", "");
        hostile.display_title = "\x1b]0;owned\x07".into();
        let (_, label) = &pick_choices(&[hostile], Pickable::Any)[0];
        assert!(!label.contains('\x1b'), "{label:?}");
    }

    /// No terminal: a usage error naming the positional and `gea run list`, and no request.
    #[test]
    fn no_run_without_a_terminal_is_a_usage_error_naming_run_list() {
        let fake = Arc::new(testing::transport());
        for verb in ["view", "logs", "jobs", "watch", "rerun", "cancel", "download"] {
            let (result, out) = testing::run_captured(
                &["run", verb, "-R", "o/r"],
                Arc::clone(&fake),
                testing::checkout,
            );
            let err = result.expect_err(verb);
            assert_eq!(err.exit_code(), 2, "{verb}: {err}");
            assert!(err.to_string().contains("gea run list"), "{verb}: {err}");
            assert!(out.is_empty(), "{verb}: {out}");
        }
        assert_eq!(testing::requests(&fake), Vec::<String>::new());
    }
}
