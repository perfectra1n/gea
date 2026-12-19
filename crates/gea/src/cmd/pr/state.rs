//! `gea pr close`, `reopen`, `ready`, `comment` and `edit`.
//!
//! # `ready` is a title edit
//!
//! Gitea has no draft field and no `ready` endpoint — a pull request is a draft when its title
//! carries a work-in-progress prefix (`WIP:` by default). So `gea pr ready` reads the title, strips
//! the prefix, and PATCHes it back, and `--undo` puts it on. Both are one call and would be a
//! two-step guessing game by hand, which is exactly what a porcelain command is for.
//!
//! # `edit` builds its own body, and mutates rather than replaces
//!
//! Two reasons, and both are load-bearing:
//!
//! 1. [`gitea_model::EditPullRequestOption`] cannot express an absent field — the same defect
//!    documented at length in [`crate::cmd::repo::edit`]. Worse here than there, because its
//!    `labels: Vec<i64>` serialises to `[]`, and Gitea reads a present-but-empty label list as
//!    "remove every label".
//! 2. `--add-label`/`--remove-label` rather than `--label`, because the API replaces the whole set.
//!    An edit with replace-semantics silently discards labels somebody else added between your read
//!    and your write; the add/remove pair reads the current set first and sends the union.

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::LabelId;
use gitea_core::{Error, Result, http::Request, http::encode};
use gitea_model::{CreateIssueCommentOption, PullRequest};
use serde_json::{Map, Value};

use super::common;
use crate::args::{PrSelector, UserArg, resolve_users};
use crate::cmd::issue::meta::{self, DeadlineEdit, DependsEdit, ProjectsEdit};
use crate::cmd::issue::{attachment, comment, lock, shared, timeline};
use crate::cmd::support::follow_ups::{self, FollowUps};
use crate::cmd::support::resolve::IdFallback;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, BodyOpts, Compare, Emit, SetEdit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

// ------------------------------------------------------------------------------- close and reopen

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Close a pull request without merging.

Use -c/--comment to add a comment before closing.

  gea pr close
  gea pr close 42 -c 'superseded by #45'
  gea pr close 42 -d")]
pub struct CloseArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Leave this comment before closing
    #[arg(short = 'c', long, value_name = "TEXT")]
    pub comment: Option<String>,

    /// Delete the head branch as well
    #[arg(short = 'd', long)]
    pub delete_branch: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Reopen a closed pull request.

Merged pull requests cannot be reopened.

  gea pr reopen 42")]
pub struct ReopenArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,
}

pub async fn run_close(rt: &Runtime, globals: &GlobalOpts, args: &CloseArgs) -> Result<()> {
    let api = support::api(rt);
    let plan = Plan::resolve(
        &[Named(args.pr.as_ref())],
        async |named: &Named<'_>| {
            let found = common::find(rt, globals, &api, named.0).await?;
            if found.pr.merged {
                return Err(usage(format!(
                    "#{} is merged, so there is nothing to close",
                    found.pr.number
                )));
            }
            Ok(found)
        },
        |found| found.pr.id,
    )
    .await?;
    plan.run(async |found| {
        // The comment goes first, so a failure to close does not leave an explanation for
        // something that is still open — and so the explanation is never lost to a failed close.
        if let Some(text) = &args.comment {
            let body = CreateIssueCommentOption { body: text.clone() };
            api.issue()
                .create_comment(&found.slug.owner, &found.slug.name, found.index(), &body)
                .await?;
        }
        patch(rt, &found.slug, found.index(), serde_json::json!({ "state": "closed" })).await?;
        support::note(rt.term(), &format!("Closed #{}", found.pr.number));

        if args.delete_branch {
            delete_head_branch(rt, &api, &found.slug, &found.pr).await;
        }
        Ok(())
    })
    .await
}

