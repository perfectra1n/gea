//! The `gea issue` verbs.
//!
//! Split from the argument definitions so that the clap surface can be read in one screen and
//! reviewed against `docs/porcelain-conventions.md` without scrolling past request assembly.
//!
//! Two behaviours here are load-bearing and easy to regress:
//!
//! * **`list` sends `type=issues`.** `GET /repos/{o}/{r}/issues` returns pull requests as well
//!   as issues, so without it `gea issue list` shows pull requests — and then
//!   `gea issue close` on one of them mangles a pull request.
//! * **`edit` adds and removes labels through the label endpoints, never through the issue
//!   body.** `PUT /issues/{i}/labels` replaces the whole set, so an edit that used it would
//!   silently discard a label somebody else added between the read and the write.

use futures::TryStreamExt;
use gitea_client::query::{
    IssueGetCommentsQuery, IssueListBlocksQuery, IssueListIssueDependenciesQuery,
    IssueListIssuesQuery,
};
use gitea_client::{Api, fields};
#[cfg(test)]
use gitea_core::error::ErrorKind;
use gitea_core::error::{Error, Result};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::{IssueIndex, LabelId, ProjectId};
use gitea_model::{Comment, Issue};

use crate::args::{IssueKind, OpenClosed, UserArg, resolve_users};
use crate::cmd::conversation;
use crate::cmd::support::render::Blank;
use crate::global::GlobalOpts;
use crate::output::table::Cell;
use crate::output::table::{defang_line, defang_prose_line};
use crate::output::{Table, Term};
use crate::runtime::Runtime;

use super::meta::{self, IssueRef};
use super::shared::{self, Change, Cx, Direction, IssuePatch, IssueVerb, Outcome};
use super::{
    Args, CloseArgs, Cmd, CommentArgs, CreateArgs, DeleteArgs, DependsArgs, DependsCmd, EditArgs,
    ListArgs, PinArgs, TargetArgs, TargetsArgs, ViewArgs,
};
use super::{attachment, comment, lock, timeline};
use crate::cmd::support::editor::BodySource;
use crate::cmd::support::emit::{Emit, FieldTable, Prepared};
use crate::cmd::support::follow_ups::FollowUps;
use crate::cmd::support::interact::Needed;
use crate::cmd::support::resolve::{IdFallback, Matching, Miss, pick};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Compare, SetEdit};

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // The field table depends on what the verb answers with, and `--json` discovery has to be
    // able to answer before anything is built. `comment` produces a Comment; everything that
    // produces output at all produces an Issue.
    let table = match &args.command {
        Cmd::Comment(_) => fields::FIELDS_COMMENT,
        Cmd::Timeline(_) => fields::FIELDS_TIMELINE_COMMENT,
        Cmd::Attachment(_) => fields::FIELDS_ATTACHMENT,
        Cmd::Create(_)
        | Cmd::List(_)
        | Cmd::View(_)
        | Cmd::Close(_)
        | Cmd::Reopen(_)
        | Cmd::Edit(_)
        | Cmd::Delete(_)
        | Cmd::Pin(_)
        | Cmd::Unpin(_)
        | Cmd::Lock(_)
        | Cmd::Unlock(_)
        | Cmd::Depends(_) => fields::FIELDS_ISSUE,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Model(table))? else {
        return Ok(());
    };
    if let Cmd::List(a) = &args.command {
        validate_list(a)?;
    }
    if let Cmd::Create(a) = &args.command {
        validate_create(a)?;
    }

    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let cx = &mut Cx::in_repo(&rt, globals, emit)?;
        match &args.command {
            Cmd::Create(a) => create(&rt, cx, a).await,
            Cmd::List(a) => list(cx, globals, a).await,
            Cmd::View(a) => view(cx, a).await,
            Cmd::Close(a) => close(cx, a).await,
            Cmd::Reopen(a) => reopen(cx, a).await,
            Cmd::Comment(a) => comment(&rt, cx, a).await,
            Cmd::Edit(a) => edit(cx, a).await,
            Cmd::Delete(a) => delete(cx, a).await,
            Cmd::Pin(a) => pin(cx, a).await,
            Cmd::Unpin(a) => unpin(cx, a).await,
            Cmd::Lock(a) => {
                lock(cx, &a.targets, lock::Change::Lock(a.reason.reason.as_ref())).await
            }
            Cmd::Unlock(a) => lock(cx, a, lock::Change::Unlock).await,
            Cmd::Attachment(a) => {
                let slug = cx.repo()?.clone();
                let on = comment::On {
                    slug: &slug,
                    index: a.target().number,
                    thread: comment::Thread::Issue,
                    carried: &cx.carried,
                };
                attachment::run(&rt, &cx.api, on, a.action(), &mut cx.emit, globals).await
            }
            Cmd::Timeline(a) => {
                let slug = cx.repo()?.clone();
                timeline::run(&cx.api, &slug, a.target.number, &a.opts, globals, &mut cx.emit).await
            }
            Cmd::Depends(DependsCmd::List(a)) => depends_list(cx, a).await,
            Cmd::Depends(DependsCmd::Add(a)) => depends_write(cx, a, Change::Add).await,
            Cmd::Depends(DependsCmd::Remove(a)) => depends_write(cx, a, Change::Remove).await,
        }
    })
}

// -------------------------------------------------------------------------------- create

/// `gea issue create --recover <draft>`, on this instance and repository and as this caller: the
/// draft holds the issue's text, and who files it is who ran the command.
fn recover(cx: &Cx, draft: &str) -> gitea_core::error::render::Command {
    let cmd = gitea_core::error::render::command_with(
        "issue create",
        &[],
        Some(cx.host()),
        cx.repo().ok(),
    );
    cx.carried.as_caller(cmd).flag_value("--recover", draft)
}

/// What `issue create` decided to send, and what it saves on failure.
///
/// Serialisable so that a create that fails after the user typed a long body can be recovered
/// with `--recover`. Losing a paragraph of prose to a 502 is the single most annoying failure
/// an issue tracker CLI has.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct Draft {
    title: String,
    body: String,
    /// The labels given with `-l`.
    #[serde(default)]
    labels: Vec<String>,
    /// An issue template's labels: a `-l` of the same exclusive scope replaces one, and one the
    /// server drops is not a failure of the create.
    #[serde(default)]
    template_labels: Vec<String>,
    /// Whether the labels came from a draft `--recover` read, not from `-l`.
    #[serde(skip)]
    recovered: bool,
    /// The draft's format: [`DRAFT_FORMAT`] for one this gea writes, `0` for one an older gea
    /// wrote, which kept a template's labels among `-l`'s.
    #[serde(default)]
    format: u32,
    #[serde(default)]
    assignees: Vec<UserArg>,
    #[serde(default)]
    milestone: Option<String>,
    /// The due date to set once the issue exists. A draft an older gea saved holds an instant,
    /// read back as its day.
    #[serde(default)]
    deadline: Option<crate::args::DueDay>,
    #[serde(default)]
    issue_ref: Option<IssueRef>,
    /// The project boards to put it on, by id: a title may be renamed, or taken by another
    /// board, before the draft is recovered.
    #[serde(default)]
    boards: Vec<ProjectId>,
    /// The dependencies to record once it exists.
    #[serde(default)]
    blocked_by: Vec<IssueIndex>,
    #[serde(default)]
    blocks: Vec<IssueIndex>,
    /// The files to attach once it exists, by absolute path, so `--recover` finds them from
    /// wherever it is run.
    #[serde(default)]
    attachments: Vec<std::path::PathBuf>,
}

/// The format of a draft this gea writes: since 1, a template's labels are kept apart.
const DRAFT_FORMAT: u32 = 1;

impl Draft {
    /// The draft `--recover` names, read before anything else so its boards and dependencies
    /// are checked as the flags' are.
    fn read(path: &std::path::Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| support::usage(format!("--recover {}: {e}", path.display())))?;
        serde_json::from_str(&text).map_err(|e| {
            support::usage(format!("--recover {}: not a draft gea wrote ({e})", path.display()))
        })
    }
}

async fn create(rt: &Runtime, cx: &mut Cx, a: &CreateArgs) -> Result<()> {
    if a.web {
        return open_new_issue_page(cx, a);
    }
    let saved = a.recover.as_deref().map(Draft::read).transpose()?;
    // Found before anything is composed: a typo is refused before the editor opens, and before
    // the issue exists. The boards and dependencies are the flags', or else the recovered
    // draft's, of which one that has gone since is skipped with a warning instead.
    let boards = match &saved {
        Some(saved) if a.projects.projects.is_empty() => {
            meta::find_saved_boards(&cx.api, cx.repo()?, &saved.boards).await?
        }
        Some(_) | None => meta::find_boards(&cx.api, cx.repo()?, &a.projects.projects).await?,
    };
    let links = match &saved {
        Some(saved) if a.depends.blocked_by.is_empty() && a.depends.blocks.is_empty() => {
            let depends = meta::DependsArg {
                blocked_by: saved.blocked_by.clone(),
                blocks: saved.blocks.clone(),
            };
            depends.validate()?;
            meta::keep_existing_links(&cx.api, cx.repo()?, depends.links()).await?
        }
        Some(_) | None => {
            a.depends.validate()?;
            let links = a.depends.links();
            meta::check_links(&cx.api, cx.repo()?, &links).await?;
            links
        }
    };
    // The files, likewise: one of the draft's that is gone is skipped with a warning.
    let attach = match &saved {
        Some(saved) if a.attach.files.is_empty() => {
            attachment::AttachArg { files: still_there(&saved.attachments) }
        }
        Some(_) | None => attachment::AttachArg { files: a.attach.files.clone() },
    };
    attach.check()?;
    attach.check_instance(&cx.api).await?;
    // The ref too, before the editor opens: a typo is refused before any prose is typed.
    let issue_ref = match a.issue_ref.as_ref().or(saved.as_ref().and_then(|d| d.issue_ref.as_ref()))
    {
        Some(r) => Some(meta::resolve_ref(&cx.api, cx.repo()?, r).await?),
        None => None,
    };
    let mut draft = compose(cx, a, saved).await?;
    // Kept in the draft, so a create that fails saves them for `--recover` too.
    draft.boards = boards.iter().map(meta::Board::id).collect();
    (draft.blocked_by, draft.blocks) = meta::link_numbers(&links);
    draft.attachments =
        attach.files.iter().map(|f| std::path::absolute(f).unwrap_or_else(|_| f.clone())).collect();
    // A lookup that fails after the editor closed (a label, a milestone) saves the draft too.
    let created = match create_option(cx, &draft, issue_ref).await {
        Ok((body, given)) => cx
            .api
            .issue()
            .create_issue(cx.owner()?, cx.name()?, &body)
            .await
            .map(|issue| (issue, body, given)),
        Err(e) => Err(e),
    };
    let (issue, body, given) = match created {
        Ok(made) => made,
        // A dry run's withheld request is not a failure: there is no draft to rescue.
        Err(e) if gitea_core::dry_run::withheld(&e) => return Err(e),
        Err(e) => {
            // Never swallow the server's reason; add the draft path and re-raise.
            if let Some(path) = save_draft(&draft) {
                let shown = path.display().to_string();
                let retry = recover(cx, &shown);
                support::warn(&format!(
                    "the issue was not created; your draft is at {shown} — retry with `{retry}`"
                ));
            }
            return Err(e);
        }
    };
    // The issue exists: the steps after it each run, and any that failed are reported together,
    // with the commands that finish the job, after the issue itself is shown.
    let mut steps =
        FollowUps::new(format!("issue #{} was created", issue.number), cx.carried.clone());
    // What the create asked of the fields Gitea skips, with a success, for somebody who may not
    // write to the repository.
    let asked = shared::Asked {
        assignees: body
            .assignees
            .as_deref()
            .filter(|a| !a.is_empty())
            .map(|a| (a, "-a/--assignee")),
        milestone: body.milestone.map(|id| (id, "-m/--milestone")),
        // A new issue was in none.
        milestone_before: Some(0),
        // `-l`'s alone: a template's label the server drops is a warning below, not a failure.
        labels: Some((&given[..], "-l/--label")),
    };
    asked.check(&mut steps, &issue.assignees, issue.milestone.as_ref(), &issue.labels);
    let from_template: Vec<i64> =
        body.labels.iter().flatten().copied().filter(|id| !given.contains(id)).collect();
    if !from_template.is_empty()
        && from_template.iter().all(|id| issue.labels.iter().all(|l| l.id.get() != *id))
    {
        support::warn(
            "the server did not put the template's labels on the issue: that needs write access \
             to the repository",
        );
    }
    let mut issue = issue;
    if let Some(due) = draft.deadline {
        let n = issue.number;
        let retry = steps.gea(format_args!("issue edit {n} --deadline {due}"));
        match meta::set_due(&cx.api, cx.repo()?, n, meta::DueDate::Set(due)).await {
            Ok(stored) => {
                issue.due_date = stored;
                steps.record("set the due date".to_owned(), retry, Ok(()))?;
            }
            Err(e) => {
                steps.record("set the due date".to_owned(), retry, Err(e))?;
            }
        }
    }
    let at = meta::Steps { api: &cx.api, slug: cx.repo()?, term: &cx.term, group: "issue" };
    meta::after_create(&mut steps, at, &issue, meta::Extras { boards: &boards, links: &links })
        .await?;
    let host = attachment::Host::Issue(issue.number);
    attach.upload(&mut steps, rt, &cx.api, cx.repo()?, host, "issue").await?;
    emit_issue(cx, &issue, "Created")?;
    steps.finish()
}

/// The files of a recovered draft that are still there; one that is not is skipped with a
/// warning naming it, rather than refusing the recover.
fn still_there(files: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    files
        .iter()
        .filter(|f| {
            let there = f.exists();
            if !there {
                support::warn(&format!(
                    "the draft's attachment {} is gone; skipping it",
                    f.display()
                ));
            }
            there
        })
        .cloned()
        .collect()
}

/// `--web`: the new-issue page, prefilled with whatever title and body were given.
fn open_new_issue_page(cx: &mut Cx, a: &CreateArgs) -> Result<()> {
    let prefill: Vec<(&str, &str)> = [("title", a.title.as_deref()), ("body", a.body.as_deref())]
        .into_iter()
        .filter_map(|(k, v)| v.filter(|v| !v.is_empty()).map(|v| (k, v)))
        .collect();
    let url = cx.web.clone().repo(cx.repo()?)?.path("issues/new").query(&prefill);
    cx.interact.open(&url)
}

/// The draft the flags describe, layered in order: a recovered draft, then a template, then the
/// body and title flags, then the editor, then a prompt for a title still missing.
async fn compose(cx: &mut Cx, a: &CreateArgs, saved: Option<Draft>) -> Result<Draft> {
    // `--recover` first, so a template and explicit flags can still override the recovered
    // draft rather than being overridden by it.
    let mut draft = match saved {
        Some(saved) => recovered(a, saved),
        None => Draft {
            labels: a.label.clone(),
            format: DRAFT_FORMAT,
            assignees: a.assignee.clone(),
            milestone: a.milestone.clone(),
            deadline: a.deadline.deadline,
            issue_ref: a.issue_ref.clone(),
            ..Draft::default()
        },
    };

    if let Some(name) = &a.template {
        apply_template(&mut draft, pick_template(cx, name).await?);
    }

    if let Some(body) = (BodySource {
        text: a.body.as_deref(),
        file: a.body_file.as_deref(),
        names: support::editor::BODY,
    })
    .read(&mut crate::output::tty::stdin())?
    {
        draft.body = body;
    }
    if let Some(title) = &a.title {
        draft.title = title.clone();
    }

    if a.editor {
        // The first line is the title. Seeded with whatever we already have so that
        // `-t 'x' -e` opens an editor with `x` on line one rather than an empty buffer.
        let text = cx
            .interact
            .edit(&support::editor_seed(&draft.title, &draft.body), support::Ext::Markdown)?;
        let (title, body) = support::split_editor_text(&text).parts();
        draft.title = title;
        draft.body = body;
    }

    ensure_title(&mut draft)?;
    Ok(draft)
}

/// The draft a failed create saved, with any label, assignee, milestone, due date or ref flag
/// given now taking precedence over the saved one.
fn recovered(a: &CreateArgs, saved: Draft) -> Draft {
    Draft {
        labels: if a.label.is_empty() { saved.labels.clone() } else { a.label.clone() },
        recovered: a.label.is_empty(),
        assignees: if a.assignee.is_empty() { saved.assignees } else { a.assignee.clone() },
        milestone: a.milestone.clone().or(saved.milestone),
        deadline: a.deadline.deadline.or(saved.deadline),
        issue_ref: a.issue_ref.clone().or(saved.issue_ref),
        // The boards and dependencies are settled before composing; see `create`.
        ..saved
    }
}

/// Fill what the draft lacks from `template`, and add its labels to the draft's.
fn apply_template(draft: &mut Draft, template: gitea_model::IssueTemplate) {
    if draft.title.is_empty() {
        draft.title = template.title;
    }
    if draft.body.is_empty() {
        draft.body = template.content;
    }
    for label in template.labels {
        let named = |l: &String| crate::cmd::support::resolve::same_name_ci(l, &label);
        if !draft.labels.iter().any(named) && !draft.template_labels.iter().any(named) {
            draft.template_labels.push(label);
        }
    }
}

/// Refuse a draft with no title, asking for one first where a prompt is allowed.
fn ensure_title(draft: &mut Draft) -> Result<()> {
    if !draft.title.trim().is_empty() {
        return Ok(());
    }
    if !support::may_prompt() {
        return Err(support::usage(
            "an issue needs a title; pass --title, or -e/--editor to write one (the first line \
             is the title)",
        ));
    }
    draft.title = support::interact::ask(Needed::Flag("--title"), "Title", None)?;
    if draft.title.trim().is_empty() {
        return Err(support::usage("an issue needs a title"));
    }
    Ok(())
}

/// The request body for `draft`, its names resolved to ids.
///
/// Named labels and a named milestone are resolved before anything is written, so a typo is a
/// validation error naming the labels that do exist rather than a half-created issue.
/// The create's body, and the label ids `-l` gave (the template's are not judged by the answer).
async fn create_option(
    cx: &Cx,
    draft: &Draft,
    issue_ref: Option<String>,
) -> Result<(gitea_model::CreateIssueOption, Vec<i64>)> {
    // All three are read-only lookups that depend on nothing but the command line, so they run
    // at the same time. `join!` with a fixed unwrap order rather than `try_join!`, and that is a
    // correctness choice: today a bad label name always beats a bad milestone title because the
    // labels were looked up first, and `try_join!` returns the first error to *occur* — so
    // `-l nope -m nope` would report a different problem depending on which response the network
    // delivered first.
    // A draft an older gea wrote (no format) holds a template's labels among `-l`'s: taken
    // leniently, the first of each exclusive scope kept.
    let lenient = draft.recovered && draft.format < DRAFT_FORMAT;
    let resolve_labels = support::resolve::labels_to_write(
        &cx.api,
        cx.repo()?,
        (&draft.labels, &draft.template_labels),
        lenient,
    );
    let resolve_milestone = async {
        match &draft.milestone {
            Some(title) => {
                support::resolve::milestone_id(&cx.api, cx.repo()?, title, IdFallback::Refuse)
                    .await
                    .map(Some)
            }
            None => Ok(None),
        }
    };
    let resolve_assignees = resolve_users(&cx.api, &draft.assignees);
    let resolved = futures::join!(resolve_labels, resolve_milestone, resolve_assignees);
    let (given, template, notes) = resolved.0?;
    for note in &notes {
        support::note(&cx.term, note);
    }
    let milestone = resolved.1?;
    let assignees = resolved.2?;
    let given: Vec<i64> = given.into_iter().map(LabelId::get).collect();
    let labels = given.iter().copied().chain(template.into_iter().map(LabelId::get)).collect();

    let option = gitea_model::CreateIssueOption {
        title: draft.title.clone(),
        body: Some(draft.body.clone()),
        assignees: Some(assignees),
        labels: Some(labels),
        milestone: milestone.map(|m| m.get()),
        // Set once the issue exists, through the route that keeps it on its day: see
        // `meta::set_due`.
        due_date: None,
        r#ref: issue_ref,
        ..gitea_model::CreateIssueOption::default()
    };
    Ok((option, given))
}