pub async fn run_reopen(rt: &Runtime, globals: &GlobalOpts, args: &ReopenArgs) -> Result<()> {
    let api = support::api(rt);
    let plan = Plan::resolve(
        &[Named(args.pr.as_ref())],
        async |named: &Named<'_>| {
            let found = common::find(rt, globals, &api, named.0).await?;
            if found.pr.merged {
                return Err(usage(format!(
                    "#{} was merged, and a merged pull request cannot be reopened; open a new one",
                    found.pr.number
                )));
            }
            Ok(found)
        },
        |found| found.pr.id,
    )
    .await?;
    plan.run(async |found| {
        patch(rt, &found.slug, found.index(), serde_json::json!({ "state": "open" })).await?;
        support::note(rt.term(), &format!("Reopened #{}", found.pr.number));
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------- lock, unlock, timeline

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Lock the conversation on a pull request, so only collaborators can comment.

The reason is shown on the pull request: too-heated, off-topic, resolved, spam,
or your own words.

  gea pr lock 42 -r resolved")]
pub struct LockArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub reason: lock::ReasonArg,
}

#[derive(Debug, ClapArgs)]
pub struct UnlockArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show what happened on a pull request, oldest first: comments, reviews, pushes,
labels, state changes and references.

  gea pr timeline 42 --since 7d")]
pub struct TimelineArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub opts: timeline::TimelineOpts,
}

/// `pr lock` and `pr unlock`: the issue lock, on the pull request's issue.
pub async fn run_lock(
    rt: &Runtime,
    globals: &GlobalOpts,
    pr: Option<&PrSelector>,
    change: lock::Change<'_>,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, pr).await?;
    let issue = shared::get_issue(&api, &found.slug, found.pr.number).await?;
    let outcome = lock::apply(&api, &found.slug, issue, change).await?;
    let (done, state) = match change {
        lock::Change::Lock(_) => ("Locked", "locked"),
        lock::Change::Unlock => ("Unlocked", "unlocked"),
    };
    emit.one_text(&outcome, |_| outcome.line("pull request", done, state))
}

/// `pr timeline`: the issue timeline, on the pull request's number.
pub async fn run_timeline(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &TimelineArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    timeline::run(&api, &found.slug, found.pr.number, &args.opts, globals, emit).await
}

/// A pull request as the user named it, for a failure report: the selector they typed, or the
/// current branch's when they typed none.
struct Named<'a>(Option<&'a PrSelector>);

impl std::fmt::Display for Named<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(selector) => selector.fmt(f),
            None => f.write_str("the current branch's pull request"),
        }
    }
}