/// Save a draft as a new private file in the temporary directory, returning where.
///
/// Best effort: a failure to save is reported by *not* mentioning a path, never by replacing
/// the server's error with a filesystem one.
fn save_draft(draft: &Draft) -> Option<std::path::PathBuf> {
    let json = serde_json::to_vec_pretty(draft).ok()?;
    let target = support::fs::Target::Fresh { prefix: "gea-issue-draft", ext: "json" };
    support::fs::write_private(target, &json).ok()
}

async fn pick_template(cx: &Cx, name: &str) -> Result<gitea_model::IssueTemplate> {
    let templates = cx.api.repo().get_issue_templates(cx.owner()?, cx.name()?).await?;
    // By the name the web UI shows, else by file name (`bug.md`).
    let by = |key: fn(&gitea_model::IssueTemplate) -> &str| {
        pick(&templates, name, key, Matching::IgnoreCase)
    };
    let hit = by(|t| t.name.as_str()).or_else(|miss| match miss {
        Miss::None { .. } => by(|t| t.file_name.as_str()),
        ambiguous @ Miss::Ambiguous { .. } => Err(ambiguous),
    });
    match hit {
        Ok(t) => Ok(t.clone()),
        Err(Miss::None { .. }) => {
            let mut names: Vec<&str> = templates.iter().map(|t| t.name.as_str()).collect();
            names.sort_unstable();
            Err(support::usage(format!(
                "{} has no issue template called {}; it has: {}",
                cx.repo()?,
                crate::output::table::defang_quoted(name),
                if names.is_empty() { "none".to_owned() } else { defang_line(&names.join(", ")) }
            )))
        }
        Err(Miss::Ambiguous { hits }) => Err(support::usage(format!(
            "{} has {} issue templates called {} ({}); pass the file name of one",
            cx.repo()?,
            hits.len(),
            crate::output::table::defang_quoted(name),
            hits.iter().map(|t| t.file_name.as_str()).collect::<Vec<_>>().join(", ")
        ))),
    }
}

// ---------------------------------------------------------------------------------- list

/// The refusals `list` can make from its flags alone, before the runtime.
fn validate_list(a: &ListArgs) -> Result<()> {
    if let (Some(since), Some(until)) = (a.since, a.until)
        && since.0 > until.0
    {
        return Err(support::usage("--since is after --until, so no issue could match both"));
    }
    if a.web {
        // The issues page takes its own query language, and these have no place in it. Refused
        // rather than dropped: a page that ignored `-l bug` would look like an answer.
        let carried_nowhere = [
            ("-a/--assignee", a.assignee.is_some()),
            ("--no-assignee", a.no_assignee),
            ("-A/--author", a.author.is_some()),
            ("--mention", a.mention.is_some()),
            ("-l/--label", !a.label.is_empty()),
            ("-m/--milestone", !a.milestone.is_empty()),
            ("--since", a.since.is_some()),
            ("--until", a.until.is_some()),
            ("--kind all", a.kind == IssueKind::All),
        ];
        support::refuse_uncarried("the issues page with -s, --kind and -S only", &carried_nowhere)?;
    }
    Ok(())
}

/// `create -w` opens the new-issue form with the title and body; anything else would be lost.
fn validate_create(a: &CreateArgs) -> Result<()> {
    if !a.web {
        return Ok(());
    }
    support::refuse_uncarried(
        "the new-issue form with --title and -b/--body only",
        &[
            ("-F/--body-file", a.body_file.is_some()),
            ("-e/--editor", a.editor),
            ("-a/--assignee", !a.assignee.is_empty()),
            ("-l/--label", !a.label.is_empty()),
            ("-m/--milestone", a.milestone.is_some()),
            ("-T", a.template.is_some()),
            ("--deadline", a.deadline.deadline.is_some()),
            ("--ref", a.issue_ref.is_some()),
            ("-p/--project", !a.projects.projects.is_empty()),
            ("--blocked-by", !a.depends.blocked_by.is_empty()),
            ("--blocks", !a.depends.blocks.is_empty()),
            ("--recover", a.recover.is_some()),
            ("--attachment", !a.attach.files.is_empty()),
        ],
    )
}

async fn list(cx: &mut Cx, globals: &GlobalOpts, a: &ListArgs) -> Result<()> {
    if a.web {
        let page = match a.kind {
            IssueKind::Pulls => "pulls",
            IssueKind::Issues | IssueKind::All => "issues",
        };
        let mut query = vec![("state", a.state.as_query())];
        if let Some(q) = &a.search {
            query.push(("q", q.as_str()));
        }
        let url = cx.web.clone().repo(cx.repo()?)?.segment(page)?.query(&query);
        return cx.interact.open(&url);
    }
    note_pulls(a.kind, &cx.term);

    let query = list_query(cx, a).await?;
    // `--paginate` with no explicit cap means "all of them"; otherwise 30, or `-L`/`--limit`,
    // starting `--page`'s worth in.
    let window = support::Window::new(a.limit, globals);

    // The typed stream, capped by the window. `ItemStream` follows the collection properly —
    // terminating on the `Link` header rather than on a short page — which matters because
    // Gitea silently clamps `limit` to `max_response_items`, so `-L 100` on an instance whose
    // page size is 50 would otherwise stop at 50 and exit 0. See `gitea_core::http::paginate`.
    let stream = cx.api.issue().list_issues(cx.owner()?, cx.name()?, &query);
    // `--no-assignee` has no server filter, so it filters while draining: `-L 5` is then five
    // unassigned issues, not five issues less the assigned ones.
    let issues: Vec<Issue> = if a.no_assignee {
        window.drain(stream.try_filter(|i| std::future::ready(i.assignees.is_empty()))).await?
    } else {
        window.drain(stream).await?
    };
    cx.trace(&format!("{} issue(s) after a cap of {}", issues.len(), window.cap()));

    if cx.emit.machine() {
        return cx.emit.json(&issues);
    }
    // The banner's one job is to admit what it withheld, and a capped `ItemStream` cannot say:
    // it stopped at `cap` and never reported how many were behind it. A filtered list has no
    // server count to ask for. Scoped so the borrow of `cx.api` ends before the table is written.
    let total = if a.no_assignee {
        None
    } else {
        let (owner, name) = (cx.owner()?, cx.name()?);
        let ops = cx.api.issue();
        support::total_if_truncated(issues.len(), window, |p| {
            ops.list_issues_page(owner, name, &query, p)
        })
        .await
    };
    let repo = cx.repo()?.clone();
    let (one, many) = a.kind.noun();
    if issues.is_empty() {
        let otherwise = format!("no {} {many} in {repo}", a.state.as_query());
        support::note(&cx.term, &window.empty_note(total, otherwise));
    }
    let n = total.unwrap_or(issues.len() as u64);
    let noun = format!("{} {} in {repo}", a.state.as_query(), if n == 1 { one } else { many });
    let term = *cx.emit.term();
    let kind = a.kind;
    // Still exit 0, with an empty table: emptiness is not an error.
    cx.emit.one(&issues, |table| {
        if issues.is_empty() {
            return;
        }
        issue_rows(table, &issues, &term, kind);
        table.banner(support::banner(issues.len(), total, &noun));
    })
}

/// A note on stderr when a list of `kind` may hold pull requests, which the issue verbs refuse.
pub(crate) fn note_pulls(kind: IssueKind, term: &Term) {
    if kind.includes_pulls() {
        support::note(
            term,
            "pull requests are included; `gea issue close` refuses them, use `gea pr close`",
        );
    }
}

/// The issue table `issue list` and `milestone issues` print, with a `KIND` column when the
/// list holds both kinds.
pub(crate) fn issue_rows(table: &mut Table, issues: &[Issue], term: &Term, kind: IssueKind) {
    let with_kind = kind == IssueKind::All;
    let mut headers = vec!["NUMBER"];
    if with_kind {
        headers.push("KIND");
    }
    headers.extend(["STATE", "TITLE", "LABELS", "UPDATED"]);
    table.headers(headers);
    for issue in issues {
        let mut row: Vec<Cell> = vec![Cell::name(format!("#{}", issue.number))];
        if with_kind {
            row.push(Cell::name(if issue.pull_request.is_some() { "pr" } else { "issue" }));
        }
        // The chips are drawn, each from a defanged name.
        let chips: Vec<String> =
            issue.labels.iter().map(|l| support::render::label_chip(term, l)).collect();
        row.extend([
            Cell::name(issue.state.to_string()),
            Cell::prose(issue.title.as_str()),
            Cell::drawn(chips.join(", ")),
            Cell::name(support::render::ago(issue.updated_at.as_ref(), Blank::EmDash)),
        ]);
        table.row(row);
    }
}

/// The `GET /issues` query `list`'s filters describe, with every `@me` resolved.
async fn list_query(cx: &Cx, a: &ListArgs) -> Result<IssueListIssuesQuery> {
    // `type=issues` by default: this endpoint answers with pull requests too, and a pull request
    // that arrives in `gea issue list` is one `gea issue close` away from real damage.
    let mut query = IssueListIssuesQuery::default().with_state(a.state.as_query());
    if let Some(kind) = a.kind.as_query() {
        query = query.with_type(kind);
    }
    // Gitea drops a name it does not find, which lists every issue as if it matched: each is
    // looked up first, and sent as the repository spells it.
    let labels = support::resolve::filter_names("-l/--label", &a.label)?;
    if !labels.is_empty() {
        let labels = support::resolve::listed_label_names(&cx.api, cx.repo()?, &labels).await?;
        query = query.with_labels(&labels.join(","));
    }
    let milestones = support::resolve::filter_names("-m/--milestone", &a.milestone)?;
    if !milestones.is_empty() {
        let found = support::resolve::listed_milestone_names(&cx.api, cx.repo()?, &milestones);
        query = query.with_milestones(&found.await?.join(","));
    }
    // Gitea filters both on the time an issue was last updated.
    if let Some(since) = a.since {
        query = query.with_since(since.0);
    }
    if let Some(until) = a.until {
        query = query.with_before(until.0);
    }
    if let Some(q) = &a.search {
        query = query.with_q(q);
    }
    // One `GET /user` however many of these say `@me`.
    let wanted = [a.assignee.clone(), a.author.clone(), a.mention.clone()];
    let given: Vec<UserArg> = wanted.iter().flatten().cloned().collect();
    let mut logins = resolve_users(&cx.api, &given).await?.into_iter();
    let [assignee, author, mention] = wanted.map(|user| user.and_then(|_| logins.next()));
    if let Some(login) = assignee {
        query = query.with_assigned_by(&login);
    }
    if let Some(login) = author {
        query = query.with_created_by(&login);
    }
    if let Some(login) = mention {
        query = query.with_mentioned_by(&login);
    }
    Ok(query)
}

// ---------------------------------------------------------------------------------- view

async fn view(cx: &mut Cx, a: &ViewArgs) -> Result<()> {
    // The comments are a second read of the same index, independent of the issue itself, so the
    // two overlap into one round trip's worth of waiting instead of two.
    //
    // Gated on all three flags, not just `-c`: `--web` returns below without rendering anything
    // and `--json` emits the issue alone, so fetching comments for either would buy a slowdown
    // for output nobody reads. That is the guard `gea pr view` was missing.
    let (issue, comments) = if a.comments && !a.web && !cx.emit.machine() {
        let both = futures::join!(
            shared::get_issue(&cx.api, cx.repo()?, a.target.number),
            all_comments(cx, a.target.number)
        );
        // Unwrapped in the order the two requests used to run in, rather than through
        // `try_join!`: an issue that 404s must still report the issue's error and not whichever
        // arm the network happened to fail first.
        (both.0?, both.1?)
    } else {
        (shared::get_issue(&cx.api, cx.repo()?, a.target.number).await?, Vec::new())
    };
    if a.web {
        return cx.interact.open(&support::WebUrl::from_server(&issue.html_url));
    }
    cx.emit.one_text(&issue, |term| view_text(term, &issue, a.comments.then_some(&comments[..])))
}

/// `issue view`'s human form, with the comments when `-c` asked for them.
fn view_text(term: &crate::output::Term, issue: &Issue, comments: Option<&[Comment]>) -> String {
    let mut text = String::new();
    text.push_str(&format!("{} #{}\n", defang_prose_line(&issue.title), issue.number));
    // Assembled as facts and joined, so a server that omits `created_at` yields
    // "open • opened by alice • 1 comment" rather than "opened —".
    let mut facts = Vec::from([issue.state.to_string()]);
    facts.push(match (&issue.user, issue.created_at.filter(|t| !t.is_unset())) {
        (Some(u), Some(t)) => format!(
            "opened by {} {}",
            defang_line(&u.login),
            support::render::ago(Some(&t), Blank::EmDash)
        ),
        (Some(u), None) => format!("opened by {}", defang_line(&u.login)),
        (None, Some(t)) => format!("opened {}", support::render::ago(Some(&t), Blank::EmDash)),
        (None, None) => "opened".to_owned(),
    });
    facts.push(format!("{} comment{}", issue.comments, if issue.comments == 1 { "" } else { "s" }));
    text.push_str(&format!("{}\n", facts.join(" • ")));
    if !issue.labels.is_empty() {
        let labels: Vec<String> =
            issue.labels.iter().map(|l| support::render::label_chip(term, l)).collect();
        text.push_str(&format!("Labels: {}\n", labels.join(", ")));
    }
    if let Some(m) = &issue.milestone {
        text.push_str(&format!("Milestone: {}\n", defang_prose_line(&m.title)));
    }
    if !issue.assignees.is_empty() {
        let who: Vec<String> = issue.assignees.iter().map(|u| defang_line(&u.login)).collect();
        text.push_str(&format!("Assignees: {}\n", who.join(", ")));
    }
    if let Some(due) = issue.due_date.filter(|t| !t.is_unset()) {
        text.push_str(&format!("Due: {}\n", support::render::due_date(Some(&due), Blank::EmDash)));
    }
    if issue.pin_order > 0 {
        text.push_str(&format!("Pinned at position {}\n", issue.pin_order));
    }
    text.push('\n');
    if issue.body.trim().is_empty() {
        text.push_str("No description provided.\n");
    } else {
        text.push_str(&support::render::markdown(term, &issue.body));
    }

    if let Some(comments) = comments {
        for c in comments {
            text.push_str(&format!(
                "\n─── {} commented {} (comment {})\n",
                c.user.as_ref().map_or_else(|| "someone".to_owned(), |u| defang_line(&u.login)),
                support::render::ago(c.created_at.as_ref(), Blank::EmDash),
                c.id
            ));
            text.push_str(&support::render::markdown(term, &c.body));
        }
        if comments.is_empty() {
            text.push_str("\nNo comments.\n");
        }
    }

    text.push_str(&format!("\n{}\n", defang_line(&issue.html_url)));
    text
}

async fn all_comments(cx: &Cx, index: IssueIndex) -> Result<Vec<Comment>> {
    let q = IssueGetCommentsQuery::default();
    // A single-page endpoint in the specification, so no walk to do.
    cx.api.issue().get_comments(cx.owner()?, cx.name()?, index.get(), &q).await
}

// ------------------------------------------------------------------- close, reopen, delete

async fn close(cx: &mut Cx, a: &CloseArgs) -> Result<()> {
    set_state(cx, &a.targets, OpenClosed::Closed, a.comment.as_deref()).await
}

async fn reopen(cx: &mut Cx, a: &TargetsArgs) -> Result<()> {
    set_state(cx, a, OpenClosed::Open, None).await
}

/// Close or reopen every issue in `targets`.
///
/// An issue already in `state` is left alone (its line says so, the close comment is not
/// posted) and counts as done: the user asked for a state, and it has that state.
async fn set_state(
    cx: &mut Cx,
    targets: &TargetsArgs,
    state: OpenClosed,
    comment_text: Option<&str>,
) -> Result<()> {
    let verb = match state {
        OpenClosed::Closed => IssueVerb::Close,
        OpenClosed::Open => IssueVerb::Reopen,
    };
    for_each_issue(cx, targets, verb, async |api, slug, issue| {
        if OpenClosed::try_from(&issue.state).ok() == Some(state) {
            return Ok(Outcome::already(issue));
        }
        // The comment goes first: closing and *then* failing to explain why is the worse order.
        if let Some(text) = comment_text {
            let body = gitea_model::CreateIssueCommentOption { body: text.to_owned() };
            api.issue().create_comment(&slug.owner, &slug.name, issue.number.get(), &body).await?;
        }
        let patch = IssuePatch { state: Some(state), ..IssuePatch::default() };
        shared::patch_issue(api, slug, issue.number, &patch).await.map(Outcome::changed)
    })
    .await
}

async fn lock(cx: &mut Cx, targets: &TargetsArgs, change: lock::Change<'_>) -> Result<()> {
    let verb = match change {
        lock::Change::Lock(_) => IssueVerb::Lock,
        lock::Change::Unlock => IssueVerb::Unlock,
    };
    for_each_issue(cx, targets, verb, async |api, slug, issue| {
        lock::apply(api, slug, issue, change).await
    })
    .await
}

/// Check every issue in `targets` for `verb`, then `act` on each and print what it answered.
async fn for_each_issue(
    cx: &mut Cx,
    targets: &TargetsArgs,
    verb: IssueVerb,
    mut act: impl AsyncFnMut(&Api, &RepoSlug, Issue) -> Result<Outcome>,
) -> Result<()> {
    let slug = cx.repo()?.clone();
    let api = &cx.api;
    let plan = Plan::resolve(
        &targets.numbers,
        async |n: &IssueIndex| shared::issue_target(api, &slug, *n, verb).await,
        |issue| issue.number,
    )
    .await?;
    let emit = &mut cx.emit;
    plan.run(async |issue| {
        let outcome = act(api, &slug, issue).await?;
        emit.one_text(&outcome, |_| outcome.line("issue", verb.done(), verb.state()))
    })
    .await
}

async fn delete(cx: &mut Cx, a: &DeleteArgs) -> Result<()> {
    let slug = cx.repo()?.clone();
    let api = &cx.api;
    let plan = Plan::resolve(
        &a.targets.numbers,
        async |n: &IssueIndex| shared::issue_target(api, &slug, *n, IssueVerb::Delete).await,
        |issue| issue.number,
    )
    .await?;
    plan.confirm(a.yes, |issue| {
        format!("Delete issue #{} ({}) from {slug}", issue.number, defang_prose_line(&issue.title))
    })?;
    let emit = &mut cx.emit;
    plan.run(async |issue| {
        api.issue().delete(&slug.owner, &slug.name, issue.number.get()).await?;
        emit.one_text(&issue, |_| {
            format!("Deleted issue #{} ({})\n", issue.number, defang_prose_line(&issue.title))
        })
    })
    .await
}

// -------------------------------------------------------------------------------- comment

async fn comment(rt: &Runtime, cx: &mut Cx, a: &CommentArgs) -> Result<()> {
    if a.web {
        // The page is where the comment is typed: a body, an edit, a deletion or a file given
        // here would be silently dropped.
        support::refuse_uncarried(
            "the issue's page",
            &[
                ("-b/--body", a.body.body.is_some()),
                ("-F/--body-file", a.body.body_file.is_some()),
                ("-e/--editor", a.body.editor),
                ("--edit", a.mode.edit.is_some()),
                ("--edit-last", a.mode.edit_last),
                ("--delete", a.mode.delete.is_some()),
                ("--delete-last", a.mode.delete_last),
                ("--attachment", !a.attach.files.is_empty()),
            ],
        )?;
        let issue = shared::get_issue(&cx.api, cx.repo()?, a.target.number).await?;
        return cx.interact.open(&support::WebUrl::from_server(&issue.html_url));
    }
    let slug = cx.repo()?.clone();
    let on = comment::On {
        slug: &slug,
        index: a.target.number,
        thread: comment::Thread::Issue,
        carried: &cx.carried,
    };
    comment::run(rt, &cx.api, on, &a.mode, &a.body, &a.attach, &mut cx.emit).await
}