/// Delete the head branch on the server after closing. Best-effort and quiet.
///
/// An AGit pull request has no branch, and a fork's branch is not ours to delete — so both are
/// skipped with a note rather than producing a 403 that looks like a failure of the close.
async fn delete_head_branch(rt: &Runtime, api: &Api, slug: &RepoSlug, pr: &PullRequest) {
    if common::is_agit(pr) {
        support::note(rt.term(), "no head branch to delete: this pull request arrived over AGit");
        return;
    }
    let Some(head) = pr.head.as_ref() else { return };
    if !super::common::head_in_repo(slug, pr) {
        support::note(rt.term(), "the head branch is in another repository, so it was left alone");
        return;
    }
    match api.repo().delete_branch(&slug.owner, &slug.name, &head.r#ref).await {
        Ok(()) => support::note(rt.term(), &format!("deleted branch {}", head.r#ref)),
        Err(e) => support::note(rt.term(), &format!("could not delete branch {}: {e}", head.r#ref)),
    }
}

// ------------------------------------------------------------------------------------------ ready

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Mark a pull request as ready for review.

Removes the work-in-progress title prefix. --undo restores it.

  gea pr ready
  gea pr ready 42 --undo")]
pub struct ReadyArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Mark it as a draft again instead
    #[arg(long)]
    pub undo: bool,
}

pub async fn run_ready(rt: &Runtime, globals: &GlobalOpts, args: &ReadyArgs) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let title = if args.undo {
        common::add_wip(&found.pr.title)
    } else {
        common::strip_wip(&found.pr.title)
    };
    if title == found.pr.title {
        support::note(
            rt.term(),
            &format!(
                "#{} is already {}",
                found.pr.number,
                if args.undo { "a draft" } else { "ready for review" }
            ),
        );
        return Ok(());
    }
    patch(rt, &found.slug, found.index(), serde_json::json!({ "title": title })).await?;
    support::note(
        rt.term(),
        &format!(
            "#{} is now {}",
            found.pr.number,
            if args.undo { "a draft" } else { "ready for review" }
        ),
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------- comment

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Add a comment to a pull request, or edit or delete one.

Use -b for text, -F for a file (- for stdin), or -e to open an editor.
--edit-last and --delete-last act on your own newest comment; --edit and
--delete take a comment id.

  gea pr comment -b 'rebased onto main'
  gea pr comment 42 -F notes.md
  gea pr comment 42 -e
  gea pr comment 42 --edit-last -b 'rebased onto main, again'
  gea pr comment 42 --delete 1234 --yes")]
pub struct CommentArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub body: BodyOpts,

    #[command(flatten)]
    pub mode: comment::CommentMode,

    #[command(flatten)]
    pub attach: attachment::AttachArg,
}

pub async fn run_comment(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &CommentArgs,
    emit: &mut Emit,
) -> Result<()> {
    // Refused before the pull request is looked up: a deletion given text is a typo, not a
    // question for the server.
    args.mode.validate(&args.body, &args.attach)?;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let carried = follow_ups::carried(rt, globals, &found.slug);
    let on = comment::On {
        slug: &found.slug,
        index: found.pr.number,
        thread: comment::Thread::PullRequest,
        carried: carried.as_ref(),
    };
    comment::run(rt, &api, on, &args.mode, &args.body, &args.attach, emit).await
}

/// `pr attachment`: the issue attachment body, on the pull request the positional names.
pub async fn run_attachment(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &attachment::AttachmentCmd<super::AttachmentTarget>,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, Some(&args.target().pr)).await?;
    let carried = follow_ups::carried(rt, globals, &found.slug);
    let on = comment::On {
        slug: &found.slug,
        index: found.pr.number,
        thread: comment::Thread::PullRequest,
        carried: carried.as_ref(),
    };
    attachment::run(rt, &api, on, args.action(), emit, globals).await
}

// ------------------------------------------------------------------------------------------- edit

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Edit a pull request's title, body, base branch, labels, or assignees.

Use --add-label/--remove-label and --add-assignee/--remove-assignee to change sets.
Use --title for titles; -t is reserved for output templates.

  gea pr edit --title 'Teach the parser about tabs'
  gea pr edit 42 --add-label bug --remove-label needs-triage
  gea pr edit 42 -B main
  gea pr edit 42 -e")]
pub struct EditArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// New title. There is no `-t`: that is the global `--template`
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Retarget the pull request at this branch
    #[arg(short = 'B', long, value_name = "BRANCH")]
    pub base: Option<String>,

    /// Add a label by name. Repeatable
    #[arg(long, value_name = "NAME")]
    pub add_label: Vec<String>,
    /// Remove a label by name. Repeatable
    #[arg(long, value_name = "NAME")]
    pub remove_label: Vec<String>,

    /// Add an assignee. Repeatable; `@me` is you
    #[arg(long, value_name = "USER")]
    pub add_assignee: Vec<UserArg>,
    /// Remove an assignee. Repeatable; `@me` is you
    #[arg(long, value_name = "USER")]
    pub remove_assignee: Vec<UserArg>,

    /// Milestone, by title. An empty value clears it
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    #[command(flatten)]
    pub deadline: DeadlineEdit,

    #[command(flatten)]
    pub projects: ProjectsEdit,

    #[command(flatten)]
    pub depends: DependsEdit,
}

/// `pr edit`'s label and assignee changes, each checked for a value both added and removed.
///
/// Built by [`EditSets::check`] before the runtime exists, so the contradiction is refused with
/// no credential lookup and no request; [`run_edit`] takes it rather than checking again.
pub struct EditSets<'a> {
    labels: SetEdit<'a>,
    assignees: SetEdit<'a, UserArg>,
}

impl<'a> EditSets<'a> {
    /// Refuse `--add-X v --remove-X v`, for labels and for assignees.
    pub fn check(args: &'a EditArgs) -> Result<Self> {
        let labels = SetEdit::new(&args.add_label, &args.remove_label);
        let assignees = SetEdit::new(&args.add_assignee, &args.remove_assignee);
        labels.validate("label", Compare::IgnoreCase)?;
        assignees.validate("assignee", Compare::IgnoreCase)?;
        args.projects.sets()?;
        Ok(Self { labels, assignees })
    }
}

pub async fn run_edit(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &EditArgs,
    sets: EditSets<'_>,
    emit: &mut Emit,
) -> Result<()> {
    let EditSets { labels, assignees } = sets;
    let (updated, notes, steps) = edit(rt, globals, args, labels, assignees).await?;
    for line in &notes {
        support::note(rt.term(), line);
    }
    if emit.machine() {
        emit.json(&updated)?;
    } else {
        support::note(rt.term(), &format!("Updated #{}", updated.number));
        emit.line(&updated.html_url)?;
    }
    steps.finish()
}

/// `pr edit`'s work: resolve every flag, send the one `PATCH`, and answer the pull request as it
/// now is with the notes about the edit (a `--remove-label` naming a label that is not attached)
/// and the steps after the `PATCH` (boards and dependencies), each recorded so a failed one is
/// reported with what was done. The notes come back only once every lookup has succeeded and the
/// `PATCH` has too, so a refused edit prints no note about a change it never made.
async fn edit(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &EditArgs,
    labels: SetEdit<'_>,
    assignees: SetEdit<'_, UserArg>,
) -> Result<(PullRequest, Vec<String>, FollowUps)> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    // Every board and every other issue is found before anything is written.
    let this = found.pr.number;
    args.depends.validate(this)?;
    let (add_boards, remove_boards) = args.projects.find(&api, &found.slug).await?;
    let links = args.depends.links();
    meta::check_links(&api, &found.slug, &links).await?;

    // Seeded with the current body, so `-e` opens what is there rather than a blank buffer —
    // an editor that discards the existing description is a trap, not a convenience.
    let supplied = args.body.resolve(rt, &found.pr.body)?;
    let mut body = Map::new();
    if let Some(title) = args.title.clone().or(supplied.title) {
        body.insert("title".to_owned(), Value::String(title));
    }
    if let Some(text) = supplied.body {
        body.insert("body".to_owned(), Value::String(text));
    }
    if let Some(base) = &args.base {
        body.insert("base".to_owned(), Value::String(base.clone()));
    }
    // The milestone title, the label names and the `@me` assignees are three independent
    // read-only lookups made before the patch is sent, so they run at the same time.
    //
    // `join!` with a fixed unwrap order rather than `try_join!`: today a bad milestone title
    // always beats a bad label name because the milestone was looked up first, and
    // `try_join!` returns the first error to *occur* — so `-m nope -l nope` would report a
    // different problem depending on which response arrived first.
    //
    // The `--add-assignee @me --remove-assignee @me` pair is joined too: it was two identical
    // `GET /user` requests, one after the other, for one answer.
    let resolve_milestone = async {
        match &args.milestone {
            None => Ok(None),
            Some(title) if title.trim().is_empty() => Ok(Some(0)),
            Some(title) => {
                support::resolve::milestone_id(&api, &found.slug, title, IdFallback::Accept)
                    .await
                    .map(|id| Some(id.get()))
            }
        }
    };
    let resolve_labels = async {
        if labels.is_empty() {
            return Ok(None);
        }
        support::resolve::plan_label_change(&api, &found.slug, &found.pr.labels, labels)
            .await
            .map(|(change, notes)| Some((change.result, notes)))
    };
    let resolve_assignees = async {
        if assignees.is_empty() {
            return Ok::<_, Error>(None);
        }
        let (add, remove) = futures::join!(
            resolve_users(&api, assignees.add),
            resolve_users(&api, assignees.remove)
        );
        let (add, remove) = (add?, remove?);
        // Again once `@me` is a login, since `@me` and your own login are one assignee.
        let resolved = SetEdit::new(&add, &remove);
        resolved.validate("assignee", Compare::IgnoreCase)?;
        let names = resolved.apply(
            found.pr.assignees.iter().map(|u| u.login.clone()).collect(),
            Compare::IgnoreCase,
        );
        Ok(Some(names))
    };
    let resolved = futures::join!(resolve_milestone, resolve_labels, resolve_assignees);

    // Inserted in the order the serial version inserted them, so the patch body is
    // byte-identical.
    if let Some(id) = resolved.0? {
        body.insert("milestone".to_owned(), Value::from(id));
    }
    let mut notes = Vec::new();
    if let Some((ids, label_notes)) = resolved.1? {
        let ids: Vec<i64> = ids.into_iter().map(LabelId::get).collect();
        body.insert("labels".to_owned(), Value::from(ids));
        notes = label_notes;
    }
    if let Some(names) = resolved.2? {
        body.insert("assignees".to_owned(), Value::from(names));
    }
    // The same `due_date` / `unset_due_date` an issue edit sends: one serialisation.
    if let Some(Value::Object(due)) =
        args.deadline.change().map(|due| support::to_value(&due)).transpose()?
    {
        body.extend(due);
    }

    if body.is_empty() && args.projects.is_empty() && links.is_empty() {
        return Err(usage(
            "no changes specified; see `gea pr edit --help` for settings".to_owned(),
        ));
    }

    let index = found.index();
    let (mut updated, what) = if body.is_empty() {
        (found.pr, format!("pull request #{this} was found"))
    } else {
        let patched = patch(rt, &found.slug, index, Value::Object(body)).await?;
        (patched, format!("pull request #{this} was updated"))
    };
    let mut steps = FollowUps::new(what, follow_ups::carried(rt, globals, &found.slug));
    let extras = meta::EditExtras { add: &add_boards, remove: &remove_boards, links: &links };
    if !extras.is_empty() {
        // The card routes take the pull request's *issue* id, not `PullRequest.id`.
        match shared::get_issue(&api, &found.slug, this).await {
            Ok(issue) => {
                let at = meta::Steps { api: &api, slug: &found.slug, term: rt.term(), group: "pr" };
                meta::after_edit(&mut steps, at, &issue, extras).await?;
            }
            Err(e) => {
                steps.fail(format!("read pull request #{this} as an issue"), e)?;
                extras.skip(&mut steps, "pr", this);
            }
        }
        // A failed read shows the pull request as the `PATCH` answered, reported with the steps.
        match api.repo().get_pull_request(&found.slug.owner, &found.slug.name, index).await {
            Ok(read) => updated = read,
            Err(e) => steps.fail(format!("read pull request #{this} again to show it"), e)?,
        }
    }
    Ok((updated, notes, steps))
}