// ----------------------------------------------------------------------------------- edit

async fn edit(cx: &mut Cx, a: &EditArgs) -> Result<()> {
    let (issue, notes, steps, changed) = apply_edit(cx, a).await?;
    for note in &notes {
        support::note(&cx.term, note);
    }
    // "Updated" only for something written: an edit whose every change was refused is shown as
    // found, with the report of what failed.
    emit_issue(cx, &issue, if changed { "Updated" } else { "Found" })?;
    steps.finish()
}

/// The edit `a` asks for, written, and the issue as it is now with the notes about the edit (a
/// `--remove-label` naming a label that is not attached) and the steps after its `PATCH` (boards
/// and dependencies), each recorded so a failed one is reported with what was done. The notes come
/// back only once the `PATCH` has gone through, so a failed edit never prints a note about a
/// change it did not make.
async fn apply_edit(cx: &mut Cx, a: &EditArgs) -> Result<(Issue, Vec<String>, FollowUps, bool)> {
    let assignees = validate_edit(a)?;
    // Every board is found before anything is written.
    let (add_boards, remove_boards) = a.projects.find(&cx.api, cx.repo()?).await?;
    let links = a.depends.links();
    meta::check_links(&cx.api, cx.repo()?, &links).await?;
    // The ref too, before an editor opens: a typo is refused before any text is edited.
    let issue_ref = match &a.issue_ref.set {
        Some(r) => Some(meta::resolve_ref(&cx.api, cx.repo()?, r).await?),
        None => a.issue_ref.change(),
    };

    // Read up front when a flag will need it, so a missing issue is reported before stdin or
    // an editor is consumed; the flags below then take the copy already read.
    let mut current = Current::of(a.target.number);
    let labels_given = !a.add_label.is_empty() || !a.remove_label.is_empty();
    let milestone_given = a.milestone.is_some() || a.remove_milestone;
    if a.editor || !assignees.is_empty() || labels_given || milestone_given {
        current.get(cx).await?;
    }

    // The milestone, the assignees and the labels are looked up before stdin or an editor is
    // read, as the boards and the ref are: a typo is refused before any text is typed. The
    // labels are settled now and written after the `PATCH`.
    let mut patch = IssuePatch::default();
    let (milestone, before_milestone) = edited_milestone(cx, a, &mut current).await?;
    patch.milestone = milestone;
    if !assignees.is_empty() {
        patch.assignees = Some(edited_assignees(cx, &assignees, &mut current).await?);
    }
    patch.r#ref = issue_ref;
    let (labels, notes) = plan_labels(cx, a, &mut current).await?;

    edit_text(cx, a, &mut current, &mut patch).await?;

    let n = a.target.number;
    let mut issue = if patch.is_empty() {
        shared::get_issue(&cx.api, cx.repo()?, n).await?
    } else {
        shared::patch_issue(&cx.api, cx.repo()?, n, &patch).await?
    };
    let what = match patch.is_empty() {
        true => format!("issue #{n} was found"),
        false => format!("issue #{n} was updated"),
    };
    let mut steps = FollowUps::new(what, cx.carried.clone());
    // The labels and the due date, each through its own route (the due date: see
    // `meta::set_due`), as steps after the `PATCH`: a failed one is reported with what was done,
    // and the rest still run.
    let side = shared::SideWrites {
        labels: labels.as_ref().map(|c| (c, &a.add_label[..], &a.remove_label[..])),
        due: a.deadline.change(),
        clear_milestone: false,
    };
    let (wrote, _) =
        shared::side_writes(&cx.api, cx.repo()?, n, "issue", &side, &mut steps).await?;
    let asked = shared::Asked {
        assignees: patch.assignees.as_deref().map(|sent| {
            (sent, assignee_flags(!a.add_assignee.is_empty(), !a.remove_assignee.is_empty()))
        }),
        milestone: patch.milestone.map(|id| (id, milestone_flag(id))),
        milestone_before: before_milestone,
        labels: None,
    };
    let ignored =
        asked.check(&mut steps, &issue.assignees, issue.milestone.as_ref(), &issue.labels);
    let extras = meta::EditExtras { add: &add_boards, remove: &remove_boards, links: &links };
    if !extras.is_empty() {
        let at = meta::Steps { api: &cx.api, slug: cx.repo()?, term: &cx.term, group: "issue" };
        meta::after_edit(&mut steps, at, &issue, extras).await?;
    }
    // A step that went through (a label, a due date, a board, a dependency) is an update too.
    if patch.is_empty() && steps.did_any() {
        steps.retitle(format!("issue #{n} was updated"));
    }
    if wrote || !extras.is_empty() {
        // None of these is in the patch's answer; the issue is read again to show them. A failed
        // read shows the issue as the `PATCH` answered, and is reported with the steps.
        match shared::get_issue(&cx.api, cx.repo()?, n).await {
            Ok(read) => issue = read,
            Err(e) => steps.fail(format!("read issue #{n} again to show it"), e)?,
        }
    }
    // What was applied: the patch but the fields the answer shows ignored, or a step.
    let changed = !patch.without(ignored).is_empty() || steps.did_any();
    if !changed {
        steps.retitle(format!("issue #{n} was found"));
    }
    Ok((issue, notes, steps, changed))
}

/// The assignee flags an edit was given, to name in [`shared::Asked`].
pub(crate) fn assignee_flags(add: bool, remove: bool) -> &'static str {
    match (add, remove) {
        (true, true) => "--add-assignee/--remove-assignee",
        (false, true) => "--remove-assignee",
        (true, false) | (false, false) => "--add-assignee",
    }
}

/// The milestone flag that sent milestone `id`, to name in [`shared::Asked`].
pub(crate) fn milestone_flag(id: i64) -> &'static str {
    if id == 0 { "--remove-milestone" } else { "-m/--milestone" }
}

/// The milestone an edit sends, if any (`0`: none), and the one the issue was in before it,
/// read when the milestone changes: an answer in a third one is somebody else's change.
async fn edited_milestone(
    cx: &Cx,
    a: &EditArgs,
    current: &mut Current,
) -> Result<(Option<i64>, Option<i64>)> {
    if a.milestone.is_none() && !a.remove_milestone {
        return Ok((None, None));
    }
    let before = current.get(cx).await?.milestone.as_ref().map_or(0, |m| m.id.get());
    let sent = match &a.milestone {
        Some(title) => {
            support::resolve::milestone_id(&cx.api, cx.repo()?, title, IdFallback::Refuse)
                .await?
                .get()
        }
        // 0 is Gitea's "no milestone". It is only ever sent when asked for, which is the whole
        // reason this body is a sparse patch; and not to an issue in none already.
        None if before == 0 => {
            support::note(
                &cx.term,
                &format!("#{} is in no milestone; there is none to clear", a.target.number),
            );
            return Ok((None, Some(before)));
        }
        None => 0,
    };
    Ok((Some(sent), Some(before)))
}

/// Refuse an `edit` that names nothing to change, or one value on both sides of a set, and
/// answer its assignee edit.
fn validate_edit(a: &EditArgs) -> Result<SetEdit<'_, UserArg>> {
    let labels = SetEdit::new(&a.add_label, &a.remove_label);
    let assignees = SetEdit::new(&a.add_assignee, &a.remove_assignee);
    labels.validate("label", Compare::IgnoreCase)?;
    assignees.validate("assignee", Compare::IgnoreCase)?;
    a.projects.sets()?;
    a.depends.validate(a.target.number)?;
    let nothing = a.title.is_none()
        && a.body.is_none()
        && a.body_file.is_none()
        && !a.editor
        && labels.is_empty()
        && assignees.is_empty()
        && a.milestone.is_none()
        && !a.remove_milestone
        && a.deadline.is_empty()
        && a.issue_ref.is_empty()
        && a.projects.is_empty()
        && a.depends.is_empty();
    if nothing {
        return Err(support::usage(
            "nothing to change; pass --title, -b/--body, -e/--editor, --add-label, \
             --remove-label, --add-assignee, --remove-assignee, -m/--milestone, \
             --remove-milestone, --deadline, --remove-deadline, --ref, --remove-ref, \
             --add-project, --remove-project, --add-blocked-by, --remove-blocked-by, \
             --add-blocks or --remove-blocks",
        ));
    }
    Ok(assignees)
}

/// The title and body `edit` sends: from the flags, then from the editor seeded with them.
async fn edit_text(
    cx: &mut Cx,
    a: &EditArgs,
    current: &mut Current,
    patch: &mut IssuePatch,
) -> Result<()> {
    if let Some(title) = &a.title {
        patch.title = Some(title.clone());
    }
    let flags = BodySource {
        text: a.body.as_deref(),
        file: a.body_file.as_deref(),
        names: support::editor::BODY,
    };
    if let Some(body) = flags.read(&mut crate::output::tty::stdin())? {
        patch.body = Some(body);
    }
    if a.editor {
        let issue = current.get(cx).await?;
        let seed = support::editor_seed(
            patch.title.as_deref().unwrap_or(&issue.title),
            patch.body.as_deref().unwrap_or(&issue.body),
        );
        let (title, body) =
            support::split_editor_text(&cx.interact.edit(&seed, support::Ext::Markdown)?)
                .edited()?;
        patch.title = Some(title);
        patch.body = Some(body);
    }
    Ok(())
}

/// The whole assignee set after `assignees` is applied to the issue's current one.
///
/// Assignees are a replace-only field on the API, so "add one" has to read first. This is the
/// one place `edit` is racy, and it is racy because the endpoint offers nothing better.
async fn edited_assignees(
    cx: &Cx,
    assignees: &SetEdit<'_, UserArg>,
    current: &mut Current,
) -> Result<Vec<String>> {
    let issue = current.get(cx).await?;
    let add = resolve_users(&cx.api, assignees.add).await?;
    let remove = resolve_users(&cx.api, assignees.remove).await?;
    // Again once `@me` is a login, since `@me` and your own login are one assignee.
    let resolved = SetEdit::new(&add, &remove);
    resolved.validate("assignee", Compare::IgnoreCase)?;
    let who = issue.assignees.iter().map(|u| u.login.clone()).collect();
    Ok(resolved.apply(who, Compare::IgnoreCase))
}

/// The `--add-label`/`--remove-label` edit, worked out against the labels the issue carries,
/// and the notes about it; `None` when no label flag was given. Written by
/// [`shared::side_writes`] through the label routes: `PUT /labels` would replace the set, which
/// is exactly the silent data loss `--add-label` exists to avoid. Every name is resolved here,
/// before the first write, so a typo in the second name changes nothing.
async fn plan_labels(
    cx: &Cx,
    a: &EditArgs,
    current: &mut Current,
) -> Result<(Option<support::resolve::LabelChange>, Vec<String>)> {
    let labels = SetEdit::new(&a.add_label, &a.remove_label);
    if labels.is_empty() {
        return Ok((None, Vec::new()));
    }
    let attached = current.get(cx).await?.labels.clone();
    let (change, notes) =
        support::resolve::plan_label_change(&cx.api, cx.repo()?, &attached, labels).await?;
    Ok((Some(change), notes))
}

/// The issue as the server has it now, read at most once and only when a flag needs it.
struct Current {
    number: IssueIndex,
    issue: Option<Issue>,
}

impl Current {
    fn of(number: IssueIndex) -> Self {
        Self { number, issue: None }
    }

    /// The issue, read on the first call and remembered for the rest.
    async fn get(&mut self, cx: &Cx) -> Result<&Issue> {
        let issue = match self.issue.take() {
            Some(issue) => issue,
            None => shared::get_issue(&cx.api, cx.repo()?, self.number).await?,
        };
        Ok(self.issue.insert(issue))
    }
}

// ------------------------------------------------------------------------------ pin, unpin

async fn pin(cx: &mut Cx, a: &PinArgs) -> Result<()> {
    conversation::check_position(a.position)?;
    let (issue, pinning) =
        conversation::pin(&cx.api, cx.repo()?, a.target.number, a.position).await?;
    if pinning == conversation::Pinning::AlreadyPinned {
        cx.trace(&format!("#{} was already pinned", issue.number));
    }
    emit_issue(cx, &issue, "Pinned")
}

async fn unpin(cx: &mut Cx, a: &TargetArgs) -> Result<()> {
    cx.api.issue().unpin_issue(cx.owner()?, cx.name()?, a.number.get()).await?;
    if cx.emit.machine() {
        // Unpinning answers with no body, so the document comes from a fresh read.
        let issue = shared::get_issue(&cx.api, cx.repo()?, a.number).await?;
        return cx.emit.json(&issue);
    }
    cx.emit.text(&format!("Unpinned issue #{}\n", a.number))
}

// ------------------------------------------------------------------------- dependencies

/// `issue depends add|remove`: one dependency, in the direction its flag names.
async fn depends_write(cx: &mut Cx, a: &DependsArgs, change: Change) -> Result<()> {
    let (other, direction) = match (a.blocked_by, a.blocks) {
        (Some(n), None) => (n, Direction::BlockedBy),
        (None, Some(n)) => (n, Direction::Blocks),
        // clap's ArgGroup makes both and neither unreachable; a panic here would be a crash on
        // a command line, so it is an error instead.
        _ => return Err(support::usage("pass exactly one of --blocked-by or --blocks")),
    };
    let this = a.target.number;
    if other == this {
        return Err(support::usage("an issue cannot depend on itself"));
    }
    let issue = shared::link(&cx.api, cx.repo()?, this, other, direction, change).await?;
    cx.emit.one_text(&issue, |_| {
        format!("{}\n", shared::link_sentence(this, other, direction, change))
    })
}

async fn depends_list(cx: &mut Cx, a: &TargetArgs) -> Result<()> {
    let index = &a.number.get().to_string();
    // `/dependencies` and `/blocks` are two independent collections, both keyed by an index that
    // is known before either starts, so they are walked at the same time rather than one after
    // the other.
    let walk_blockers = async {
        let q = IssueListIssueDependenciesQuery::default();
        let out: Vec<Issue> = cx
            .api
            .issue()
            .list_issue_dependencies(cx.owner()?, cx.name()?, index, &q)
            .try_collect()
            .await?;
        Ok::<_, Error>(out)
    };
    let walk_blocked = async {
        let q = IssueListBlocksQuery::default();
        let out: Vec<Issue> =
            cx.api.issue().list_blocks(cx.owner()?, cx.name()?, index, &q).try_collect().await?;
        Ok::<_, Error>(out)
    };
    // `join!` and a fixed unwrap order, not `try_join!`: on a repository where both walks fail
    // `try_join!` reports whichever request lost the race, so the message would change between
    // runs. This reports the blockers' error — the one the serial version always reported.
    let (blockers, blocked) = futures::join!(walk_blockers, walk_blocked);
    let blockers = blockers?;
    let blocked = blocked?;

    // One array, each item tagged with its direction, so `--jq` can split them. Two separate
    // documents would make `--json` on this command mean something different from `--json` on
    // every other list.
    let mut items: Vec<serde_json::Value> = Vec::new();
    for (direction, list) in [("blocked_by", &blockers), ("blocks", &blocked)] {
        for issue in list {
            let mut value = support::to_value(issue)?;
            if let Some(obj) = value.as_object_mut() {
                obj.insert("dependency".to_owned(), serde_json::Value::from(direction));
            }
            items.push(value);
        }
    }

    let none = blockers.is_empty() && blocked.is_empty();
    if none && !cx.emit.machine() {
        support::note(&cx.term, &format!("#{} has no dependencies", a.number));
    }
    cx.emit.value(serde_json::Value::Array(items), |table| {
        if none {
            return;
        }
        table.headers(["DIRECTION", "NUMBER", "STATE", "TITLE"]);
        push_dependencies(table, "blocked by", &blockers);
        push_dependencies(table, "blocks", &blocked);
        table.banner(format!("Dependencies of #{}", a.number));
    })
}

fn push_dependencies(table: &mut Table, direction: &str, issues: &[Issue]) {
    for issue in issues {
        table.row([
            Cell::name(direction),
            Cell::name(format!("#{}", issue.number)),
            Cell::name(issue.state.to_string()),
            Cell::prose(issue.title.as_str()),
        ]);
    }
}

// -------------------------------------------------------------------------------- output

/// One issue, rendered the way every mutating verb renders it: JSON when asked, otherwise the
/// line a human wants — what happened, and the URL to look at.
fn emit_issue(cx: &mut Cx, issue: &Issue, verb: &str) -> Result<()> {
    cx.emit.one_text(issue, |_| issue_line(issue, verb))
}