/// `PATCH /repos/{owner}/{repo}/pulls/{index}` with a body we built. See the module docs.
async fn patch(rt: &Runtime, slug: &RepoSlug, index: i64, body: Value) -> Result<PullRequest> {
    let path =
        format!("/repos/{}/{}/pulls/{}", encode::seg(&slug.owner), encode::seg(&slug.name), index);
    rt.trace(&format!("PATCH {path} {body}"));
    rt.client().json(Request::patch(path).json_body(&body)?).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `labels: []` on the wire means "remove every label", so a title-only edit that sent one
    /// would strip the labels. The generated model no longer sends it: a not-required
    /// request-body field is `Option<T>` with `skip_serializing_if`.
    ///
    /// Kept as a regression test — this is the shape of the bug, and it is invisible at the
    /// call site.
    #[test]
    fn a_title_only_pull_request_edit_touches_nothing_else() {
        let model = gitea_model::EditPullRequestOption {
            title: Some("new title".to_owned()),
            ..gitea_model::EditPullRequestOption::default()
        };
        let sent = serde_json::to_value(&model).expect("serialisable");
        assert_eq!(sent, serde_json::json!({"title": "new title"}));
    }

    /// Bug this prevents: `--add-label bug --remove-label bug` meaning "add" here and "remove"
    /// on `issue edit`. It is refused before any request, so nothing is read or changed.
    #[test]
    fn the_same_value_added_and_removed_is_refused_before_any_request() {
        use std::sync::Arc;

        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        for (argv, pair) in [
            (
                &["pr", "edit", "7", "--add-label", "bug", "--remove-label", "BUG"][..],
                "`--add-label bug` and `--remove-label BUG` cancel out",
            ),
            (
                &["pr", "edit", "7", "--add-assignee", "@me", "--remove-assignee", "@me"][..],
                "`--add-assignee @me` and `--remove-assignee @me` cancel out",
            ),
        ] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
            let err = testing::run_argv(argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{err}");
            assert!(err.to_string().contains(pair), "{err}");
            assert_eq!(fake.call_count(), 0, "{argv:?} sent {:?}", fake.calls());
        }
    }

    /// Bug this prevents: `pr edit --remove-label x` printing "label x is not attached" for an
    /// edit that was then refused (a milestone title no milestone has) or whose `PATCH` failed,
    /// so the user read a note about a change that never happened. The notes come back only with
    /// the updated pull request.
    #[test]
    fn label_notes_come_back_only_after_every_lookup_and_the_patch_succeed() {
        use std::sync::Arc;

        use clap::Parser;
        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;
        use crate::runtime::testing as seam;

        #[derive(Parser)]
        struct Line {
            #[command(flatten)]
            edit: EditArgs,
        }
        let pr = r#"{"number":7,"html_url":"https://forge.test/o/r/pulls/7","labels":[]}"#;
        let routes = |patch: Canned| {
            let fake = FakeTransport::new().fallback(Canned::json(404, r#"{"message":"no"}"#));
            let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/pulls/7", Canned::json(200, pr));
            let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/labels", |c| {
                testing::paged(c, r#"[{"id":2,"name":"dup"}]"#)
            });
            let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/milestones", |c| {
                testing::paged(c, r#"[{"id":5,"title":"1.0"}]"#)
            });
            Arc::new(testing::on(fake, "PATCH", "/api/v1/repos/o/r/pulls/7", patch))
        };
        let run = |argv: &[&str], fake: Arc<FakeTransport>| {
            seam::install(seam::Seam { transport: fake, git: testing::checkout });
            let globals = GlobalOpts::default();
            let line = Line::try_parse_from(argv).expect("parses");
            let (labels, assignees) = (
                SetEdit::new(&line.edit.add_label, &line.edit.remove_label),
                SetEdit::new(&line.edit.add_assignee, &line.edit.remove_assignee),
            );
            let tokio = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            let result = tokio.block_on(async {
                let rt = Runtime::new(&globals)?;
                edit(&rt, &globals, &line.edit, labels, assignees).await
            });
            seam::clear();
            result
        };

        let fake = routes(Canned::json(200, pr));
        let err = run(&["edit", "7", "--remove-label", "dup", "-m", "nope"], fake.clone())
            .expect_err("no milestone is called nope");
        assert!(err.to_string().contains("nope"), "{err}");
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/pulls/7").is_empty());

        let fake = routes(Canned::json(500, r#"{"message":"boom"}"#));
        run(&["edit", "7", "--remove-label", "dup", "-m", "1.0"], fake)
            .expect_err("the PATCH fails");

        let fake = routes(Canned::json(200, pr));
        let (updated, notes, _) =
            run(&["edit", "7", "--remove-label", "dup", "-m", "1.0"], fake).expect("edited");
        assert_eq!(updated.number.get(), 7);
        assert_eq!(notes, [r#"label "dup" is not attached; nothing to remove"#]);
    }

    /// `pr edit` sends the same due-date fields `issue edit` does.
    #[test]
    fn pr_edit_sends_the_same_due_date_fields() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        ));
        for (flag, want) in [
            (
                &["--deadline", "2026-12-31"][..],
                serde_json::json!({"due_date": "2026-12-31T23:59:59Z"}),
            ),
            (&["--remove-deadline"][..], serde_json::json!({"unset_due_date": true})),
        ] {
            let mut argv = vec!["pr", "edit", "7", "-R", "o/r"];
            argv.extend_from_slice(flag);
            testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
            let calls = testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/pulls/7");
            let sent: serde_json::Value =
                serde_json::from_str(&calls.last().expect("a patch").body_str()).unwrap();
            assert_eq!(sent, want);
        }
    }

    /// Bug this prevents: `pr edit <URL of another repository's pull request>` printing a retry
    /// with no `-R`, which, pasted in the checkout, edits the checkout's pull request 5. A
    /// repository other than the checkout's is named in the retry.
    #[test]
    fn a_retry_for_a_pull_request_named_by_url_names_its_repository() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let at = "/api/v1/repos/acme/other";
        let pr = r#"{"number":5,"title":"t","state":"open","html_url":"https://forge.test/acme/other/pulls/5"}"#;
        let issue = |n: i64| {
            Canned::json(200, format!(r#"{{"number":{n},"title":"t{n}","state":"open"}}"#))
        };
        let fake = testing::on(
            testing::transport(),
            "GET",
            &format!("{at}/pulls/5"),
            Canned::json(200, pr),
        );
        let fake = testing::on(fake, "GET", &format!("{at}/issues/9"), issue(9));
        let fake = testing::on(fake, "GET", &format!("{at}/issues/5"), issue(5));
        let fake = testing::on_fn(fake, "GET", &format!("{at}/issues/5/dependencies"), |c| {
            testing::paged(c, "[]")
        });
        let fake = testing::on_fn(fake, "GET", &format!("{at}/issues/5/blocks"), |c| {
            testing::paged(c, "[]")
        });
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            &format!("{at}/issues/5/blocks"),
            Canned::json(500, r#"{"message":"boom"}"#),
        ));
        let argv = ["pr", "edit", "https://forge.test/acme/other/pulls/5", "--add-blocks", "9"];
        let (result, _) = testing::run_captured(&argv, fake, testing::checkout);
        let e = result.unwrap_err();
        let gitea_core::ErrorKind::PartlyDone { retry, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(retry, &["gea pr edit 5 --add-blocks 9 --host forge.test -R acme/other"]);
    }

    /// `pr lock` and `pr timeline` use the issue routes, addressed by the pull request's
    /// number (not its database id), and `pr lock` sends the reason in Gitea's words.
    #[test]
    fn pr_lock_and_timeline_use_the_issue_routes_by_number() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"id":907,"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let issue = r#"{"id":107,"number":7,"title":"t","state":"open","pull_request":{},"html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/issues/7", Canned::json(200, issue));
        let fake = testing::on(fake, "PUT", "/api/v1/repos/o/r/issues/7/lock", testing::empty());
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/7/timeline",
            testing::one_page(
                r#"[{"id":1,"type":"lock","body":"Resolved","user":{"login":"me"}}]"#,
            ),
        ));
        let (result, out) = testing::run_captured(
            &["pr", "lock", "7", "-r", "resolved", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            testing::body(&fake, "PUT", "/api/v1/repos/o/r/issues/7/lock"),
            serde_json::json!({"lock_reason": "Resolved"})
        );
        assert_eq!(out, "Locked pull request #7 (t)\nhttps://forge.test/o/r/pulls/7\n");
        let (result, out) =
            testing::run_captured(&["pr", "timeline", "7", "-R", "o/r"], fake, testing::checkout);
        result.unwrap();
        assert!(out.contains("locked this as Resolved"), "{out}");
    }

    /// `ready` is a title edit, in both directions, and must be a no-op when nothing would change —
    /// a PATCH that rewrites the title to itself still bumps `updated_at` and emails watchers.
    #[test]
    fn ready_and_undo_are_title_edits_and_no_ops_when_nothing_changes() {
        assert_eq!(common::strip_wip("WIP: Add the thing"), "Add the thing");
        assert_eq!(common::strip_wip("Add the thing"), "Add the thing");
        assert_eq!(common::add_wip("Add the thing"), "WIP: Add the thing");
        assert_eq!(common::add_wip("WIP: Add the thing"), "WIP: Add the thing");
    }
}