/// What a mutating verb prints for a person: what happened, and the URL to look at.
fn issue_line(issue: &Issue, verb: &str) -> String {
    format!(
        "{verb} issue #{} ({})\n{}\n",
        issue.number,
        defang_prose_line(&issue.title),
        defang_line(&issue.html_url)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::StateFilter;
    use crate::cmd::issue::TargetArgs;
    use crate::cmd::support::testing;
    use crate::output::Term;
    use crate::output::capture::Buffer;
    use gitea_core::http::transport::Canned;
    use gitea_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use gitea_core::types::RepoSlug;
    use std::sync::Arc;

    /// An `http::Method` without naming the type.
    ///
    /// `http` is not a direct dependency of `gea` — `gitea_core::http` re-exports what the
    /// binary needs and deliberately not `Method`, which appears only in `FakeTransport`'s test
    /// API. A macro sidesteps the missing name: the literal is parsed into whatever the
    /// parameter wants. A `fn` would have to declare a return type, and there is none to write.
    macro_rules! method {
        ($name:literal) => {
            $name.parse().expect("a valid HTTP method")
        };
    }

    fn slug() -> RepoSlug {
        RepoSlug::new("perf3ct", "gea")
    }

    fn cx(fake: Arc<FakeTransport>, buf: &Buffer, globals: &GlobalOpts, term: Term) -> Cx {
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .expect("a well-formed base URL");
        let api = gitea_client::Api::new(client);
        Cx::for_test(api, Some(slug()), term, globals, fields::FIELDS_ISSUE, buf)
    }

    fn text(buf: &Buffer) -> String {
        buf.text()
    }

    /// Issue #42, with its timestamps a fixed distance *behind now* rather than at a fixed
    /// date.
    ///
    /// `timeago` is relative, so a fixture with an absolute `created_at` would render
    /// "about 11 days ago" today and "about 12 days ago" tomorrow — every snapshot below would
    /// expire on its own. Two hours ago always renders as "about 2 hours ago".
    ///
    /// `r##` rather than `r#`: the body contains `"#`, which would close a single-hash raw
    /// string in the middle of the JSON.
    fn issue_42() -> String {
        let ago =
            |hours: i64| (jiff::Timestamp::now() - jiff::Span::new().hours(hours)).to_string();
        format!(
            r##"{{
        "id": 918273, "number": 42, "title": "It broke", "state": "open",
        "body": "# Steps\n\n- one\n- two\n",
        "html_url": "https://git.example.org/perf3ct/gea/issues/42",
        "created_at": "{}", "updated_at": "{}",
        "comments": 1, "pin_order": 0,
        "user": {{"login": "alice"}},
        "labels": [{{"id": 4, "name": "bug", "color": "e11d21"}}],
        "milestone": {{"id": 7, "title": "1.0"}},
        "assignees": [{{"login": "bob"}}]
    }}"##,
            ago(2),
            ago(1)
        )
    }

    /// Bug this prevents: an issue titled with a family emoji, or a Persian word, listed with
    /// its joiners escaped, because every cell was treated as a name. A title is prose, and
    /// keeps its joiners, on a terminal and in a pipe.
    #[test]
    fn a_title_keeps_its_joiners_in_the_list() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let persian = "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}";
        let issues: Vec<Issue> = [family, persian]
            .iter()
            .enumerate()
            .map(|(n, title)| Issue {
                number: IssueIndex::new(i64::try_from(n).unwrap() + 1),
                title: (*title).to_owned(),
                ..Issue::default()
            })
            .collect();
        for term in [Term::tty(80), Term::piped()] {
            let mut table = Table::new(&term);
            issue_rows(&mut table, &issues, &term, IssueKind::Issues);
            let out = table.render_to_string();
            assert!(out.contains(family) && out.contains(persian), "{out:?}");
        }
    }

    /// **Security.** Bug this prevents: an issue's title, body, names, labels or comments
    /// escaping into the terminal as the server sent them, so an issue could retitle the window,
    /// clear the screen or hide text. The body and comments keep their lines; so do the one-line
    /// reports of what a verb did.
    #[test]
    fn server_text_reaches_the_terminal_defanged() {
        let h = testing::HOSTILE;
        let who = || Some(gitea_model::User { login: format!("eve{h}"), ..Default::default() });
        let issue = Issue {
            number: IssueIndex::new(42),
            title: format!("title{h}"),
            body: format!("first line\nsecond{h}"),
            user: who(),
            labels: vec![gitea_model::Label { name: format!("bug{h}"), ..Default::default() }],
            assignees: vec![gitea_model::User { login: format!("bob{h}"), ..Default::default() }],
            milestone: Some(gitea_model::Milestone {
                title: format!("1.0{h}"),
                ..Default::default()
            }),
            html_url: format!("https://git.example.org/o/r/issues/42{h}"),
            ..Issue::default()
        };
        let comment = Comment { user: who(), body: format!("one\ntwo{h}"), ..Comment::default() };
        for term in [testing::plain_tty(), Term::piped()] {
            let out = view_text(&term, &issue, Some(std::slice::from_ref(&comment)));
            testing::assert_inert(&out);
            assert!(out.contains("first line\n") && out.contains("one\n"), "{out}");
        }
        testing::assert_inert(&issue_line(&issue, "Created"));
        let mut table = Table::new(&Term::piped());
        push_dependencies(&mut table, "blocks", std::slice::from_ref(&issue));
        testing::assert_inert(&table.render_to_string());
    }

    #[tokio::test]
    async fn view_uses_the_issue_index_not_the_database_id() {
        // Bug this prevents: sending `Issue.id` (918273) where `{index}` belongs. The request
        // would 404 at best and, on a large instance, address a different real issue.
        let fake = Arc::new(FakeTransport::new().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/gea/issues/42",
            Canned::json(200, issue_42()),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = ViewArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            comments: false,
            web: false,
        };
        view(&mut cx, &args).await.unwrap();

        assert_eq!(fake.calls()[0].path, "/api/v1/repos/perf3ct/gea/issues/42");
        assert!(
            !fake.calls()[0].path.contains("918273"),
            "the database id must not reach the path"
        );
        insta::assert_snapshot!("view_human", text(&buf));
    }

    #[tokio::test]
    async fn view_json_projects_the_requested_fields() {
        let fake = Arc::new(FakeTransport::new().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/gea/issues/42",
            Canned::json(200, issue_42()),
        ));
        let buf = Buffer::default();
        let globals =
            GlobalOpts { json: Some("number,title,state".to_owned()), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = ViewArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            comments: false,
            web: false,
        };
        view(&mut cx, &args).await.unwrap();
        insta::assert_snapshot!("view_json", text(&buf));
    }

    /// Bug this prevents: `--add-label` sending `PUT /labels` (replace) or putting labels in
    /// the issue patch, either of which discards a label somebody else added.
    #[tokio::test]
    async fn add_label_adds_and_never_replaces() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("POST"),
                    "/api/v1/repos/perf3ct/gea/issues/42/labels",
                    Canned::json(200, "[]"),
                )
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues/42",
                    Canned::json(200, issue_42()),
                )
                .on_fn(method!("GET"), "/api/v1/repos/perf3ct/gea/labels", |c| {
                    crate::cmd::support::testing::paged(c, r#"[{"id":7,"name":"ci"}]"#)
                }),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            title: None,
            body: None,
            body_file: None,
            editor: false,
            add_label: Vec::from(["ci".to_owned()]),
            remove_label: Vec::new(),
            add_assignee: Vec::new(),
            remove_assignee: Vec::new(),
            milestone: None,
            remove_milestone: false,
            deadline: Default::default(),
            issue_ref: Default::default(),
            projects: Default::default(),
            depends: Default::default(),
        };
        edit(&mut cx, &args).await.unwrap();

        let posts = fake.calls_to(&method!("POST"), "/api/v1/repos/perf3ct/gea/issues/42/labels");
        assert_eq!(posts.len(), 1, "one additive call");
        // By id: a name would let the server pick the repository label over the organization's.
        assert_eq!(posts[0].body_str(), r#"{"labels":[7]}"#);
        assert!(
            fake.calls().iter().all(|c| c.method.as_str() != "PUT"),
            "PUT /labels replaces the set and must never be used by an edit"
        );
        // And no PATCH at all, because nothing else changed: an empty patch is not sent.
        assert!(fake.calls().iter().all(|c| c.method.as_str() != "PATCH"), "{:?}", fake.calls());
    }

    /// Bug this prevents: `--remove-label` resolving the name against the repository's labels,
    /// which refused a name two labels share and could pick a label the issue does not carry.
    /// It takes off the attached label of that name, by its id, without listing any labels.
    #[tokio::test]
    async fn remove_label_takes_off_the_attached_label_by_its_id() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("DELETE"),
                    "/api/v1/repos/perf3ct/gea/issues/42/labels/4",
                    Canned::new(204),
                )
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues/42",
                    Canned::json(200, issue_42()),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            title: None,
            body: None,
            body_file: None,
            editor: false,
            add_label: Vec::new(),
            remove_label: Vec::from(["BUG".to_owned()]),
            add_assignee: Vec::new(),
            remove_assignee: Vec::new(),
            milestone: None,
            remove_milestone: false,
            deadline: Default::default(),
            issue_ref: Default::default(),
            projects: Default::default(),
            depends: Default::default(),
        };
        edit(&mut cx, &args).await.unwrap();

        let deletes =
            fake.calls_to(&method!("DELETE"), "/api/v1/repos/perf3ct/gea/issues/42/labels/4");
        assert_eq!(deletes.len(), 1, "{:?}", fake.calls());
        assert!(
            fake.calls().iter().all(|c| !c.path.ends_with("/gea/labels")),
            "no label listing: {:?}",
            fake.calls()
        );
    }

    /// Bug this prevents: closing an issue with the generated `EditIssueOption`, which also
    /// sends `body:""` (erasing the body) and `assignees:[]` (unassigning everybody).
    #[tokio::test]
    async fn close_sends_only_the_state() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues/42",
                    Canned::json(200, issue_42()),
                )
                .on(
                    method!("PATCH"),
                    "/api/v1/repos/perf3ct/gea/issues/42",
                    Canned::json(200, issue_42()),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = CloseArgs { targets: targets(&[42]), comment: None };
        close(&mut cx, &args).await.unwrap();
        let patch = testing::calls(&fake, "PATCH", "/api/v1/repos/perf3ct/gea/issues/42");
        assert_eq!(patch[0].body_str(), r#"{"state":"closed"}"#);
    }

    fn targets(ns: &[i64]) -> TargetsArgs {
        TargetsArgs { numbers: ns.iter().copied().map(IssueIndex::new).collect() }
    }

    /// Issues 1 to 3 of `o/r`, open, where `missing` is a 404 and `pull` is a pull request;
    /// each answers a PATCH with itself closed.
    fn several(missing: Option<i64>, pull: Option<i64>, closed: Option<i64>) -> Arc<FakeTransport> {
        let mut fake = testing::transport();
        for n in 1..=3 {
            let path = format!("/api/v1/repos/o/r/issues/{n}");
            let state = if Some(n) == closed { "closed" } else { "open" };
            let extra = if Some(n) == pull { r#","pull_request":{"merged":false}"# } else { "" };
            let read = if Some(n) == missing {
                Canned::json(
                    404,
                    r#"{"message":"issue does not exist","url":"https://git.example.org/api/swagger"}"#,
                )
            } else {
                Canned::json(
                    200,
                    format!(
                        r#"{{"number":{n},"title":"t{n}","state":"{state}","html_url":"https://forge.test/o/r/issues/{n}"{extra}}}"#
                    ),
                )
            };
            let closed = Canned::json(
                200,
                format!(
                    r#"{{"number":{n},"title":"t{n}","state":"closed","html_url":"https://forge.test/o/r/issues/{n}"}}"#
                ),
            );
            fake = testing::on(fake, "GET", &path, read);
            fake = testing::on(fake, "PATCH", &path, closed);
            fake = testing::on(fake, "DELETE", &path, testing::empty());
        }
        Arc::new(fake)
    }

    fn writes(fake: &FakeTransport) -> Vec<String> {
        testing::requests(fake).into_iter().filter(|r| !r.starts_with("GET")).collect()
    }

    /// Bug this prevents: closing #1 and then stopping at a typo in #2, leaving the user to
    /// work out what changed. Every number is read first; one bad one means no write at all.
    #[test]
    fn close_checks_every_issue_before_closing_any() {
        let fake = several(Some(2), None, None);
        let (result, out) = testing::run_captured(
            &["issue", "close", "1", "2", "3", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        let e = result.unwrap_err();
        // The one failure is a missing issue, so the batch exits as a missing issue does.
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(writes(&fake).is_empty(), "{:?}", testing::requests(&fake));
        assert_eq!(out, "");
    }

    /// Bug this prevents: `gea issue close 2` on a pull request closing the pull request.
    #[test]
    fn close_refuses_a_pull_request_before_any_write() {
        let fake = several(None, Some(2), None);
        let (result, _) = testing::run_captured(
            &["issue", "close", "2", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("gea pr close 2 --host forge.test -R o/r"), "{e}");
        assert!(writes(&fake).is_empty(), "{:?}", testing::requests(&fake));

        let (result, _) = testing::run_captured(
            &["issue", "close", "1", "2", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        // The refusal is the one failure, so the batch exits 2 as it does.
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(writes(&fake).is_empty(), "{:?}", testing::requests(&fake));
    }

    /// Closing a closed issue changes nothing, says so, and succeeds.
    #[test]
    fn closing_a_closed_issue_writes_nothing_and_succeeds() {
        let fake = several(None, None, Some(1));
        let (result, out) = testing::run_captured(
            &["issue", "close", "1", "-c", "why", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(writes(&fake).is_empty(), "not even the comment: {:?}", testing::requests(&fake));
        assert_eq!(out, "Issue #1 (t1) is already closed\nhttps://forge.test/o/r/issues/1\n");
    }

    /// With one target, today's output and exit code: a missing issue is exit 5 naming it.
    #[test]
    fn one_target_keeps_its_output_and_exit_code() {
        let fake = several(Some(3), None, None);
        let (result, _) = testing::run_captured(
            &["issue", "close", "3", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        let (result, out) =
            testing::run_captured(&["issue", "close", "1", "-R", "o/r"], fake, testing::checkout);
        result.unwrap();
        assert_eq!(out, "Closed issue #1 (t1)\nhttps://forge.test/o/r/issues/1\n");
    }

    /// Several targets under `--json` are one array; one target is the bare object.
    #[test]
    fn several_targets_print_one_json_array_and_one_the_bare_object() {
        let fake = several(None, None, None);
        let (result, out) = testing::run_captured(
            &["issue", "close", "1", "2", "-R", "o/r", "--json", "number,state"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            out,
            "[{\"number\":1,\"state\":\"closed\"},{\"number\":2,\"state\":\"closed\"}]\n"
        );
        let (result, out) = testing::run_captured(
            &["issue", "close", "3", "-R", "o/r", "--json", "number,state"],
            fake,
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(out, "{\"number\":3,\"state\":\"closed\"}\n");
    }

    /// Bug this prevents: `issue close 1 2 --json number --dry-run`, with #1 already closed,
    /// printing `[{"number":1}]`, as if #2 were not part of the operation. A dry run that withheld
    /// any target's write prints no array: the preview report is the answer.
    #[test]
    fn a_dry_run_that_withheld_some_writes_prints_no_partial_array() {
        let fake = several(None, None, Some(1));
        let (result, out) = testing::run_captured(
            &["issue", "close", "1", "2", "-R", "o/r", "--json", "number", "--dry-run"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(writes(&fake).is_empty(), "{:?}", testing::requests(&fake));
        assert!(!out.contains('['), "{out}");
    }

    /// Bug this prevents: a failed write of the array (here, `--output` naming a directory)
    /// replacing the `TargetsFailed` that names the target which failed. That is still the
    /// error, exit 1.
    #[test]
    fn failed_targets_outlive_a_failed_write_of_the_results() {
        let mut fake = testing::transport();
        for n in 1..=2 {
            let path = format!("/api/v1/repos/o/r/issues/{n}");
            let body = format!(r#"{{"number":{n},"title":"t{n}","state":"open"}}"#);
            fake = testing::on(fake, "GET", &path, Canned::json(200, body.clone()));
            let patch = if n == 2 {
                Canned::json(403, r#"{"message":"you may not"}"#)
            } else {
                Canned::json(200, body.replace("open", "closed"))
            };
            fake = testing::on(fake, "PATCH", &path, patch);
        }
        let dir = tempfile::tempdir().expect("a temporary directory");
        let output = dir.path().display().to_string();
        let (result, _) = testing::run_captured(
            &["issue", "close", "1", "2", "-R", "o/r", "--json", "number", "--output", &output],
            Arc::new(fake),
            testing::checkout,
        );
        let e = result.unwrap_err();
        assert!(matches!(e.kind(), gitea_core::error::ErrorKind::TargetsFailed { .. }), "{e:?}");
    }

    /// Issue 1, unlocked, and issue 2, locked, with the lock routes answering; issue 3 is a
    /// pull request.
    fn lockable() -> Arc<FakeTransport> {
        let mut fake = testing::transport();
        for (n, locked, pull) in
            [(1, false, ""), (2, true, ""), (3, false, r#","pull_request":{}"#)]
        {
            let path = format!("/api/v1/repos/o/r/issues/{n}");
            let body = format!(
                r#"{{"number":{n},"title":"t{n}","state":"open","is_locked":{locked},"html_url":"https://forge.test/o/r/issues/{n}"{pull}}}"#
            );
            fake = testing::on(fake, "GET", &path, Canned::json(200, body));
            fake = testing::on(fake, "PUT", &format!("{path}/lock"), testing::empty());
            fake = testing::on(fake, "DELETE", &format!("{path}/lock"), testing::empty());
        }
        Arc::new(fake)
    }

    /// Bug this prevents: `issue lock 4 5` with the lock of #4 made and the read after it
    /// failing, reporting #4 as failed, so a re-run said "already locked". A lock that went
    /// through is done; the failed read is a warning.
    #[test]
    fn a_failed_read_after_a_lock_does_not_fail_the_target() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let reads = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&reads);
        let path = "/api/v1/repos/o/r/issues/1";
        let fake = testing::on_fn(testing::transport(), "GET", path, move |_| {
            match seen.fetch_add(1, Ordering::SeqCst) {
                0 => Canned::json(
                    200,
                    r#"{"number":1,"title":"t1","state":"open","is_locked":false,"html_url":"https://forge.test/o/r/issues/1"}"#,
                ),
                _ => Canned::json(502, r#"{"message":"bad gateway"}"#),
            }
        });
        let fake = Arc::new(testing::on(fake, "PUT", &format!("{path}/lock"), testing::empty()));
        let (result, out) = testing::run_captured(
            &["issue", "lock", "1", "-R", "o/r", "--json", "number,is_locked"],
            fake,
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 2, "the read after the lock was tried");
        assert_eq!(out, "{\"number\":1,\"is_locked\":true}\n");
    }

    /// `-r too-heated` is sent the way Gitea's own UI writes it.
    #[test]
    fn lock_sends_the_gitea_reason_string() {
        let fake = lockable();
        let (result, out) = testing::run_captured(
            &["issue", "lock", "1", "-r", "too-heated", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            testing::body(&fake, "PUT", "/api/v1/repos/o/r/issues/1/lock"),
            serde_json::json!({"lock_reason": "Too heated"})
        );
        assert_eq!(out, "Locked issue #1 (t1)\nhttps://forge.test/o/r/issues/1\n");
    }

    /// Gitea stores the reason as free text, so one of your own is sent as typed.
    #[test]
    fn an_unknown_reason_is_passed_through() {
        let fake = lockable();
        let (result, _) = testing::run_captured(
            &["issue", "lock", "1", "-r", "Bikeshedding", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            testing::body(&fake, "PUT", "/api/v1/repos/o/r/issues/1/lock"),
            serde_json::json!({"lock_reason": "Bikeshedding"})
        );
    }

    /// Locking a locked issue sends nothing and succeeds; with another issue, only that one
    /// is locked.
    #[test]
    fn locking_a_locked_issue_writes_nothing() {
        let fake = lockable();
        let (result, _) = testing::run_captured(
            &["issue", "lock", "2", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(writes(&fake).is_empty(), "{:?}", testing::requests(&fake));
        let (result, _) = testing::run_captured(
            &["issue", "lock", "1", "2", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), ["PUT /api/v1/repos/o/r/issues/1/lock"]);
    }

    /// A reason given for a locked issue is not sent: Gitea would answer 204 and keep the old
    /// one, so the command says the reason was not changed instead of implying it was.
    #[test]
    fn a_new_reason_for_a_locked_issue_writes_nothing() {
        let fake = lockable();
        let (result, _) = testing::run_captured(
            &["issue", "lock", "2", "-r", "spam", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(writes(&fake).is_empty(), "{:?}", testing::requests(&fake));
    }

    /// An issue already in the asked-for state says so, rather than claiming the change.
    #[test]
    fn an_issue_already_locked_says_already_locked() {
        let (result, out) = testing::run_captured(
            &["issue", "lock", "2", "-R", "o/r"],
            lockable(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(out, "Issue #2 (t2) is already locked\nhttps://forge.test/o/r/issues/2\n");
    }

    /// A pull request is refused before anything is written, naming the `pr` spelling.
    #[test]
    fn unlock_refuses_a_pull_request() {
        let fake = lockable();
        let (result, _) = testing::run_captured(
            &["issue", "unlock", "2", "3", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2, "the refusal's exit code: {e}");
        let shown = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(shown.contains("gea pr unlock 3"), "{shown}");
        assert!(writes(&fake).is_empty(), "{:?}", testing::requests(&fake));
    }

    const ISSUES: &str = "/api/v1/repos/o/r/issues";

    /// A page of four: an assigned issue, an unassigned one, an assigned pull request, an
    /// unassigned pull request.
    fn mixed_page() -> Arc<FakeTransport> {
        let page = serde_json::json!([
            {"number": 1, "title": "a", "state": "open", "assignees": [{"login": "bob"}]},
            {"number": 2, "title": "b", "state": "open", "assignees": []},
            {"number": 3, "title": "c", "state": "open", "assignees": [{"login": "bob"}], "pull_request": {}},
            {"number": 4, "title": "d", "state": "open", "pull_request": {}},
        ]);
        Arc::new(testing::on(
            testing::transport(),
            "GET",
            ISSUES,
            testing::one_page(&page.to_string()),
        ))
    }

    /// `--kind all` leaves `type` out, so both kinds come back, and says which is which.
    #[test]
    fn kind_all_sends_no_type_and_adds_a_kind_column() {
        let fake = mixed_page();
        let (result, out) = testing::run_captured(
            &["issue", "list", "--kind", "all", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        let call = &testing::calls(&fake, "GET", ISSUES)[0];
        assert_eq!(call.query_param("type"), None, "{}", call.query);
        let kinds: Vec<&str> = out.lines().filter_map(|l| l.split('\t').nth(1)).collect();
        assert_eq!(kinds, ["issue", "issue", "pr", "pr"], "{out}");

        let (result, _) = testing::run_captured(
            &["issue", "list", "--kind", "pulls", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        let call = &testing::calls(&fake, "GET", ISSUES)[1];
        assert_eq!(call.query_param("type"), Some("pulls"));
    }

    /// Bug this prevents: `-L 2 --no-assignee` filtering after the cap, which shows one
    /// unassigned issue (or none) where two exist. The filter runs while draining.
    #[test]
    fn no_assignee_fills_the_limit_with_unassigned_issues() {
        let fake = mixed_page();
        let (result, out) = testing::run_captured(
            &[
                "issue",
                "list",
                "--kind",
                "all",
                "--no-assignee",
                "-L",
                "2",
                "-R",
                "o/r",
                "--json",
                "number",
            ],
            fake,
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(out, "[{\"number\":2},{\"number\":4}]\n");
    }

    /// Each filter reaches the query under the name Gitea reads.
    #[test]
    fn mention_since_until_and_two_milestones_reach_the_query() {
        let milestones = r#"[{"id": 1, "title": "1.0"}, {"id": 2, "title": "1.1"}]"#;
        let fake = Arc::into_inner(mixed_page()).expect("not shared yet");
        let path = "/api/v1/repos/o/r/milestones";
        let fake = Arc::new(testing::on(fake, "GET", path, testing::one_page(milestones)));
        let (result, _) = testing::run_captured(
            &[
                "issue",
                "list",
                "--mention",
                "carol",
                "--since",
                "2026-01-01T00:00:00Z",
                "--until",
                "2026-02-01T00:00:00Z",
                "-m",
                "1.0",
                "-m",
                "1.1",
                "-R",
                "o/r",
            ],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        let call = &testing::calls(&fake, "GET", ISSUES)[0];
        assert_eq!(call.query_param("mentioned_by"), Some("carol"));
        assert_eq!(call.query_param("since"), Some("2026-01-01T00%3A00%3A00Z"));
        assert_eq!(call.query_param("before"), Some("2026-02-01T00%3A00%3A00Z"));
        assert_eq!(call.query_param("milestones"), Some("1.0%2C1.1"));
        assert_eq!(call.query_param("type"), Some("issues"));
    }

    /// A window that cannot hold anything is refused before any request.
    #[test]
    fn until_before_since_is_a_usage_error() {
        let fake = mixed_page();
        let (result, _) = testing::run_captured(
            &[
                "issue",
                "list",
                "--since",
                "2026-02-01T00:00:00Z",
                "--until",
                "2026-01-01T00:00:00Z",
                "-R",
                "o/r",
            ],
            fake.clone(),
            testing::checkout,
        );
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(fake.calls().is_empty());
    }

    /// Bug this prevents: `--web -l bug` opening the unfiltered page as if it were the answer.
    #[test]
    fn web_refuses_a_filter_it_cannot_carry() {
        let fake = mixed_page();
        let (result, _) = testing::run_captured(
            &["issue", "list", "-w", "-l", "bug", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("-l/--label"), "{e}");
        let (result, out) = testing::run_captured(
            &["issue", "list", "-w", "--kind", "pulls", "-S", "crash", "-s", "closed", "-R", "o/r"],
            fake,
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(out, "https://forge.test/o/r/pulls?state=closed&q=crash\n");
    }

    /// Bug this prevents: `-w` with a flag the page cannot carry opening the browser and
    /// dropping the flag: a file never attached, a comment never deleted.
    #[test]
    fn web_refuses_an_attachment_and_a_comment_mode() {
        for (argv, flag) in [
            (
                &["issue", "create", "-w", "--title", "t", "--attachment", "x.log"][..],
                "--attachment",
            ),
            (&["issue", "comment", "4", "-w", "--delete-last", "--yes"][..], "--delete-last"),
            (&["issue", "comment", "4", "-w", "--attachment", "x.log"][..], "--attachment"),
            (&["issue", "comment", "4", "-w", "-b", "hi"][..], "-b/--body"),
        ] {
            let fake = Arc::new(testing::transport());
            let mut argv = argv.to_vec();
            argv.extend(["-R", "o/r"]);
            let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            assert!(e.to_string().contains(flag), "{argv:?}: {e}");
            assert!(fake.calls().is_empty(), "{argv:?}");
        }
    }

    /// `o/r` answering a create and a PATCH of issue 1 with issue 1.
    fn writable() -> Arc<FakeTransport> {
        let one = r#"{"number":1,"title":"t1","state":"open","html_url":"https://forge.test/o/r/issues/1"}"#;
        let fake = testing::on(testing::transport(), "POST", ISSUES, Canned::json(201, one));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/issues/1", Canned::json(200, one));
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(200, r#"{"name":"main"}"#),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/tags/main",
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#),
        );
        let fake = testing::on(
            fake,
            "POST",
            DEADLINE,
            Canned::json(201, r#"{"due_date":"2026-12-31T23:59:59Z"}"#),
        );
        Arc::new(testing::on(fake, "PATCH", "/api/v1/repos/o/r/issues/1", Canned::json(200, one)))
    }

    const DEADLINE: &str = "/api/v1/repos/o/r/issues/1/deadline";

    /// Bug this prevents: a due date sent in the create as 23:59:59 at UTC+13, which Gitea keeps
    /// as sent, so a server at UTC showed the issue overdue at 11:00 on its day. The date is set
    /// once the issue exists, through the deadline route, which moves it to the end of the day
    /// in the server's own zone. The ref goes as the branch it names.
    #[test]
    fn create_sends_deadline_and_ref() {
        let fake = writable();
        let (result, _) = testing::run_captured(
            &[
                "issue",
                "create",
                "--title",
                "t",
                "-b",
                "",
                "--deadline",
                "2026-12-31",
                "--ref",
                "main",
                "-R",
                "o/r",
            ],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        let sent = testing::body(&fake, "POST", ISSUES);
        assert!(sent.get("due_date").is_none(), "{sent}");
        assert_eq!(sent["ref"], "refs/heads/main", "the branch, as Gitea's selector stores it");
        let due = testing::body(&fake, "POST", DEADLINE);
        assert_eq!(due, serde_json::json!({"due_date": "2026-12-31T00:00:00Z"}));
    }

    /// Bug this prevents: `--ref nope` stored as typed, linking the issue to nothing, and
    /// `--ref main` stored bare, which Gitea's page links to nowhere. A ref is looked up as a
    /// branch and a tag before anything is written: neither, or both, is refused.
    #[test]
    fn a_ref_must_be_one_branch_or_tag() {
        let missing = || {
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#)
        };
        for (branch, tag, said) in [
            (missing(), missing(), "has no branch or tag \"v1\""),
            (
                Canned::json(200, r#"{"name":"v1"}"#),
                Canned::json(200, r#"{"name":"v1"}"#),
                "--ref refs/tags/v1",
            ),
        ] {
            let fake = Arc::try_unwrap(writable()).expect("one owner");
            let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/branches/v1", branch);
            let fake = Arc::new(testing::on(fake, "GET", "/api/v1/repos/o/r/tags/v1", tag));
            let argv = ["issue", "edit", "1", "--ref", "v1", "-R", "o/r"];
            let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains(said), "{said}: {e}");
            assert!(testing::requests(&fake).iter().all(|r| r.starts_with("GET")));
        }
        // A tag alone goes as one.
        let fake = Arc::try_unwrap(writable()).expect("one owner");
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/branches/v1", missing());
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/tags/v1",
            Canned::json(200, r#"{"name":"v1"}"#),
        ));
        let argv = ["issue", "edit", "1", "--ref", "v1", "-R", "o/r"];
        testing::run_captured(&argv, fake.clone(), testing::checkout).0.unwrap();
        let sent = testing::body(&fake, "PATCH", "/api/v1/repos/o/r/issues/1");
        assert_eq!(sent, serde_json::json!({"ref": "refs/tags/v1"}));
    }

    /// A ref that cannot be checked is sent as typed, with a warning, rather than refused: the
    /// token may not read the code (a 403), or the repository has its code switched off (no
    /// branch or tag at all). A commit id goes as it is, unchecked.
    #[test]
    fn a_ref_that_cannot_be_checked_or_a_commit_goes_as_typed() {
        let missing = || {
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#)
        };
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let denied = || Canned::json(403, r#"{"message":"no"}"#);
        let off = Canned::json(200, r#"{"full_name":"o/r","has_code":false}"#);
        for (name, branch, tag, repo) in [
            ("v1", denied(), denied(), None),
            ("v1", missing(), missing(), Some(off)),
            (sha, denied(), denied(), None),
        ] {
            let fake = Arc::try_unwrap(writable()).expect("one owner");
            let fake =
                testing::on(fake, "GET", &format!("/api/v1/repos/o/r/branches/{name}"), branch);
            let fake = testing::on(fake, "GET", &format!("/api/v1/repos/o/r/tags/{name}"), tag);
            let fake = match repo {
                Some(repo) => testing::on(fake, "GET", "/api/v1/repos/o/r", repo),
                None => fake,
            };
            let fake = Arc::new(fake);
            let argv = ["issue", "edit", "1", "--ref", name, "-R", "o/r"];
            testing::run_captured(&argv, fake.clone(), testing::checkout).0.unwrap();
            let sent = testing::body(&fake, "PATCH", "/api/v1/repos/o/r/issues/1");
            assert_eq!(sent, serde_json::json!({"ref": name}), "{name}");
        }
    }

    /// Bug this prevents: `--ref refs/pull/3/head` refused as no branch or tag, and `--ref
    /// abc1234`, an abbreviated commit Gitea links too, refused likewise. Another kind of ref goes
    /// as it is; abbreviated hex is looked up as a commit.
    #[test]
    fn another_kind_of_ref_or_a_short_commit_is_taken() {
        let missing = || {
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#)
        };
        for (name, commit, sent) in [
            ("refs/pull/3/head", None, Some("refs/pull/3/head")),
            ("abc1234", Some(Canned::json(200, r#"{"sha":"abc1234def"}"#)), Some("abc1234")),
            ("abc1234", Some(missing()), None),
        ] {
            let fake = Arc::try_unwrap(writable()).expect("one owner");
            let fake =
                testing::on(fake, "GET", &format!("/api/v1/repos/o/r/branches/{name}"), missing());
            let fake =
                testing::on(fake, "GET", &format!("/api/v1/repos/o/r/tags/{name}"), missing());
            let fake = match commit {
                Some(c) => {
                    testing::on(fake, "GET", &format!("/api/v1/repos/o/r/git/commits/{name}"), c)
                }
                None => fake,
            };
            let fake = Arc::new(fake);
            let argv = ["issue", "edit", "1", "--ref", name, "-R", "o/r"];
            let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
            match sent {
                Some(sent) => {
                    result.unwrap();
                    let body = testing::body(&fake, "PATCH", "/api/v1/repos/o/r/issues/1");
                    assert_eq!(body, serde_json::json!({"ref": sent}), "{name}");
                }
                None => {
                    let e = result.unwrap_err();
                    assert!(e.to_string().contains("no branch, tag or commit"), "{e}");
                }
            }
        }
    }

    /// Bug this prevents: `--ref` with a whole commit id that the repository does not have
    /// stored unchecked, linking the issue to nothing. It is looked up as a commit too.
    #[test]
    fn a_whole_commit_id_is_looked_up() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        for (commit, sent) in [
            (Canned::json(200, format!(r#"{{"sha":"{sha}"}}"#)), true),
            (
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#,
                ),
                false,
            ),
        ] {
            let missing = || {
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#,
                )
            };
            let fake = Arc::try_unwrap(writable()).expect("one owner");
            let fake =
                testing::on(fake, "GET", &format!("/api/v1/repos/o/r/branches/{sha}"), missing());
            let fake =
                testing::on(fake, "GET", &format!("/api/v1/repos/o/r/tags/{sha}"), missing());
            let fake = Arc::new(testing::on(
                fake,
                "GET",
                &format!("/api/v1/repos/o/r/git/commits/{sha}"),
                commit,
            ));
            let argv = ["issue", "edit", "1", "--ref", sha, "-R", "o/r"];
            let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
            if sent {
                result.unwrap();
                let body = testing::body(&fake, "PATCH", "/api/v1/repos/o/r/issues/1");
                assert_eq!(body, serde_json::json!({"ref": sha}));
            } else {
                let e = result.unwrap_err();
                assert!(e.to_string().contains("no branch, tag or commit"), "{e}");
            }
        }
    }

    /// Bug this prevents: a missing ref sent as typed, with a warning that code is switched off,
    /// on a server whose repository record leaves `has_code` out, which the typed model read as
    /// off. A missing field is code on: the ref is refused.
    #[test]
    fn a_repository_without_has_code_has_code() {
        let missing = || {
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#)
        };
        let fake = Arc::try_unwrap(writable()).expect("one owner");
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/branches/v9", missing());
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/tags/v9", missing());
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r",
            Canned::json(200, r#"{"full_name":"o/r"}"#),
        ));
        let argv = ["issue", "edit", "1", "--ref", "v9", "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        assert!(result.unwrap_err().to_string().contains("no branch or tag"));
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/issues/1").is_empty());
    }

    /// A whole-hex `--ref` that is no commit may still be a branch of that name: looked up as
    /// one before it is refused.
    #[test]
    fn a_whole_hex_ref_that_is_no_commit_may_be_a_branch() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let missing = || {
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#)
        };
        let fake = Arc::try_unwrap(writable()).expect("one owner");
        let fake =
            testing::on(fake, "GET", &format!("/api/v1/repos/o/r/git/commits/{sha}"), missing());
        let fake = testing::on(
            fake,
            "GET",
            &format!("/api/v1/repos/o/r/branches/{sha}"),
            Canned::json(200, format!(r#"{{"name":"{sha}"}}"#)),
        );
        let fake =
            Arc::new(testing::on(fake, "GET", &format!("/api/v1/repos/o/r/tags/{sha}"), missing()));
        let argv = ["issue", "edit", "1", "--ref", sha, "-R", "o/r"];
        testing::run_captured(&argv, fake.clone(), testing::checkout).0.unwrap();
        let body = testing::body(&fake, "PATCH", "/api/v1/repos/o/r/issues/1");
        assert_eq!(body, serde_json::json!({"ref": format!("refs/heads/{sha}")}));
    }

    /// `--remove-deadline` clears the date through the deadline route, and patches nothing.
    #[test]
    fn edit_remove_deadline_sends_unset_due_date_only() {
        let fake = writable();
        let (result, _) = testing::run_captured(
            &["issue", "edit", "1", "--remove-deadline", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(testing::body(&fake, "POST", DEADLINE), serde_json::json!({"due_date": null}));
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/issues/1").is_empty());
    }

    /// A deadline alone, or a ref alone, is something to change.
    #[test]
    fn edit_with_only_deadline_is_not_nothing_to_change() {
        let fake = writable();
        let (result, _) = testing::run_captured(
            &["issue", "edit", "1", "--deadline", "2026-12-31", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            testing::body(&fake, "POST", DEADLINE),
            serde_json::json!({"due_date": "2026-12-31T00:00:00Z"})
        );
        let (result, _) = testing::run_captured(
            &["issue", "edit", "1", "--remove-ref", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        let (result, _) =
            testing::run_captured(&["issue", "edit", "1", "-R", "o/r"], fake, testing::checkout);
        assert!(result.unwrap_err().to_string().contains("--remove-deadline"));
    }

    /// Bug this prevents: an edit whose `PATCH` failed after its labels and due date were
    /// written, so the failure said nothing of them; and a label refused ending the edit before
    /// its due date was set. The `PATCH` goes first, then each of the others is a step: a failed
    /// one is reported with what was done, and the rest still run.
    #[test]
    fn the_patch_goes_first_and_a_failed_step_does_not_stop_the_rest() {
        let labels = |fake: FakeTransport| {
            testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/labels",
                testing::one_page(r#"[{"id":3,"name":"bug"}]"#),
            )
        };
        // The `PATCH` refused: nothing else is written.
        let refused = labels(testing::on(
            testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/issues/1",
                Canned::json(200, r#"{"number":1,"title":"t1","state":"open"}"#),
            ),
            "PATCH",
            "/api/v1/repos/o/r/issues/1",
            Canned::json(500, r#"{"message":"boom"}"#),
        ));
        let refused = Arc::new(refused);
        let argv = [
            "issue",
            "edit",
            "1",
            "--title",
            "New",
            "--add-label",
            "bug",
            "--deadline",
            "2026-12-31",
            "-R",
            "o/r",
        ];
        let (result, _) = testing::run_captured(&argv, refused.clone(), testing::checkout);
        result.unwrap_err();
        let writes: Vec<_> =
            testing::requests(&refused).into_iter().filter(|r| r.starts_with("POST")).collect();
        assert!(writes.is_empty(), "written before a refused PATCH: {writes:?}");

        // A label refused: the due date is still set, and both are reported.
        let fake = labels(Arc::try_unwrap(writable()).expect("one owner"));
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/labels",
            Canned::json(403, r#"{"message":"no"}"#),
        ));
        let argv =
            ["issue", "edit", "1", "--add-label", "bug", "--deadline", "2026-12-31", "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, done, failed, retry } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(what, "issue #1 was updated");
        assert_eq!(done, &["set the due date"]);
        assert_eq!(failed[0].0, "add the labels");
        assert!(retry.iter().any(|r| r.to_string().contains("--add-label bug")), "{retry:?}");
    }

    /// Bug this prevents: an edit whose label was refused but whose dependency was recorded
    /// headed "issue #1 was found": the heading follows any step that went through.
    #[test]
    fn a_dependency_recorded_beside_a_refused_label_says_updated() {
        let issue = |n: i64| {
            Canned::json(
                200,
                format!(r#"{{"number":{n},"title":"t{n}","state":"open","labels":[]}}"#),
            )
        };
        let fake = testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/issues/9", issue(9));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/issues/1", issue(1));
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/labels", |c| {
            testing::paged(c, r#"[{"id":2,"name":"bug"}]"#)
        });
        let fake = testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/labels",
            Canned::json(403, r#"{"message":"no"}"#),
        );
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/issues/1/dependencies", |c| {
            testing::paged(c, "[]")
        });
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/issues/1/blocks", |c| {
            testing::paged(c, "[]")
        });
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/blocks",
            Canned::json(201, r#"{"number":9}"#),
        ));
        let argv = ["issue", "edit", "1", "--add-label", "bug", "--add-blocks", "9"];
        let (result, _) = testing::run_captured(&argv, fake, testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(what, "issue #1 was updated");
    }

    /// Bug this prevents: `--add-label bug --remove-label ci` whose `POST` went through and
    /// whose `DELETE` failed reported as one failed step, the issue shown as found and not read
    /// again, though `bug` was on it. The add and the removals are steps of their own.
    #[test]
    fn a_label_added_before_a_removal_failed_counts_as_written() {
        let one = r#"{"number":1,"title":"t1","state":"open","html_url":"https://forge.test/o/r/issues/1","labels":[{"id":4,"name":"ci"}]}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/issues/1",
            Canned::json(200, one),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/labels",
            testing::one_page(r#"[{"id":3,"name":"bug"},{"id":4,"name":"ci"}]"#),
        );
        let fake =
            testing::on(fake, "POST", "/api/v1/repos/o/r/issues/1/labels", Canned::json(200, "[]"));
        let fake = Arc::new(testing::on(
            fake,
            "DELETE",
            "/api/v1/repos/o/r/issues/1/labels/4",
            Canned::json(500, r#"{"message":"boom"}"#),
        ));
        let argv =
            ["issue", "edit", "1", "--add-label", "bug", "--remove-label", "ci", "-R", "o/r"];
        let (result, out) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, done, failed, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(what, "issue #1 was updated");
        assert_eq!(done, &["add the labels"]);
        assert_eq!(failed[0].0, r#"remove label "ci""#);
        assert!(out.contains("Updated issue #1"), "{out}");
    }

    /// Bug this prevents: `--remove-label a --remove-label b` whose first `DELETE` went through
    /// and second failed reported as nothing written. Each removal is a step of its own.
    #[test]
    fn a_removal_that_went_through_before_one_failed_counts_as_written() {
        let one = r#"{"number":1,"title":"t1","state":"open","html_url":"https://forge.test/o/r/issues/1","labels":[{"id":4,"name":"a"},{"id":5,"name":"b"}]}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/issues/1",
            Canned::json(200, one),
        );
        let fake =
            testing::on(fake, "DELETE", "/api/v1/repos/o/r/issues/1/labels/4", testing::empty());
        let fake = Arc::new(testing::on(
            fake,
            "DELETE",
            "/api/v1/repos/o/r/issues/1/labels/5",
            Canned::json(500, r#"{"message":"boom"}"#),
        ));
        let argv =
            ["issue", "edit", "1", "--remove-label", "a", "--remove-label", "b", "-R", "o/r"];
        let (result, out) = testing::run_captured(&argv, fake, testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, done, failed, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(what, "issue #1 was updated");
        assert_eq!(done, &[r#"remove label "a""#]);
        assert_eq!(failed[0].0, r#"remove label "b""#);
        assert!(out.contains("Updated issue #1"), "{out}");
    }

    /// Bug this prevents: `issue edit 1 --remove-milestone` on an issue in no milestone sending
    /// `{"milestone":0}` and saying "Updated". Nothing is sent; it is found, as it was.
    #[test]
    fn removing_a_milestone_from_an_issue_in_none_sends_nothing() {
        let fake = writable();
        let argv = ["issue", "edit", "1", "--remove-milestone", "-R", "o/r"];
        let (result, out) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/issues/1").is_empty());
        assert!(out.contains("Found issue #1"), "{out}");
    }

    /// Bug this prevents: "Updated issue #1" printed over an edit whose only change, a label,
    /// was refused. Nothing was written: the issue is shown as found, with the report.
    #[test]
    fn an_edit_whose_every_change_was_refused_is_not_updated() {
        let fake = Arc::try_unwrap(writable()).expect("one owner");
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/labels",
            testing::one_page(r#"[{"id":3,"name":"bug"}]"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/labels",
            Canned::json(403, r#"{"message":"no"}"#),
        ));
        let argv = ["issue", "edit", "1", "--add-label", "bug", "-R", "o/r"];
        let (result, out) = testing::run_captured(&argv, fake, testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(what, "issue #1 was found");
        assert!(!out.contains("Updated"), "{out}");
        assert!(out.contains("Found issue #1"), "{out}");
    }

    /// Bug this prevents: `issue create -T bug -l prio/high` refused, or sending both, when the
    /// template carries `prio/low` of the same exclusive scope: `-l` replaces the template's
    /// label. And a template's label the server drops for an author without write access failed
    /// the create: it is a warning, judged apart from `-l`.
    #[test]
    fn a_templates_label_gives_way_to_l_and_is_not_judged_by_the_answer() {
        let labels = r#"[{"id":1,"name":"prio/high","exclusive":true},
            {"id":2,"name":"prio/low","exclusive":true},{"id":3,"name":"bug"}]"#;
        let templates = r#"[{"name":"Bug","file_name":"bug.md","title":"","content":"x",
            "labels":["prio/low","bug"]}]"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/labels",
            testing::one_page(labels),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issue_templates",
            Canned::json(200, templates),
        );
        // The answer carries the `-l` label alone: the template's were dropped.
        let answer = r#"{"number":1,"title":"t1","state":"open","html_url":"https://forge.test/o/r/issues/1","labels":[{"id":1,"name":"prio/high"}]}"#;
        let fake = Arc::new(testing::on(fake, "POST", ISSUES, Canned::json(201, answer)));
        let argv = [
            "issue",
            "create",
            "--title",
            "t",
            "-b",
            "",
            "-T",
            "Bug",
            "-l",
            "prio/high",
            "-R",
            "o/r",
        ];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        let sent = testing::body(&fake, "POST", ISSUES);
        assert_eq!(sent["labels"], serde_json::json!([1, 3]), "prio/low gave way to prio/high");
    }

    /// Bug this prevents: `issue edit -e --ref nope` opening the editor, and the text edited
    /// there lost to the refusal of the ref afterwards. The ref is looked up first.
    #[test]
    fn an_edits_bad_ref_is_refused_before_the_editor_opens() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("opened");
        let missing = || {
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#)
        };
        let fake = Arc::try_unwrap(writable()).expect("one owner");
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/branches/nope", missing());
        let fake = Arc::new(testing::on(fake, "GET", "/api/v1/repos/o/r/tags/nope", missing()));
        crate::runtime::testing::configure("editor", &format!("touch {} &&", marker.display()));
        let argv = ["issue", "edit", "1", "-e", "--ref", "nope", "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake, testing::checkout);
        assert!(result.unwrap_err().to_string().contains("no branch or tag"));
        assert!(!marker.exists(), "the editor opened before the ref was checked");
    }

    /// Bug this prevents: `issue edit -e -m nope` (or `--add-label nope`) opening the editor,
    /// and the text edited there lost to the refusal of the name afterwards. Every name is looked
    /// up first.
    #[test]
    fn an_edits_bad_milestone_or_label_is_refused_before_the_editor_opens() {
        for flags in [&["-m", "nope"][..], &["--add-label", "nope"][..]] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("opened");
            let fake = Arc::try_unwrap(writable()).expect("one owner");
            let fake =
                testing::on(fake, "GET", "/api/v1/repos/o/r/milestones", testing::one_page("[]"));
            let fake = Arc::new(testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/labels",
                testing::one_page("[]"),
            ));
            crate::runtime::testing::configure("editor", &format!("touch {} &&", marker.display()));
            let mut argv = vec!["issue", "edit", "1", "-e", "-R", "o/r"];
            argv.extend_from_slice(flags);
            let (result, _) = testing::run_captured(&argv, fake, testing::checkout);
            assert!(result.is_err(), "{flags:?}");
            assert!(!marker.exists(), "{flags:?}: the editor opened before the name was checked");
        }
    }

    /// Bug this prevents: `issue create -e --ref nope` opening the editor, and the prose typed
    /// there lost to the refusal of the ref afterwards. The ref is looked up first.
    #[test]
    fn a_bad_ref_is_refused_before_the_editor_opens() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("opened");
        let missing = || {
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#)
        };
        let fake =
            testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/branches/nope", missing());
        let fake = Arc::new(testing::on(fake, "GET", "/api/v1/repos/o/r/tags/nope", missing()));
        crate::runtime::testing::configure("editor", &format!("touch {} &&", marker.display()));
        let argv = ["issue", "create", "-e", "--ref", "nope", "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake, testing::checkout);
        assert!(result.unwrap_err().to_string().contains("no branch or tag"));
        assert!(!marker.exists(), "the editor opened before the ref was checked");
    }

    /// Bug this prevents: an issue's author without write access told "Updated" when Gitea
    /// answered the edit with a success having skipped the assignees. The answer is compared
    /// with what was sent, and a field it does not carry fails the command, naming the flag; a
    /// milestone already none is not sent. With nothing else sent, nothing was applied: the
    /// issue is found, as it was, not updated.
    #[test]
    fn an_edit_whose_assignees_the_server_ignored_fails_naming_the_flag() {
        let fake = writable();
        let argv =
            ["issue", "edit", "1", "--add-assignee", "alice", "--remove-milestone", "-R", "o/r"];
        let (result, out) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, failed, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(what, "issue #1 was found");
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0].0, "apply --add-assignee");
        assert!(failed[0].1.reason.contains("needs write access to the repository"), "{failed:?}");
        assert!(out.contains("Found issue #1") && !out.contains("Updated"), "{out}");
        // With a title that went through, it was updated all the same.
        let argv = ["issue", "edit", "1", "--add-assignee", "alice", "--title", "new", "-R", "o/r"];
        let (result, out) = testing::run_captured(&argv, writable(), testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(what, "issue #1 was updated");
        assert!(out.contains("Updated issue #1"), "{out}");
    }

    /// Bug this prevents: `issue edit -m 1.0` answered with the issue in a third milestone, put
    /// there by somebody else at the same moment, said as "Updated" though nothing asked was
    /// applied. It is found, and the milestone is said as somebody else's change.
    #[test]
    fn an_edit_whose_milestone_somebody_else_changed_is_found_not_updated() {
        let issue = |id: u8, title: &str| {
            format!(
                r#"{{"number":1,"title":"t1","state":"open","html_url":"https://forge.test/o/r/issues/1","milestone":{{"id":{id},"title":"{title}"}}}}"#
            )
        };
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/issues/1",
            Canned::json(200, issue(4, "2.0")),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/milestones",
            testing::one_page(r#"[{"id":5,"title":"1.0","state":"open"}]"#),
        );
        let moved = issue(9, "3.0");
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/repos/o/r/issues/1",
            Canned::json(201, moved),
        ));
        let argv = ["issue", "edit", "1", "-m", "1.0", "-R", "o/r"];
        let (result, out) = testing::run_captured(&argv, fake, testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, failed, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(what, "issue #1 was found");
        assert!(out.contains("Found issue #1") && !out.contains("Updated"), "{out}");
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0].0, "change the milestone");
        assert!(failed[0].1.reason.contains(r#"now in milestone "3.0""#), "{failed:?}");
    }

    /// The same for a create: an author without write access gets the issue, without its
    /// labels, and the command fails naming `-l/--label` once the issue is shown.
    #[test]
    fn a_create_whose_labels_the_server_ignored_fails_naming_the_flag() {
        let fake = Arc::try_unwrap(writable()).expect("one owner");
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/labels",
            testing::one_page(r#"[{"id":3,"name":"bug"}]"#),
        ));
        let argv = ["issue", "create", "--title", "t", "-b", "", "-l", "bug", "-R", "o/r"];
        let (result, out) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, failed, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(what, "issue #1 was created");
        assert_eq!(failed[0].0, "apply -l/--label");
        assert!(out.contains("#1"), "{out}");
    }

    /// Bug this prevents: the `--recover` retry printed without the `--login` and `--sudo` the
    /// failed create ran with, so pasted it filed the issue as the default account.
    #[test]
    fn the_recover_retry_files_the_issue_as_the_caller() {
        let globals = GlobalOpts {
            login: Some("ops".into()),
            sudo: Some("bob".into()),
            ..GlobalOpts::default()
        };
        let buf = Buffer::default();
        let cx = cx(Arc::new(testing::transport()), &buf, &globals, Term::piped());
        assert_eq!(
            recover(&cx, "/tmp/d.json").to_string(),
            "gea issue create --host git.example.org -R perf3ct/gea --login ops --sudo bob --recover \
             /tmp/d.json"
        );
    }

    /// A draft saved before the deadline and ref existed still recovers.
    #[test]
    fn a_recovered_draft_without_deadline_still_parses() {
        let draft: Draft = serde_json::from_str(r#"{"title":"t","body":"b"}"#).unwrap();
        assert_eq!((draft.deadline, draft.issue_ref), (None, None));
    }

    /// Bug this prevents: `issue create --recover` after a failed create dropping the boards and
    /// dependencies the first attempt was given, so the recovered issue silently lacks them. The
    /// draft keeps them; the recovered create looks the boards up and records the dependencies.
    #[test]
    fn a_recovered_draft_keeps_its_boards_and_dependencies() {
        let saved = Draft {
            title: "t".into(),
            boards: vec![ProjectId::new(3)],
            blocked_by: vec![IssueIndex::new(7)],
            ..Draft::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("draft.json");
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let path = path.display().to_string();
        // The board is looked up by id before the issue exists; this server cannot list boards.
        // The board is looked up before the issue exists; this server has no boards to find.
        let fake = dependable();
        let argv = ["issue", "create", "--recover", &path, "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        assert!(result.is_err());
        let requests = testing::requests(&fake);
        assert!(requests.iter().any(|r| r.contains("/projects")), "{requests:?}");
        assert!(writes(&fake).is_empty(), "{requests:?}");

        // Without the board, the dependency is recorded once the issue exists.
        let saved = Draft { boards: Vec::new(), ..saved };
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let fake = dependable();
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        assert_eq!(
            writes(&fake),
            [format!("POST {ISSUES}"), "POST /api/v1/repos/o/r/issues/1/dependencies".to_owned()]
        );

        // A flag given now still wins over the draft's.
        let fake = dependable();
        let argv = ["issue", "create", "--recover", &path, "--blocks", "7", "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        assert!(!writes(&fake).iter().any(|w| w.ends_with("/dependencies")), "{:?}", writes(&fake));
    }

    /// Bug this prevents: `issue create --recover` refused outright because a board or an issue
    /// the draft named has gone since, so the text saved in it cannot be used at all. What is
    /// gone is skipped with a warning naming it; the rest is created as saved. A board or a
    /// dependency given as a flag now is still refused when it does not exist.
    #[test]
    fn a_recovered_draft_skips_what_no_longer_exists() {
        let saved = Draft {
            title: "t".into(),
            boards: vec![ProjectId::new(77)],
            blocked_by: vec![IssueIndex::new(8), IssueIndex::new(7)],
            ..Draft::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("draft.json");
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let path = path.display().to_string();
        let boardless = || {
            let fake = Arc::into_inner(dependable()).expect("one owner");
            let fake = testing::on(
                fake,
                "GET",
                "/api/v1/orgs/o",
                Canned::json(200, r#"{"username":"o"}"#),
            );
            let fake = testing::on(fake, "GET", "/api/v1/orgs/o/projects", testing::one_page("[]"));
            Arc::new(testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/projects",
                testing::one_page("[]"),
            ))
        };

        let fake = boardless();
        let argv = ["issue", "create", "--recover", &path, "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        // #8 is gone, so only #7 is recorded; the board is skipped.
        assert_eq!(
            writes(&fake),
            [format!("POST {ISSUES}"), "POST /api/v1/repos/o/r/issues/1/dependencies".to_owned()]
        );
        assert_eq!(
            testing::body(&fake, "POST", "/api/v1/repos/o/r/issues/1/dependencies")["index"],
            7
        );

        for extra in [&["-p", "Gone"][..], &["--blocked-by", "8"][..]] {
            let fake = boardless();
            let mut argv = argv.to_vec();
            argv.extend_from_slice(extra);
            let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
            assert!(result.is_err(), "{extra:?}");
            assert!(writes(&fake).is_empty(), "{extra:?}");
        }
    }

    /// Bug this prevents: a recovered draft putting the issue on the wrong board, or on none,
    /// because the board it saved by title was renamed, or another got its title, since. The
    /// draft saves the board's id, which still finds it.
    #[test]
    fn a_recovered_draft_finds_its_board_by_id_after_a_rename() {
        let saved =
            Draft { title: "t".into(), boards: vec![ProjectId::new(9)], ..Draft::default() };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("draft.json");
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let path = path.display().to_string();
        let org = "/api/v1/orgs/o/projects";
        let fake = Arc::into_inner(dependable()).expect("one owner");
        let fake =
            testing::on(fake, "GET", "/api/v1/orgs/o", Canned::json(200, r#"{"username":"o"}"#));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/projects", testing::one_page("[]"));
        let fake = testing::on(
            fake,
            "GET",
            org,
            testing::one_page(r#"[{"id":9,"title":"Renamed","state":"open"}]"#),
        );
        let fake = testing::on(
            fake,
            "GET",
            &format!("{org}/9/columns"),
            testing::one_page(r#"[{"id":90,"title":"Todo","default":true,"sorting":0}]"#),
        );
        let fake = testing::on(
            fake,
            "GET",
            &format!("{org}/9/columns/90/issues"),
            testing::one_page("[]"),
        );
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            &format!("{org}/9/columns/90/issues/0"),
            testing::empty(),
        ));
        let argv = ["issue", "create", "--recover", &path, "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        assert_eq!(
            writes(&fake),
            [format!("POST {ISSUES}"), format!("POST {org}/9/columns/90/issues/0")]
        );
    }

    /// Bug this prevents: `issue create --recover` refused because a file the draft was to
    /// attach has gone since. It is skipped with a warning; the issue is still created.
    #[test]
    fn a_recovered_draft_skips_an_attachment_that_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone.txt");
        let saved = Draft { title: "t".into(), attachments: vec![gone], ..Draft::default() };
        let path = dir.path().join("draft.json");
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let path = path.display().to_string();
        let fake = dependable();
        let argv = ["issue", "create", "--recover", &path, "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        assert_eq!(writes(&fake), [format!("POST {ISSUES}")]);
    }

    /// Bug this prevents: `issue create --recover` dropping the files the first attempt was to
    /// attach. The draft keeps them, by absolute path, and the recovered create uploads them.
    #[test]
    fn a_recovered_draft_keeps_its_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log.txt");
        std::fs::write(&file, "log").unwrap();
        let saved = Draft { title: "t".into(), attachments: vec![file], ..Draft::default() };
        let path = dir.path().join("draft.json");
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let path = path.display().to_string();
        let fake = Arc::into_inner(dependable()).expect("one owner");
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/assets",
            Canned::json(201, r#"{"id":3,"name":"log.txt","size":3}"#),
        ));
        let argv = ["issue", "create", "--recover", &path, "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        assert_eq!(
            writes(&fake),
            [format!("POST {ISSUES}"), "POST /api/v1/repos/o/r/issues/1/assets".to_owned()]
        );
    }

    /// Bug this prevents: `--recover` of a draft an older gea saved, which kept a template's
    /// labels among `-l`'s, refused for two of one exclusive scope; and a template carrying two
    /// of one scope sending both. Either keeps the first of each scope, with a note.
    #[test]
    fn exclusive_labels_of_a_template_or_an_old_draft_keep_the_first() {
        let labels = r#"[{"id":1,"name":"prio/high","exclusive":true},
            {"id":2,"name":"prio/low","exclusive":true},{"id":3,"name":"bug"}]"#;
        let answer = r#"{"number":1,"title":"t1","state":"open","html_url":"https://forge.test/o/r/issues/1","labels":[{"id":1,"name":"prio/high"},{"id":3,"name":"bug"}]}"#;
        let fake = || {
            let fake = testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/labels",
                testing::one_page(labels),
            );
            let templates = r#"[{"name":"Bug","file_name":"bug.md","title":"","content":"x",
                "labels":["prio/high","prio/low","bug"]}]"#;
            let fake = testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/issue_templates",
                Canned::json(200, templates),
            );
            Arc::new(testing::on(fake, "POST", ISSUES, Canned::json(201, answer)))
        };
        // A template with two of one scope.
        let templated = fake();
        let argv = ["issue", "create", "--title", "t", "-b", "", "-T", "Bug", "-R", "o/r"];
        testing::run_captured(&argv, templated.clone(), testing::checkout).0.unwrap();
        assert_eq!(testing::body(&templated, "POST", ISSUES)["labels"], serde_json::json!([1, 3]));

        // An old draft: the template's labels among `labels`, no `template_labels`.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("draft.json");
        let old = r#"{"title":"t","body":"","labels":["prio/high","prio/low","bug"]}"#;
        std::fs::write(&path, old).unwrap();
        let path = path.display().to_string();
        let recovered = fake();
        let argv = ["issue", "create", "--recover", &path, "-R", "o/r"];
        testing::run_captured(&argv, recovered.clone(), testing::checkout).0.unwrap();
        assert_eq!(testing::body(&recovered, "POST", ISSUES)["labels"], serde_json::json!([1, 3]));
    }

    /// A draft this gea wrote keeps a template's labels apart, so two of its `-l` labels that
    /// exclude each other are refused as on the command line; only a draft with no format, an
    /// older gea's, is read leniently.
    #[test]
    fn a_current_drafts_labels_are_held_to_the_rule() {
        let labels = r#"[{"id":1,"name":"prio/high","exclusive":true},
            {"id":2,"name":"prio/low","exclusive":true}]"#;
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/labels",
            testing::one_page(labels),
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("draft.json");
        let current = r#"{"title":"t","body":"","labels":["prio/high","prio/low"],"format":1}"#;
        std::fs::write(&path, current).unwrap();
        let path = path.display().to_string();
        let argv = ["issue", "create", "--recover", &path, "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        assert!(result.unwrap_err().to_string().contains("exclude each other"));
        assert!(testing::calls(&fake, "POST", ISSUES).is_empty());
    }

    /// Issues 1 and 7 with the dependency routes of 1 answering; 8 is missing.
    fn dependable() -> Arc<FakeTransport> {
        let issue = |n: i64| {
            Canned::json(
                200,
                format!(
                    r#"{{"number":{n},"title":"t{n}","state":"open","html_url":"https://forge.test/o/r/issues/{n}"}}"#
                ),
            )
        };
        let fake = testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/issues/1", issue(1));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/issues/7", issue(7));
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/8",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let fake = testing::on(
            fake,
            "POST",
            ISSUES,
            Canned::json(201, r#"{"number":1,"title":"t1","state":"open"}"#),
        );
        // #1 blocks #7 already, and waits on nothing.
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/1/dependencies",
            testing::one_page("[]"),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/1/blocks",
            testing::one_page(r#"[{"number":7,"title":"t7","state":"open"}]"#),
        );
        let fake = testing::on(fake, "POST", "/api/v1/repos/o/r/issues/1/dependencies", issue(7));
        let fake = testing::on(fake, "DELETE", "/api/v1/repos/o/r/issues/1/dependencies", issue(7));
        let fake = testing::on(fake, "POST", "/api/v1/repos/o/r/issues/1/blocks", issue(7));
        Arc::new(testing::on(fake, "DELETE", "/api/v1/repos/o/r/issues/1/blocks", issue(7)))
    }

    /// `--add-blocked-by 7` is the dependencies route, with 7 as the other issue.
    #[test]
    fn edit_add_blocked_by_posts_to_dependencies() {
        let fake = dependable();
        let (result, _) = testing::run_captured(
            &["issue", "edit", "1", "--add-blocked-by", "7", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), ["POST /api/v1/repos/o/r/issues/1/dependencies"]);
        assert_eq!(
            testing::body(&fake, "POST", "/api/v1/repos/o/r/issues/1/dependencies"),
            serde_json::json!({"index": 7, "owner": "o", "repo": "r"})
        );
    }

    /// `--remove-blocks 7` is a DELETE on the blocks route.
    #[test]
    fn edit_remove_blocks_deletes_from_blocks() {
        let fake = dependable();
        let (result, _) = testing::run_captured(
            &["issue", "edit", "1", "--remove-blocks", "7", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/issues/1/blocks"]);
    }

    /// A dependency already recorded is a note and no write, as is removing one that is not.
    #[test]
    fn an_existing_dependency_is_not_written_again() {
        let fake = dependable();
        let (result, _) = testing::run_captured(
            &["issue", "edit", "1", "--add-blocks", "7", "--remove-blocked-by", "7", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(writes(&fake).is_empty(), "{:?}", testing::requests(&fake));
    }

    /// A number in both directions is refused, and a repeat is written once.
    #[test]
    fn both_directions_are_refused_and_repeats_written_once() {
        for argv in [
            &["issue", "edit", "1", "--add-blocked-by", "8", "--add-blocks", "8", "-R", "o/r"][..],
            &[
                "issue",
                "create",
                "--title",
                "x",
                "-b",
                "",
                "--blocked-by",
                "8",
                "--blocks",
                "8",
                "-R",
                "o/r",
            ][..],
        ] {
            let fake = dependable();
            let (result, _) = testing::run_captured(argv, fake.clone(), testing::checkout);
            assert_eq!(result.unwrap_err().exit_code(), 2, "{argv:?}");
            assert!(fake.calls().is_empty(), "{argv:?}: {:?}", testing::requests(&fake));
        }
        let fake = dependable();
        let (result, _) = testing::run_captured(
            &[
                "issue",
                "create",
                "--title",
                "x",
                "-b",
                "",
                "--blocked-by",
                "7",
                "--blocked-by",
                "#7",
                "-R",
                "o/r",
            ],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            writes(&fake),
            ["POST /api/v1/repos/o/r/issues", "POST /api/v1/repos/o/r/issues/1/dependencies"]
        );
    }

    /// Bug this prevents: a create whose second step failed stopping there and hinting at steps
    /// that worked. Every step runs; the failure is exit 1 naming only the step left to do.
    #[test]
    fn a_failed_step_after_create_is_partly_done_with_only_its_retry() {
        let issue = |n: i64| {
            Canned::json(200, format!(r#"{{"number":{n},"title":"t{n}","state":"open"}}"#))
        };
        let fake = testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/issues/7", issue(7));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/issues/9", issue(9));
        let fake = testing::on(
            fake,
            "POST",
            ISSUES,
            Canned::json(201, r#"{"number":1,"title":"x","state":"open"}"#),
        );
        let fake = testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/blocks",
            Canned::json(500, r#"{"message":"boom"}"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/dependencies",
            issue(7),
        ));
        let (result, out) = testing::run_captured(
            &[
                "issue",
                "create",
                "--title",
                "x",
                "-b",
                "",
                "--blocks",
                "9",
                "--blocked-by",
                "7",
                "-R",
                "o/r",
            ],
            fake.clone(),
            testing::checkout,
        );
        let e = result.unwrap_err();
        // The exit code is the failed step's: the server error's 7.
        assert_eq!(e.exit_code(), 7, "{e:?}");
        let ErrorKind::PartlyDone { done, retry, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(done, &["record that it is blocked by #7"]);
        // `-R` was given, so the retry names the repository and its host.
        assert_eq!(
            retry.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["gea issue edit 1 --add-blocks 9 --host forge.test -R o/r"]
        );
        assert!(out.starts_with("Created issue #1"), "the issue is still shown: {out}");
    }

    /// Bug this prevents: an edit whose `PATCH` went through and whose dependency write then
    /// failed exiting with only that error, as if nothing had changed. The steps after the
    /// `PATCH` are reported as a create's are: what was done, what failed, what is left.
    #[test]
    fn a_failed_step_after_an_edit_is_partly_done_with_only_its_retry() {
        let issue = |n: i64| {
            Canned::json(200, format!(r#"{{"number":{n},"title":"t{n}","state":"open"}}"#))
        };
        let fake = testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/issues/7", issue(7));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/issues/9", issue(9));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/issues/1", issue(1));
        let fake = testing::on(fake, "PATCH", "/api/v1/repos/o/r/issues/1", issue(1));
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/issues/1/dependencies", |c| {
            testing::paged(c, "[]")
        });
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/issues/1/blocks", |c| {
            testing::paged(c, "[]")
        });
        let fake = testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/blocks",
            Canned::json(500, r#"{"message":"boom"}"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/dependencies",
            issue(7),
        ));
        let argv =
            ["issue", "edit", "1", "--title", "New", "--add-blocks", "9", "--add-blocked-by", "7"];
        let (result, out) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 7, "{e:?}");
        let ErrorKind::PartlyDone { what, done, retry, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(what, "issue #1 was updated");
        assert_eq!(done, &["record that it is blocked by #7"]);
        // The repository came from the checkout, where the retry will run again.
        assert_eq!(
            retry.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["gea issue edit 1 --add-blocks 9"]
        );
        assert!(out.contains("#1"), "the issue is still shown: {out}");
    }

    /// Bug this prevents: an edit whose writes all went through ending with only the error of
    /// the read that shows the result, as if nothing had changed. The read is reported with the
    /// steps, and the issue is shown as the `PATCH` answered.
    #[test]
    fn a_failed_read_after_an_edit_still_reports_the_steps() {
        let issue = |n: i64| {
            Canned::json(200, format!(r#"{{"number":{n},"title":"t{n}","state":"open"}}"#))
        };
        let fake = testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/issues/9", issue(9));
        let fake = testing::on(fake, "PATCH", "/api/v1/repos/o/r/issues/1", issue(1));
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/issues/1/dependencies", |c| {
            testing::paged(c, "[]")
        });
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/issues/1/blocks", |c| {
            testing::paged(c, "[]")
        });
        let fake = testing::on(fake, "POST", "/api/v1/repos/o/r/issues/1/blocks", issue(9));
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/1",
            Canned::json(502, r#"{"message":"bad gateway"}"#),
        ));
        let argv = ["issue", "edit", "1", "--title", "New", "--add-blocks", "9"];
        let (result, out) = testing::run_captured(&argv, fake, testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, done, failed, retry } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(what, "issue #1 was updated");
        assert_eq!(done, &["record that it blocks #9"]);
        assert_eq!(failed[0].0, "read issue #1 again to show it");
        assert!(retry.is_empty(), "{retry:?}");
        assert!(out.contains("#1"), "the patched issue is still shown: {out}");
    }

    /// Bug this prevents: a partly-done edit of only labels and dependencies headed "issue #1
    /// was found", hiding that its labels had changed.
    #[test]
    fn a_partly_done_edit_that_changed_labels_says_updated() {
        let issue = |n: i64| {
            Canned::json(
                200,
                format!(r#"{{"number":{n},"title":"t{n}","state":"open","labels":[]}}"#),
            )
        };
        let fake = testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/issues/9", issue(9));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/issues/1", issue(1));
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/labels", |c| {
            testing::paged(c, r#"[{"id":2,"name":"bug"}]"#)
        });
        let fake = testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/labels",
            Canned::json(200, r#"[{"id":2,"name":"bug"}]"#),
        );
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/issues/1/dependencies", |c| {
            testing::paged(c, "[]")
        });
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/issues/1/blocks", |c| {
            testing::paged(c, "[]")
        });
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/1/blocks",
            Canned::json(500, r#"{"message":"boom"}"#),
        ));
        let argv = ["issue", "edit", "1", "--add-label", "bug", "--add-blocks", "9"];
        let (result, _) = testing::run_captured(&argv, fake, testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(what, "issue #1 was updated");
    }

    /// One number on both sides of a pair, or the issue itself, is refused before any request.
    #[test]
    fn the_same_number_on_add_and_remove_is_a_usage_error() {
        for argv in [
            &[
                "issue",
                "edit",
                "1",
                "--add-blocked-by",
                "7",
                "--remove-blocked-by",
                "#7",
                "-R",
                "o/r",
            ][..],
            &["issue", "edit", "1", "--add-blocks", "1", "-R", "o/r"][..],
        ] {
            let fake = dependable();
            let (result, _) = testing::run_captured(argv, fake.clone(), testing::checkout);
            assert_eq!(result.unwrap_err().exit_code(), 2, "{argv:?}");
            assert!(fake.calls().is_empty(), "{argv:?}: {:?}", testing::requests(&fake));
        }
    }

    /// An issue cannot block itself, said in words.
    #[test]
    fn an_issue_cannot_block_itself_from_edit() {
        let fake = dependable();
        let (result, _) = testing::run_captured(
            &["issue", "edit", "1", "--add-blocked-by", "1", "-R", "o/r"],
            fake,
            testing::checkout,
        );
        assert!(result.unwrap_err().to_string().contains("cannot depend on itself"));
    }

    /// Bug this prevents: an issue created, then a typo in `--blocked-by`. The other issues
    /// are read before the create.
    #[test]
    fn create_checks_the_other_issues_before_creating() {
        let fake = dependable();
        let (result, _) = testing::run_captured(
            &[
                "issue",
                "create",
                "--title",
                "x",
                "-b",
                "",
                "--blocked-by",
                "7",
                "--blocks",
                "8",
                "-R",
                "o/r",
            ],
            fake.clone(),
            testing::checkout,
        );
        assert_eq!(result.unwrap_err().exit_code(), 5);
        assert!(writes(&fake).is_empty(), "{:?}", testing::requests(&fake));
        let (result, _) = testing::run_captured(
            &["issue", "create", "--title", "x", "-b", "", "--blocked-by", "7", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            writes(&fake),
            ["POST /api/v1/repos/o/r/issues", "POST /api/v1/repos/o/r/issues/1/dependencies"]
        );
    }

    /// One confirmation names every issue; without `--yes` and no one to ask, nothing is
    /// deleted.
    #[test]
    fn delete_confirms_once_naming_each_issue() {
        let fake = several(None, None, None);
        let (result, _) = testing::run_captured(
            &["issue", "delete", "1", "2", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        let e = result.unwrap_err().to_string();
        assert!(e.contains("#1 (t1)") && e.contains("#2 (t2)"), "{e}");
        assert!(writes(&fake).is_empty(), "{:?}", testing::requests(&fake));

        let (result, out) = testing::run_captured(
            &["issue", "delete", "1", "2", "--yes", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(out, "Deleted issue #1 (t1)\nDeleted issue #2 (t2)\n");
        assert_eq!(writes(&fake).len(), 2);
    }

    /// Bug this prevents: `gea issue list` showing pull requests, because
    /// `GET /repos/{o}/{r}/issues` returns both unless `type=issues` is sent.
    #[tokio::test]
    async fn list_asks_for_issues_only() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                // `on_sequence`, not `on`: a fake that answers every page with the same
                // non-empty body makes the paginator walk forever, because with no `Link`
                // header it can only stop on a short page. A real server answers page 2 with
                // `[]`, and so must the fake.
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues",
                    Vec::from([
                        Canned::json(200, format!("[{}]", issue_42())),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                )
                // The names are looked up first: Gitea drops one it does not find.
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/labels",
                    Vec::from([
                        Canned::json(200, r#"[{"id": 1, "name": "bug"}]"#.to_owned()),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/milestones",
                    Vec::from([
                        Canned::json(200, r#"[{"id": 1, "title": "1.0"}]"#.to_owned()),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::tty(100));
        let args = ListArgs {
            state: StateFilter::Open,
            assignee: None,
            author: None,
            mention: None,
            no_assignee: false,
            kind: IssueKind::Issues,
            since: None,
            until: None,
            label: Vec::from(["bug".to_owned()]),
            milestone: Vec::from(["1.0".to_owned()]),
            limit: None,
            search: None,
            web: false,
        };
        list(&mut cx, &globals, &args).await.unwrap();

        let call = fake
            .calls()
            .into_iter()
            .find(|c| c.path == "/api/v1/repos/perf3ct/gea/issues")
            .expect("the list request");
        assert!(call.query.contains("type=issues"), "{}", call.query);
        assert!(call.query.contains("state=open"), "{}", call.query);
        assert!(call.query.contains("labels=bug"), "{}", call.query);
        assert!(call.query.contains("milestones=1.0"), "{}", call.query);
        insta::assert_snapshot!("list_human", text(&buf));
    }

    /// Bug this prevents — the reported one. Against a real Gitea with 43 open issues the
    /// banner said `Showing 30 open issues`, hiding the 13 it had dropped, while `X-Total-Count`
    /// sat unread in the response.
    ///
    /// The fix cannot come from the list request itself: `ItemStream` is a bare `Stream`, so the
    /// `x-total-count` its pages carried is consumed by the paginator and has nowhere to surface.
    /// Switching the whole list onto the `_page` twin would read the header for free but would
    /// re-introduce the clamped-page data loss the stream exists to avoid, so the total comes
    /// from a separate one-item probe — and only when the list came back full.
    #[tokio::test]
    async fn a_truncated_list_asks_the_collection_how_many_there_were() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues",
                    Vec::from([
                        // The list itself, filled to the `-L 1` cap...
                        Canned::json(200, format!("[{}]", issue_42())),
                        // ...then the probe, whose only job is the header.
                        Canned::json(200, format!("[{}]", issue_42()))
                            .with_header("x-total-count", "43"),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::tty(100));
        let args = ListArgs {
            state: StateFilter::Open,
            assignee: None,
            author: None,
            mention: None,
            no_assignee: false,
            kind: IssueKind::Issues,
            since: None,
            until: None,
            label: Vec::new(),
            milestone: Vec::new(),
            limit: Some(1),
            search: None,
            web: false,
        };
        list(&mut cx, &globals, &args).await.unwrap();

        let out = text(&buf);
        assert!(
            out.starts_with("Showing 1 of 43 open issues in perf3ct/gea\n"),
            "the banner must admit what it withheld: {out}"
        );

        // The probe is one item wide: it is paying for a header, not for rows.
        let probe = fake
            .calls()
            .into_iter()
            .rfind(|c| c.path == "/api/v1/repos/perf3ct/gea/issues")
            .expect("the probe request");
        assert!(
            probe.query.contains("limit=1"),
            "the probe must not refetch the list: {}",
            probe.query
        );
        assert!(
            probe.query.contains("state=open"),
            "the probe must count the same set: {}",
            probe.query
        );
    }

    /// ...and a list that fits under its cap pays for no probe at all: it already is the whole
    /// collection, so there is nothing to ask anybody.
    #[tokio::test]
    async fn a_complete_list_costs_no_extra_request() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues",
                    Vec::from([
                        Canned::json(200, format!("[{}]", issue_42())),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                )
                // The names are looked up first: Gitea drops one it does not find.
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/labels",
                    Vec::from([
                        Canned::json(200, r#"[{"id": 1, "name": "bug"}]"#.to_owned()),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/milestones",
                    Vec::from([
                        Canned::json(200, r#"[{"id": 1, "title": "1.0"}]"#.to_owned()),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::tty(100));
        let args = ListArgs {
            state: StateFilter::Open,
            assignee: None,
            author: None,
            mention: None,
            no_assignee: false,
            kind: IssueKind::Issues,
            since: None,
            until: None,
            label: Vec::new(),
            milestone: Vec::new(),
            limit: None,
            search: None,
            web: false,
        };
        list(&mut cx, &globals, &args).await.unwrap();

        assert!(text(&buf).starts_with("Showing 1 open issue in perf3ct/gea\n"), "{}", text(&buf));
        // Two: the one page of issues, and the `[]` that ends the walk. No third.
        let hits = fake
            .calls()
            .into_iter()
            .filter(|c| c.path == "/api/v1/repos/perf3ct/gea/issues")
            .count();
        assert_eq!(hits, 2, "a complete list must not probe for a total it already knows");
    }

    /// An issue that is already pinned and is not being moved has nothing written to it, so the
    /// trailing re-read has nothing to learn. `pin_issue` and `move_issue_pin` answer with no
    /// body, which is the only reason that second GET exists at all.
    #[tokio::test]
    async fn pinning_an_already_pinned_issue_costs_one_request() {
        let pinned = issue_42().replace(r#""pin_order": 0"#, r#""pin_order": 3"#);
        let fake = Arc::new(FakeTransport::new().on(
            method!("GET"),
            "/api/v1/repos/perf3ct/gea/issues/42",
            Canned::json(200, pinned),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = PinArgs { target: TargetArgs { number: IssueIndex::new(42) }, position: None };

        pin(&mut cx, &args).await.unwrap();
        assert_eq!(
            fake.call_count(),
            1,
            "nothing was written, so nothing to re-read: {:?}",
            fake.calls()
        );
    }

    /// `/dependencies` and `/blocks` are independent collections keyed by the same index, so
    /// `depends list` walks them at the same time. Matched on **path**, never on position: the
    /// two now race, and a positional assertion would go flaky rather than fail honestly.
    #[tokio::test]
    async fn depends_list_walks_both_directions() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues/42/dependencies",
                    Vec::from([
                        Canned::json(200, format!("[{}]", issue_42())),
                        Canned::json(200, "[]".to_owned()),
                    ]),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues/42/blocks",
                    Vec::from([Canned::json(200, "[]".to_owned())]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::tty(100));

        depends_list(&mut cx, &TargetArgs { number: IssueIndex::new(42) }).await.unwrap();

        for direction in ["dependencies", "blocks"] {
            let path = format!("/api/v1/repos/perf3ct/gea/issues/42/{direction}");
            assert!(
                fake.calls().iter().any(|c| c.path == path),
                "{direction} was never walked: {:?}",
                fake.calls()
            );
        }
        // Blockers first, then what the issue blocks — the order `push_dependencies` is called
        // in, which concurrency must not be allowed to reshuffle.
        let out = text(&buf);
        assert!(out.contains("blocked by"), "{out}");
    }

    /// Bug this prevents: `--json` and `--web` paying for comments neither one prints. `-c` is a
    /// display flag; both of those paths return before any comment is rendered, so the fetch has
    /// to be gated on all three and not just on `-c`.
    #[tokio::test]
    async fn view_fetches_comments_only_when_it_will_print_them() {
        let routes = || {
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues/42",
                    Canned::json(200, issue_42()),
                )
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues/42/comments",
                    Canned::json(200, "[]"),
                )
        };
        let args = || ViewArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            comments: true,
            web: false,
        };

        // Human `-c`: both reads happen, and they happen together.
        let fake = Arc::new(routes());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut human = cx(fake.clone(), &buf, &globals, Term::piped());
        view(&mut human, &args()).await.unwrap();
        assert_eq!(fake.call_count(), 2, "{:?}", fake.calls());
        // Matched on path, not position: the two arms race, and an index would be flaky.
        for path in
            ["/api/v1/repos/perf3ct/gea/issues/42", "/api/v1/repos/perf3ct/gea/issues/42/comments"]
        {
            assert!(fake.calls().iter().any(|c| c.path == path), "{path} was never read");
        }

        // `-c --json`: the issue alone, because `--json` emits the issue and returns.
        let fake = Arc::new(routes());
        let buf = Buffer::default();
        let globals = GlobalOpts { json: Some("number".to_owned()), ..GlobalOpts::default() };
        let mut machine = cx(fake.clone(), &buf, &globals, Term::piped());
        view(&mut machine, &args()).await.unwrap();
        assert_eq!(fake.call_count(), 1, "--json must not pay for comments: {:?}", fake.calls());
        assert_eq!(fake.calls()[0].path, "/api/v1/repos/perf3ct/gea/issues/42");
    }

    /// `--jq` is a filter over the whole document, never a field selection: only `--json FIELDS`
    /// is checked against the field table. jq's object shorthand (`{dependency, number}`) names
    /// keys of the document, `dependency` among them though no field table lists it.
    #[test]
    fn jq_object_shorthand_is_a_filter_not_a_field_selection() {
        let routes = || {
            let fake = testing::on_fn(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/issues/42/dependencies",
                |c| testing::paged(c, r#"[{"number":7}]"#),
            );
            Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/issues/42/blocks", |c| {
                testing::paged(c, r#"[{"number":9}]"#)
            }))
        };
        let both = r#"[{"dependency":"blocked_by","number":7},{"dependency":"blocks","number":9}]"#;
        for (jq, want) in [
            ("map({dependency, number})", both),
            ("map({dependency: .dependency, number})", both),
            (r#"map({"dependency", number})"#, both),
            ("map({a: .number})", r#"[{"a":7},{"a":9}]"#),
            (r#""number" as $k | map({$k})"#, r#"[{"k":"number"},{"k":"number"}]"#),
        ] {
            let argv = ["issue", "depends", "list", "42", "--jq", jq];
            let (result, out) = testing::run_captured(&argv, routes(), testing::checkout);
            assert!(result.is_ok(), "{jq}: {result:?}");
            assert_eq!(out.trim_end(), want, "{jq}");
        }
        // A jq syntax error is still a usage error, before any request.
        let fake = routes();
        let argv = ["issue", "depends", "list", "42", "--jq", "map({dependency"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
    }

    /// Bug this prevents: `--blocked-by` and `--blocks` being wired to each other's endpoint.
    /// Both return 200 and an Issue, so nothing fails — the dependency is simply backwards.
    #[tokio::test]
    async fn dependency_directions_hit_their_own_endpoints() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("POST"),
                    "/api/v1/repos/perf3ct/gea/issues/42/dependencies",
                    Canned::json(200, issue_42()),
                )
                .on(
                    method!("POST"),
                    "/api/v1/repos/perf3ct/gea/issues/42/blocks",
                    Canned::json(200, issue_42()),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());

        let blocked_by = DependsArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            blocked_by: Some(IssueIndex::new(7)),
            blocks: None,
        };
        depends_write(&mut cx, &blocked_by, Change::Add).await.unwrap();
        let blocks = DependsArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            blocked_by: None,
            blocks: Some(IssueIndex::new(9)),
        };
        depends_write(&mut cx, &blocks, Change::Add).await.unwrap();

        let calls = fake.calls();
        assert_eq!(calls[0].path, "/api/v1/repos/perf3ct/gea/issues/42/dependencies");
        assert!(calls[0].body_str().contains(r#""index":7"#), "{}", calls[0].body_str());
        assert_eq!(calls[1].path, "/api/v1/repos/perf3ct/gea/issues/42/blocks");
        assert!(calls[1].body_str().contains(r#""index":9"#), "{}", calls[1].body_str());
        insta::assert_snapshot!("depends_human", text(&buf));
    }

    /// Bug this prevents — the reported one. `gea issue pin 42 --position 0` sent `POST
    /// .../pin`, pinned the issue, and *then* exited 2 saying "--position counts from 1". The
    /// user reads a usage error as "nothing happened" and the issue is pinned anyway, which is
    /// exactly the half-written state `create` refuses at the top of this file.
    #[tokio::test]
    async fn a_position_below_one_is_refused_before_anything_is_pinned() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/issues/42",
                    Canned::json(200, issue_42()),
                )
                .on(method!("POST"), "/api/v1/repos/perf3ct/gea/issues/42/pin", Canned::new(204)),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args =
            PinArgs { target: TargetArgs { number: IssueIndex::new(42) }, position: Some(0) };

        assert_eq!(pin(&mut cx, &args).await.unwrap_err().exit_code(), 2);
        assert_eq!(
            fake.call_count(),
            0,
            "a rejected --position must not pin first: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn an_issue_cannot_depend_on_itself() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = DependsArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            blocked_by: Some(IssueIndex::new(42)),
            blocks: None,
        };
        assert_eq!(depends_write(&mut cx, &args, Change::Add).await.unwrap_err().exit_code(), 2);
        assert_eq!(fake.call_count(), 0, "a self-dependency is rejected before any request");
    }

    /// Bug this prevents: a comment edit addressed by issue index. `/issues/comments/{id}`
    /// takes a **comment** id; sending 42 there edits comment 42, which belongs to some other
    /// issue entirely.
    #[test]
    fn editing_a_comment_uses_the_comment_id_route() {
        let comment = r#"{"id":555,"body":"old","html_url":"https://forge.test/c/555","issue_url":"https://forge.test/o/r/issues/42"}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/issues/comments/555",
            Canned::json(200, comment),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/repos/o/r/issues/comments/555",
            Canned::json(200, r#"{"id":555,"body":"fixed","html_url":"https://forge.test/c/555"}"#),
        ));
        let (result, out) = testing::run_captured(
            &["issue", "comment", "42", "--edit", "555", "-b", "fixed", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), ["PATCH /api/v1/repos/o/r/issues/comments/555"]);
        assert_eq!(out, "https://forge.test/c/555\n");
    }

    #[tokio::test]
    async fn an_empty_list_is_success_with_an_empty_table() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on(method!("GET"), "/api/v1/repos/perf3ct/gea/issues", Canned::json(200, "[]")),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = ListArgs {
            state: StateFilter::Open,
            assignee: None,
            author: None,
            mention: None,
            no_assignee: false,
            kind: IssueKind::Issues,
            since: None,
            until: None,
            label: Vec::new(),
            milestone: Vec::new(),
            limit: None,
            search: None,
            web: false,
        };
        list(&mut cx, &globals, &args).await.unwrap();
        assert_eq!(text(&buf), "", "an empty table, not a message, on stdout");
    }

    /// Bug this prevents: `issue edit --remove-label docs --title x` printing "label docs is
    /// not attached" before its writes, so an edit whose `PATCH` then failed had already told the
    /// user about a change. The notes come back with the updated issue, after the last write.
    #[tokio::test]
    async fn label_notes_come_back_only_after_the_last_write() {
        let routes = |patch: Canned| {
            let issue = r#"{"number":4,"title":"t","state":"open","labels":[]}"#;
            let fake = FakeTransport::new().fallback(Canned::json(
                404,
                r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#,
            ));
            let fake = testing::on(
                fake,
                "GET",
                "/api/v1/repos/perf3ct/gea/issues/4",
                Canned::json(200, issue),
            );
            let fake = testing::on_fn(fake, "GET", "/api/v1/repos/perf3ct/gea/labels", |c| {
                testing::paged(c, r#"[{"id":2,"name":"docs"}]"#)
            });
            Arc::new(testing::on(fake, "PATCH", "/api/v1/repos/perf3ct/gea/issues/4", patch))
        };
        let args = EditArgs {
            target: TargetArgs { number: IssueIndex::new(4) },
            title: Some("x".to_owned()),
            body: None,
            body_file: None,
            editor: false,
            add_label: Vec::new(),
            remove_label: vec!["docs".to_owned()],
            add_assignee: Vec::new(),
            remove_assignee: Vec::new(),
            milestone: None,
            remove_milestone: false,
            deadline: Default::default(),
            issue_ref: Default::default(),
            projects: Default::default(),
            depends: Default::default(),
        };
        let buf = Buffer::default();
        let globals = GlobalOpts::default();

        let fake = routes(Canned::json(500, r#"{"message":"boom"}"#));
        let mut failing = cx(fake, &buf, &globals, Term::piped());
        apply_edit(&mut failing, &args).await.expect_err("the PATCH fails");

        let patched = r#"{"number":4,"title":"x","state":"open","labels":[]}"#;
        let fake = routes(Canned::json(200, patched));
        let mut working = cx(fake, &buf, &globals, Term::piped());
        let (issue, notes, _, _) = apply_edit(&mut working, &args).await.expect("edited");
        assert_eq!(issue.title, "x");
        assert_eq!(notes, [r#"label "docs" is not attached; nothing to remove"#]);
    }

    /// Bug this prevents: `edit` with no flags silently doing nothing (or worse, sending an
    /// empty patch that Gitea reads as "clear everything").
    #[tokio::test]
    async fn edit_with_no_flags_is_a_usage_error() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            target: TargetArgs { number: IssueIndex::new(42) },
            title: None,
            body: None,
            body_file: None,
            editor: false,
            add_label: Vec::new(),
            remove_label: Vec::new(),
            add_assignee: Vec::new(),
            remove_assignee: Vec::new(),
            milestone: None,
            remove_milestone: false,
            deadline: Default::default(),
            issue_ref: Default::default(),
            projects: Default::default(),
            depends: Default::default(),
        };
        let e = edit(&mut cx, &args).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--add-label"), "{e}");
        assert_eq!(fake.call_count(), 0);
    }

    /// Bug this prevents: `--add-label bug --remove-label bug` meaning "remove" here and "add"
    /// on `pr edit`. It is refused before any request, so nothing is read or changed.
    #[test]
    fn the_same_value_added_and_removed_is_refused_before_any_request() {
        for (argv, pair) in [
            (
                &["issue", "edit", "4", "--add-label", "bug", "--remove-label", "Bug"][..],
                "`--add-label bug` and `--remove-label Bug` cancel out",
            ),
            (
                &["issue", "edit", "4", "--add-assignee", "alice", "--remove-assignee", "ALICE"][..],
                "`--add-assignee alice` and `--remove-assignee ALICE` cancel out",
            ),
        ] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
            let err = testing::run_argv(argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{err}");
            assert!(err.to_string().contains(pair), "{err}");
            assert_eq!(fake.call_count(), 0, "{argv:?} sent {:?}", fake.calls());
        }
    }

    /// Bug this prevents: `--remove-label nope` (a typo, or a label that does not exist) ignored
    /// in silence, so the edit reported success having removed nothing. A name no label has is
    /// refused before anything is written; a label that exists but is not attached is a note.
    #[test]
    fn removing_a_label_no_label_has_is_refused_before_any_write() {
        let fake = FakeTransport::new().fallback(Canned::json(200, "{}"));
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/4",
            Canned::json(
                200,
                r#"{"number":4,"title":"t","state":"open","labels":[{"id":1,"name":"bug"}]}"#,
            ),
        );
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/labels", |c| {
            testing::paged(c, r#"[{"id":1,"name":"bug"},{"id":2,"name":"docs"}]"#)
        });
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/orgs/o/labels", |c| {
            testing::paged(c, r#"[{"id":11,"name":"org-only"}]"#)
        }));
        let writes =
            || -> Vec<_> { fake.calls().into_iter().filter(|c| c.method != "GET").collect() };

        let argv = ["issue", "edit", "4", "--add-label", "docs", "--remove-label", "nope"];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(
            err.to_string()
                .contains(r#"o/r has no label named "nope"; it has: bug, docs, org-only"#),
            "{err}"
        );
        assert!(writes().is_empty(), "wrote {:?}", writes());

        // Not attached, but a label there is: nothing to remove, and nothing written.
        for name in ["docs", "org-only"] {
            let argv = ["issue", "edit", "4", "--remove-label", name];
            testing::run_argv(&argv, fake.clone(), testing::checkout)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(writes().is_empty(), "{name}: wrote {:?}", writes());
        }
    }

    /// `@me` and your own login name one assignee, so adding one and removing the other is the
    /// same contradiction. It is caught once `@me` is known, before anything is written.
    #[test]
    fn me_and_your_own_login_are_the_same_assignee() {
        let fake = FakeTransport::new().fallback(Canned::json(200, "{}"));
        let fake =
            testing::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"tester"}"#));
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/4",
            Canned::json(200, r#"{"number":4,"title":"t","state":"open"}"#),
        ));
        let argv = ["issue", "edit", "4", "--add-assignee", "@me", "--remove-assignee", "tester"];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("--remove-assignee tester` cancel out"), "{err}");
        let writes: Vec<_> = fake.calls().into_iter().filter(|c| c.method != "GET").collect();
        assert!(writes.is_empty(), "wrote {writes:?}");
    }

    /// A template is named by its title or its file name, ignoring case; a miss lists the
    /// titles there are.
    #[tokio::test]
    async fn a_template_is_found_by_title_or_file_name() {
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/perf3ct/gea/issue_templates",
            Canned::json(
                200,
                r#"[{"name":"Bug report","file_name":"bug.md"},{"name":"Feature","file_name":"feature.yaml"}]"#,
            ),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let cx = cx(fake, &buf, &globals, Term::piped());
        assert_eq!(pick_template(&cx, "bug REPORT").await.unwrap().file_name, "bug.md");
        assert_eq!(pick_template(&cx, "FEATURE.yaml").await.unwrap().name, "Feature");
        let err = pick_template(&cx, "docs").await.unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"perf3ct/gea has no issue template called "docs"; it has: Bug report, Feature"#
        );
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    /// Issue #`n`, with no timestamps so the human view does not age.
    fn issue(n: u64, state: &str, pin_order: u64) -> String {
        format!(
            r##"{{"id": 9{n}, "number": {n}, "title": "It broke", "state": "{state}",
               "body": "# Steps\n\n- one\n", "comments": 1, "pin_order": {pin_order},
               "html_url": "https://forge.test/o/r/issues/{n}",
               "user": {{"login": "alice"}},
               "labels": [{{"id": 4, "name": "bug", "color": "e11d21"}}],
               "milestone": {{"id": 7, "title": "1.0"}},
               "assignees": [{{"login": "bob"}}]}}"##
        )
    }

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let open = issue(42, "open", 0);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/issues", t::one_page(&format!("[{open}]")));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/issues", t::one_page("[]"));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/issues", Canned::json(201, &open));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/issues/42", Canned::json(200, &open));
        let fake = t::on(
            fake,
            "PATCH",
            "/api/v1/repos/o/r/issues/42",
            Canned::json(200, issue(42, "closed", 0)),
        );
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/issues/42", t::empty());
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/issues/42/comments", Canned::json(200, "[]"));
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/42/comments",
            Canned::json(
                201,
                r#"{"id":555,"body":"hi","html_url":"https://forge.test/o/r/issues/42#issuecomment-555"}"#,
            ),
        );
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/issues/42/pin", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/issues/42/pin", t::empty());
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/42/dependencies",
            t::one_page(&format!("[{}]", issue(7, "open", 0))),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/42/blocks",
            t::one_page(&format!("[{}]", issue(9, "closed", 0))),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/issues/43/dependencies", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/issues/43/blocks", t::one_page("[]"));
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/42/dependencies",
            Canned::json(201, &open),
        );
        let fake =
            t::on(fake, "DELETE", "/api/v1/repos/o/r/issues/42/blocks", Canned::json(200, &open));

        let runs: [&[&str]; 46] = [
            &["issue", "list"],
            &["issue", "list", "--json", "number,title"],
            &["issue", "list", "--jq", ".[].title"],
            &["issue", "list", "--json"],
            &["issue", "list", "-R", "o/empty"],
            &["issue", "list", "-R", "o/empty", "--json", "number"],
            &["issue", "view", "42"],
            &["issue", "view", "42", "-c"],
            &["issue", "view", "42", "--json", "number,title"],
            &["issue", "view", "42", "--jq", ".title"],
            &["issue", "view", "42", "--json"],
            &["issue", "create", "--title", "It broke"],
            &["issue", "create", "--title", "It broke", "--json", "number"],
            &["issue", "create", "--title", "It broke", "--jq", ".html_url"],
            &["issue", "close", "42"],
            &["issue", "close", "42", "--json", "state"],
            &["issue", "close", "42", "--jq", ".state"],
            &["issue", "reopen", "42"],
            &["issue", "reopen", "42", "--json", "number"],
            &["issue", "comment", "42", "-b", "hi"],
            &["issue", "comment", "42", "-b", "hi", "--json", "id"],
            &["issue", "comment", "42", "-b", "hi", "--jq", ".body"],
            &["issue", "comment", "42", "--json"],
            &["issue", "edit", "42", "--title", "It broke"],
            &["issue", "edit", "42", "--title", "It broke", "--json", "title,state"],
            &["issue", "edit", "42", "--title", "It broke", "--jq", ".number"],
            &["issue", "delete", "42", "--yes"],
            &["issue", "delete", "42", "--yes", "--json", "number"],
            &["issue", "delete", "42", "--yes", "--jq", ".title"],
            &["issue", "pin", "42"],
            &["issue", "pin", "42", "--json", "number"],
            &["issue", "pin", "42", "--jq", ".number"],
            &["issue", "unpin", "42"],
            &["issue", "unpin", "42", "--json", "number"],
            &["issue", "unpin", "42", "--jq", ".title"],
            &["issue", "depends", "list", "42"],
            &["issue", "depends", "list", "42", "--json", "number,state"],
            &["issue", "depends", "list", "42", "--jq", ".[] | [.number, .dependency]"],
            &["issue", "depends", "list", "42", "--json"],
            &["issue", "depends", "list", "43"],
            &["issue", "depends", "list", "43", "--json", "number"],
            &["issue", "depends", "add", "42", "--blocked-by", "7"],
            &["issue", "depends", "add", "42", "--blocked-by", "7", "--json", "number"],
            &["issue", "depends", "add", "42", "--blocked-by", "7", "--jq", ".title"],
            &["issue", "depends", "remove", "42", "--blocks", "9"],
            &["issue", "depends", "remove", "42", "--blocks", "9", "--json", "number"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
