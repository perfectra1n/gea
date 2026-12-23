//! `gea milestone` — milestones.
//!
//! What this adds over `gea raw issue edit-milestone`: **every subcommand takes a title, not an
//! id.** Gitea's milestone routes are all `/milestones/{id}`, and nobody knows that a
//! milestone called `1.0` is id 7. `list --state all` is searched, so closing a milestone does
//! not make it unreachable, and an *ambiguous* title is refused rather than guessed —
//! Gitea happily allows two milestones called `1.0`, which real testing turned up. See
//! `crate::cmd::support::resolve::milestone`.
//!
//! `issues` is the other reason this group exists: it is `issue list -m <title>` with the
//! milestone's own progress counters in the banner, which is the question people actually ask
//! ("what is left in 1.0?").

use crate::output::table::Cell;
use clap::{Args as ClapArgs, Subcommand};
use futures::TryStreamExt;
use gitea_core::error::Result;
use gitea_model::{Issue, Milestone};

use gitea_core::types::ids::IssueIndex;

use crate::args::{DueDay, IssueKind, OpenClosed, StateFilter, YesArg};
use crate::cmd::issue::ops as issue_ops;
use crate::cmd::issue::shared::{self, Cx, IssuePatch, MilestonePatch, Outcome};
use crate::cmd::support;
use crate::cmd::support::emit::{Emit, FieldTable, Prepared};
use crate::cmd::support::follow_ups::FollowUps;
use crate::cmd::support::render::Blank;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::value_file::{self, FileArg, Shape};
use crate::global::GlobalOpts;
use crate::output::table::defang_prose_line;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage milestones and list their issues.

Select milestones by title, not ID. Both open and closed milestones are searched.

  gea milestone list -s all
  gea milestone create 1.0 -d 2026-12-31 --description 'first stable release'
  gea milestone create 0.9 -s closed -F notes.md --update-existing
  gea milestone view 1.0
  gea milestone issues 1.0 --kind all
  gea milestone issue add 1.0 12 13 14
  gea milestone close 1.0";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List milestones
    List(ListArgs),
    /// Create a milestone
    Create(CreateArgs),
    /// Change a milestone's title, description or deadline
    Edit(EditArgs),
    /// Close a milestone
    Close(TitleArgs),
    /// Reopen a closed milestone
    Reopen(TitleArgs),
    /// Delete a milestone
    Delete(DeleteArgs),
    /// List the issues in a milestone
    Issues(IssuesArgs),
    /// Show one milestone: its state, due date and progress
    View(ViewArgs),
    /// Put issues or pull requests in a milestone, or take them out
    #[command(subcommand)]
    Issue(IssueCmd),
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    /// Open the milestone in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, Subcommand)]
pub enum IssueCmd {
    /// Put issues or pull requests in a milestone
    Add(MembersArgs),
    /// Take issues or pull requests out of a milestone
    Remove(MembersArgs),
}

#[derive(Debug, ClapArgs)]
pub struct MembersArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    /// Issue or pull request numbers: 42 or '#42'. All are checked before any is changed
    #[arg(
        value_name = "NUMBER",
        required = true,
        num_args = 1..,
        value_parser = crate::args::refusing::<IssueIndex>
    )]
    pub numbers: Vec<IssueIndex>,
}

/// A milestone, by title.
#[derive(Debug, ClapArgs)]
pub struct TitleArgs {
    /// Milestone title
    #[arg(value_name = "TITLE")]
    pub title: String,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Which milestones to show
    #[arg(short = 's', long, value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,

    /// Maximum number of milestones (also settable as --limit)
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Milestone title
    #[arg(value_name = "TITLE")]
    pub title: String,

    /// Due date: YYYY-MM-DD, or an RFC 3339 timestamp whose date is taken as written
    #[arg(short = 'd', long, value_name = "DATE")]
    pub deadline: Option<DueDay>,

    /// What the milestone is for
    #[arg(long, value_name = "TEXT", conflicts_with = "description_file")]
    pub description: Option<String>,

    /// Read the description from a file; '-' reads stdin
    #[arg(short = 'F', long, value_name = "FILE")]
    pub description_file: Option<FileArg>,

    /// Write the description in the editor, starting from what the flags gave
    #[arg(short = 'e', long)]
    pub editor: bool,

    /// Create it open (the default) or already closed
    #[arg(short = 's', long, value_enum, value_name = "STATE")]
    pub state: Option<OpenClosed>,

    /// When a milestone with exactly this title (case included) exists, update it with these
    /// flags instead of refusing
    #[arg(long)]
    pub update_existing: bool,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    /// New title
    #[arg(long = "title", value_name = "TITLE")]
    pub new_title: Option<String>,

    /// New due date: YYYY-MM-DD, or an RFC 3339 timestamp whose date is taken as written
    #[arg(short = 'd', long, value_name = "DATE")]
    pub deadline: Option<DueDay>,

    /// New description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Set the state directly, instead of using close/reopen
    #[arg(short = 's', long, value_enum)]
    pub state: Option<StateFilter>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct IssuesArgs {
    #[command(flatten)]
    pub target: TitleArgs,

    /// Which issues to show
    #[arg(short = 's', long, value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,

    /// Issues, pull requests, or both: a milestone holds either
    #[arg(long, value_enum, default_value_t = IssueKind::Issues)]
    pub kind: IssueKind,

    /// Maximum number of issues (also settable as --limit)
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // `issues` answers with issues; everything else with milestones. The table has to be right
    // before the first request, because bare `--json` is answered without one.
    let table = match &args.command {
        Cmd::Issues(_) | Cmd::Issue(_) => gitea_client::fields::FIELDS_ISSUE,
        Cmd::View(_)
        | Cmd::List(_)
        | Cmd::Create(_)
        | Cmd::Edit(_)
        | Cmd::Close(_)
        | Cmd::Reopen(_)
        | Cmd::Delete(_) => gitea_client::fields::FIELDS_MILESTONE,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Model(table))? else {
        return Ok(());
    };

    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let cx = &mut Cx::in_repo(&rt, globals, emit)?;
        match &args.command {
            Cmd::List(a) => list(cx, globals, a).await,
            Cmd::Create(a) => create(cx, a).await,
            Cmd::Edit(a) => edit(cx, a).await,
            Cmd::Close(a) => set_state(cx, a, OpenClosed::Closed).await,
            Cmd::Reopen(a) => set_state(cx, a, OpenClosed::Open).await,
            Cmd::Delete(a) => delete(cx, a).await,
            Cmd::Issues(a) => issues(cx, globals, a).await,
            Cmd::View(a) => view(cx, a).await,
            Cmd::Issue(IssueCmd::Add(a)) => members(cx, a, Membership::Add).await,
            Cmd::Issue(IssueCmd::Remove(a)) => members(cx, a, Membership::Remove).await,
        }
    })
}

// ---------------------------------------------------------------------------------- list

async fn list(cx: &mut Cx, globals: &GlobalOpts, a: &ListArgs) -> Result<()> {
    let query =
        gitea_client::query::IssueGetMilestonesListQuery::default().with_state(a.state.as_query());
    // Scoped so the borrow of `cx.api` ends before the table is written.
    let support::Fetched { items: milestones, total, window } = {
        let (owner, name) = (cx.owner()?, cx.name()?);
        let ops = cx.api.issue();
        support::fetch(globals, a.limit, ops.get_milestones_list(owner, name, &query), |p| {
            ops.get_milestones_list_page(owner, name, &query, p)
        })
        .await?
    };

    if cx.emit.machine() {
        return cx.emit.json(&milestones);
    }
    let repo = cx.repo()?.clone();
    if milestones.is_empty() {
        let otherwise = format!("no {} milestones in {repo}", a.state.as_query());
        support::note(&cx.term, &window.empty_note(total, otherwise));
    }
    let n = total.unwrap_or(milestones.len() as u64);
    let noun = format!("{} milestone{} in {repo}", a.state.as_query(), support::plural_s(n));
    cx.emit.one(&milestones, |table| {
        if milestones.is_empty() {
            return;
        }
        table.headers(["TITLE", "STATE", "OPEN", "CLOSED", "DUE", "UPDATED"]);
        for m in &milestones {
            table.row([
                Cell::prose(m.title.clone()),
                Cell::name(m.state.to_string()),
                Cell::name(m.open_issues.to_string()),
                Cell::name(m.closed_issues.to_string()),
                Cell::name(support::render::due_date(m.due_on.as_ref(), Blank::EmDash)),
                Cell::name(support::render::ago(m.updated_at.as_ref(), Blank::EmDash)),
            ]);
        }
        table.banner(support::banner(milestones.len(), total, &noun));
    })
}

// -------------------------------------------------------------------------------- create

async fn create(cx: &mut Cx, a: &CreateArgs) -> Result<()> {
    // Gitea does not require titles to be unique, and a second `1.0` makes every later title
    // lookup refuse as ambiguous. So an existing title is refused, or with `--update-existing`
    // updated, and that is settled before the description is read or the editor opens. The
    // title is trimmed first, as Gitea trims it, so ` 1.0 ` is the `1.0` it would become.
    let title = a.title.trim();
    if title.is_empty() {
        return Err(support::usage("a milestone needs a title; give one that is not blank"));
    }
    let existing = support::resolve::milestone_titled_exactly(&cx.api, cx.repo()?, title).await?;
    if let Some(existing) = &existing
        && !a.update_existing
    {
        let slug = cx.repo()?;
        let edit = gitea_core::error::render::command_with(
            "milestone edit",
            &[&existing.title],
            crate::session::instance().as_deref(),
            Some(slug),
        );
        return Err(support::usage(format!(
            "{slug} already has a milestone titled {} (id {}); pass --update-existing to \
             change it, or use `{edit}`",
            crate::output::table::defang_quoted_prose(&existing.title),
            existing.id,
        )));
    }
    let description = create_description(cx, a, existing.as_ref())?;
    let due = a.deadline;
    if let Some(existing) = existing {
        // Only what differs from the milestone as it is: a value it already has is no change.
        // The due date is compared as the server writes it, in its own zone.
        let written = match due {
            Some(_) => shared::due_on_as_written(&existing),
            None => None,
        };
        let patch = MilestonePatch {
            description: description.filter(|d| *d != existing.description),
            state: a.state.filter(|s| existing.state != gitea_model::StateType::from(s.as_str())),
            due_on: due
                .filter(|d| written.as_deref().is_none_or(|w| !d.is_due_on(w)))
                .map(DueDay::on_the_day_form),
            ..MilestonePatch::default()
        };
        if patch.is_empty() {
            // Nothing would change, so nothing was sent: not "Updated".
            let said = format!(
                "Milestone {} already exists, unchanged",
                crate::output::table::defang_quoted_prose(&existing.title)
            );
            return emit_said(cx, &existing, &said);
        }
        let milestone = shared::patch_milestone(cx, &existing, &patch).await?;
        // A server that stores a due date as sent (before 1.25) answers with the one it had:
        // that is no change, and saying "Updated" every time would never settle.
        let only_due = patch.description.is_none() && patch.state.is_none();
        if only_due && milestone.due_on == existing.due_on {
            let said = format!(
                "Milestone {} already exists, unchanged",
                crate::output::table::defang_quoted_prose(&existing.title)
            );
            return emit_said(cx, &milestone, &said);
        }
        return emit(cx, &milestone, "Updated");
    }
    let body = gitea_model::CreateMilestoneOption {
        title: Some(title.to_owned()),
        description,
        // On the day almost everywhere until the `PATCH` below moves it to the day's end in the
        // server's zone, which a create does not: it keeps the instant sent.
        due_on: due.map(DueDay::instant),
        state: a.state.map(|s| gitea_model::StateType::from(s.as_str())),
    };
    let mut milestone = cx.api.issue().create_milestone(cx.owner()?, cx.name()?, &body).await?;
    let mut steps = FollowUps::new(
        format!(
            "milestone {} was created",
            crate::output::table::defang_quoted_prose(&milestone.title)
        ),
        cx.carried.clone(),
    );
    // Kept as sent by the create; moved to the end of its day in the server's zone only by a
    // `PATCH` (1.25 and later). One already there needs none.
    let stored = shared::due_on_as_written(&milestone);
    if let Some(due) = due.filter(|d| stored.as_deref().is_none_or(|w| !d.is_due_on(w))) {
        let retry = steps
            .gea_with("milestone edit", &[&milestone.title])
            .flag_value("-d", &due.to_string());
        let patch =
            MilestonePatch { due_on: Some(due.on_the_day_form()), ..MilestonePatch::default() };
        match shared::patch_milestone(cx, &milestone, &patch).await {
            Ok(patched) => {
                milestone = patched;
                steps.record("set the due date".to_owned(), retry, Ok(()))?;
            }
            Err(e) => {
                steps.record("set the due date".to_owned(), retry, Err(e))?;
            }
        }
    }
    emit(cx, &milestone, "Created")?;
    steps.finish()
}

/// The description `create` sends: `--description` or `-F`, then the editor seeded with it, or
/// with the description of the milestone `--update-existing` changes, so saving the buffer keeps
/// it. An editor that changed nothing of that description sends none.
fn create_description(
    cx: &Cx,
    a: &CreateArgs,
    existing: Option<&Milestone>,
) -> Result<Option<String>> {
    let given = match &a.description_file {
        Some(file) => Some(value_file::read_value("-F/--description-file", file, Shape::Verbatim)?),
        None => a.description.clone(),
    };
    if !a.editor {
        return Ok(given);
    }
    let current = existing.map(|m| m.description.as_str());
    let seed = given.as_deref().or(current).unwrap_or_default();
    let edited = cx.interact.edit(seed, support::Ext::Markdown)?.trim_end().to_owned();
    Ok((given.is_some() || current.is_none_or(|c| c.trim_end() != edited)).then_some(edited))
}

// ---------------------------------------------------------------------- edit, close, reopen

async fn edit(cx: &mut Cx, a: &EditArgs) -> Result<()> {
    let state = a
        .state
        .map(OpenClosed::try_from)
        .transpose()
        .map_err(|_| support::usage("-s/--state on an edit takes open or closed, not all"))?;
    // Trimmed, as Gitea trims it, and refused when blank, before anything is read.
    let new_title = a.new_title.as_deref().map(str::trim);
    if new_title == Some("") {
        return Err(support::usage("--title needs a title that is not blank"));
    }
    let mut patch = MilestonePatch {
        title: new_title.map(str::to_owned),
        description: a.description.clone(),
        state,
        ..MilestonePatch::default()
    };
    if let Some(due) = a.deadline {
        patch.due_on = Some(due.on_the_day_form());
    }
    if patch.is_empty() {
        return Err(support::usage(
            "nothing to change; pass --title, -d/--deadline, --description or -s/--state",
        ));
    }

    let existing =
        support::resolve::milestone_exactly(&cx.api, cx.repo()?, &a.target.title).await?;
    // A title another milestone has exactly would make a second one, as create refuses to.
    if let Some(title) = new_title
        && let Some(other) =
            support::resolve::milestone_titled_exactly(&cx.api, cx.repo()?, title).await?
        && other.id != existing.id
    {
        let slug = cx.repo()?;
        return Err(support::usage(format!(
            "{slug} already has a milestone titled {} (id {}); pick another title",
            crate::output::table::defang_quoted_prose(&other.title),
            other.id
        )));
    }
    let milestone = shared::patch_milestone(cx, &existing, &patch).await?;
    emit(cx, &milestone, "Updated")
}

async fn set_state(cx: &mut Cx, a: &TitleArgs, state: OpenClosed) -> Result<()> {
    let plan = titled(cx, &a.title).await?;
    // A sparse patch: `EditMilestoneOption` would also send `description:""`, erasing it, and
    // `title:""`, which Gitea rejects outright.
    let patch = MilestonePatch { state: Some(state), ..MilestonePatch::default() };
    let verb = match state {
        OpenClosed::Closed => "Closed",
        OpenClosed::Open => "Reopened",
    };
    plan.run(async |existing| {
        let milestone = shared::patch_milestone(cx, &existing, &patch).await?;
        emit(cx, &milestone, verb)
    })
    .await
}

async fn delete(cx: &mut Cx, a: &DeleteArgs) -> Result<()> {
    let plan = titled(cx, &a.target.title).await?;
    let repo = cx.repo()?.to_string();
    plan.confirm(a.yes, |existing| {
        format!(
            "Delete milestone {} from {repo} ({} open, {} closed issue(s) lose it)",
            crate::output::table::defang_quoted_prose(&existing.title),
            existing.open_issues,
            existing.closed_issues
        )
    })?;
    plan.run(async |existing| {
        delete_once(cx, &existing).await?;
        cx.emit.one_text(&existing, |_| {
            format!(
                "Deleted milestone {}\n",
                crate::output::table::defang_quoted_prose(&existing.title)
            )
        })
    })
    .await
}

/// `DELETE /milestones/{id}`, sent exactly once.
///
/// Gitea reads `{id}` as a title when no milestone has that id (`getMilestoneByIDOrName`), so
/// the delete repeated after an answer that was lost — milestone 7 deleted, the reply a `502` —
/// deletes the milestone *titled* `7`. The retry policy would repeat it, as HTTP calls `DELETE`
/// idempotent; this route is not. A lost answer is settled by listing the milestones instead:
/// the id gone is the delete done, and the id still there is the error as it came.
async fn delete_once(cx: &Cx, existing: &Milestone) -> Result<()> {
    let once = gitea_client::Api::new(cx.api.client().once());
    let id = existing.id.to_string();
    let e = match once.issue().delete_milestone(cx.owner()?, cx.name()?, &id).await {
        Ok(()) => return Ok(()),
        Err(e) if !answer_lost(&e) => return Err(e),
        Err(e) => e,
    };
    match support::resolve::milestones(&cx.api, cx.repo()?).await {
        Ok(all) if all.iter().all(|m| m.id != existing.id) => {
            support::note(
                &cx.term,
                &format!(
                    "the answer to the delete was lost ({e}), but milestone {} (id {}) is gone",
                    crate::output::table::defang_quoted_prose(&existing.title),
                    existing.id
                ),
            );
            Ok(())
        }
        Ok(_) => {
            support::note(
                &cx.term,
                &format!(
                    "milestone {} (id {}) is still there",
                    crate::output::table::defang_quoted_prose(&existing.title),
                    existing.id
                ),
            );
            Err(e)
        }
        Err(read) => {
            support::note(
                &cx.term,
                &format!(
                    "whether milestone {} (id {}) was deleted could not be read back ({read}); \
                     check with `gea milestone list -s all` before deleting it again",
                    crate::output::table::defang_quoted_prose(&existing.title),
                    existing.id
                ),
            );
            Err(e)
        }
    }
}

/// Whether `e` leaves a write's outcome unknown: the server failed (`5xx`), or the wait for
/// its answer ran out ([`gitea_core::http::may_have_been_sent`]), so the request may have been
/// carried out with its answer lost. A connection never made sent nothing: its error is the
/// answer.
fn answer_lost(e: &gitea_core::Error) -> bool {
    matches!(&*e.kind, gitea_core::ErrorKind::ServerError { .. })
        || gitea_core::http::may_have_been_sent(e)
}

/// Every milestone named, looked up by its exact title before any is changed: a verb that
/// changes or deletes one does not take `V2` for `v2`.
async fn titled(cx: &Cx, title: &str) -> Result<Plan<Milestone>> {
    Plan::resolve(
        &[title],
        async |title: &&str| support::resolve::milestone_exactly(&cx.api, cx.repo()?, title).await,
        |milestone| milestone.id,
    )
    .await
}

// -------------------------------------------------------------------------------- issues

async fn issues(cx: &mut Cx, globals: &GlobalOpts, a: &IssuesArgs) -> Result<()> {
    // Resolved first, so a mistyped title is "no milestone titled …, it has: …" rather than an
    // empty list that looks like a finished milestone.
    let milestone = support::resolve::milestone(&cx.api, cx.repo()?, &a.target.title).await?;

    // `type=issues` by default, for the same reason as `gea issue list`: this endpoint answers
    // with pull requests too. `milestones` takes the title; the id would also work, but the
    // title is what the `Link` header then echoes, which keeps `--paginate` legible in `--debug`.
    //
    // A title with a comma cannot go in that filter, which is a comma-separated list of titles
    // (and of ids, for a piece no title has): `1.0, beta` would be the milestones `1.0` and
    // ` beta`. Its id does, unless another milestone is titled like that id, since a title is
    // tried first: then its issues are read unfiltered and picked by its id here.
    let id = milestone.id;
    let filter = if !milestone.title.contains(',') {
        Some(milestone.title.clone())
    } else {
        let all = support::resolve::milestones(&cx.api, cx.repo()?).await?;
        let digits = id.to_string();
        all.iter().all(|m| m.title != digits).then_some(digits)
    };
    let scan = filter.is_none();
    let mut query =
        gitea_client::query::IssueListIssuesQuery::default().with_state(a.state.as_query());
    if let Some(filter) = &filter {
        query = query.with_milestones(filter);
    }
    if let Some(kind) = a.kind.as_query() {
        query = query.with_type(kind);
    }
    issue_ops::note_pulls(a.kind, &cx.term);
    let window = support::Window::new(a.limit, globals);
    let listed = cx.api.issue().list_issues(cx.owner()?, cx.name()?, &query).try_filter(|issue| {
        futures::future::ready(!scan || issue.milestone.as_ref().is_some_and(|m| m.id == id))
    });
    let found: Vec<Issue> = window.drain(listed).await?;

    if found.is_empty() && !cx.emit.machine() {
        let (_, many) = a.kind.noun();
        let otherwise = format!(
            "no {} {many} in milestone {}",
            a.state.as_query(),
            crate::output::table::defang_quoted_prose(&milestone.title)
        );
        support::note(&cx.term, &window.empty_note(None, otherwise));
    }
    let term = *cx.emit.term();
    let kind = a.kind;
    cx.emit.one(&found, |table| {
        if found.is_empty() {
            return;
        }
        issue_ops::issue_rows(table, &found, &term, kind);
        // The milestone's own counters, which is the number people are after: "2 of 5 done".
        table.banner(format!(
            "Milestone {}: {} open, {} closed, due {}",
            crate::output::table::defang_quoted_prose(&milestone.title),
            milestone.open_issues,
            milestone.closed_issues,
            support::render::due_date(milestone.due_on.as_ref(), Blank::EmDash)
        ));
    })
}

// ---------------------------------------------------------------------------------- view

async fn view(cx: &mut Cx, a: &ViewArgs) -> Result<()> {
    let m = support::resolve::milestone(&cx.api, cx.repo()?, &a.target.title).await?;
    let url = cx.web.clone().repo(cx.repo()?)?.segment("milestone")?.segment(&m.id.to_string())?;
    if a.web {
        return cx.interact.open(&url);
    }
    let total = m.open_issues + m.closed_issues;
    // Of everything in it, how much is done: the question a milestone exists to answer.
    let progress = match u64::try_from(total) {
        Ok(total) if total > 0 => {
            let closed = u64::try_from(m.closed_issues).unwrap_or(0);
            format!("{}% ({} of {total} closed)", closed * 100 / total, m.closed_issues)
        }
        Ok(_) | Err(_) => Blank::EmDash.as_str().to_owned(),
    };
    let description = if m.description.trim().is_empty() {
        Blank::EmDash.as_str().to_owned()
    } else {
        support::render::markdown(&cx.term, &m.description).trim_end().to_owned()
    };
    let rows = [
        ("Title", Cell::prose(m.title.clone())),
        ("State", Cell::name(m.state.to_string())),
        ("Due", Cell::name(support::render::due_date(m.due_on.as_ref(), Blank::EmDash))),
        ("Open", Cell::name(m.open_issues.to_string())),
        ("Closed", Cell::name(m.closed_issues.to_string())),
        ("Progress", Cell::name(progress)),
        // Rendered markdown: defanged by `markdown`, and styled.
        ("Description", Cell::drawn(description)),
        ("URL", Cell::name(url.to_string())),
    ];
    let rows = rows.into_iter().map(|(label, value)| (label.to_owned(), value)).collect();
    cx.emit.detail(support::to_value(&m)?, rows)
}

// ---------------------------------------------------------------------- issue add, remove

/// Whether `milestone issue` puts issues in or takes them out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Membership {
    Add,
    Remove,
}

/// Put every number in the milestone, or take it out, each checked first. Pull requests are
/// welcome: a milestone holds both. One already where it was asked to be is no write, and its
/// line says so. Neither direction asks for `--yes`: each is undone by the other.
async fn members(cx: &mut Cx, a: &MembersArgs, change: Membership) -> Result<()> {
    let milestone = support::resolve::milestone(&cx.api, cx.repo()?, &a.target.title).await?;
    let slug = cx.repo()?.clone();
    let api = &cx.api;
    let plan = Plan::resolve(
        &a.numbers,
        async |n: &IssueIndex| shared::get_issue(api, &slug, *n).await,
        |issue| issue.number,
    )
    .await?;
    let (id, title) = (milestone.id, &milestone.title);
    let emit = &mut cx.emit;
    plan.run(async |issue| {
        let inside = issue.milestone.as_ref().is_some_and(|m| m.id == id);
        let wanted = match (change, inside) {
            (Membership::Add, true) | (Membership::Remove, false) => None,
            (Membership::Add, false) => Some(id.get()),
            // 0 is Gitea's "no milestone".
            (Membership::Remove, true) => Some(0),
        };
        let outcome = match wanted {
            None => Outcome::already(issue),
            Some(milestone) => {
                let before = issue.milestone.as_ref().map_or(0, |m| m.id.get());
                let patch = IssuePatch { milestone: Some(milestone), ..IssuePatch::default() };
                let answered = shared::patch_issue(api, &slug, issue.number, &patch).await?;
                settled(&answered, milestone, before)?;
                Outcome::changed(answered)
            }
        };
        emit.one_text(&outcome, |_| {
            let Issue { number, title: issue_title, .. } = &outcome.issue;
            let name = defang_prose_line(issue_title);
            match (change, outcome.changed) {
                (Membership::Add, true) => {
                    format!(
                        "Added #{number} ({name}) to milestone {}\n",
                        crate::output::table::defang_quoted_prose(title)
                    )
                }
                (Membership::Add, false) => {
                    format!(
                        "#{number} ({name}) is already in milestone {}\n",
                        crate::output::table::defang_quoted_prose(title)
                    )
                }
                (Membership::Remove, true) => {
                    format!(
                        "Removed #{number} ({name}) from milestone {}\n",
                        crate::output::table::defang_quoted_prose(title)
                    )
                }
                (Membership::Remove, false) => {
                    format!(
                        "#{number} ({name}) is not in milestone {}\n",
                        crate::output::table::defang_quoted_prose(title)
                    )
                }
            }
        })
    })
    .await
}

// ------------------------------------------------------------------------------- helpers

/// Whether `answered`, the issue as the milestone change of it was answered, is in milestone
/// `wanted` (`0`: none), having been in `before`. Gitea answers a change by an issue's author
/// who may not write to the repository with a success, the milestone left where it was; and in
/// a third milestone the issue is where somebody else put it at the same time. Either is an
/// error naming it.
fn settled(answered: &Issue, wanted: i64, before: i64) -> Result<()> {
    let now = answered.milestone.as_ref().map_or(0, |m| m.id.get());
    if now == wanted {
        return Ok(());
    }
    let number = answered.number;
    let message = if now == before {
        "the server left its milestone as it was: changing it needs write access to the \
         repository"
            .to_owned()
    } else {
        let there = answered.milestone.as_ref().map_or("no milestone".to_owned(), |m| {
            format!("milestone {}", crate::output::table::defang_quoted_prose(&m.title))
        });
        format!("it is now in {there}: somebody else changed its milestone at the same time")
    };
    Err(gitea_core::Error::new(gitea_core::ErrorKind::StateConflict {
        resource: Some(format!("issue #{number}")),
        state: Some("not moved".to_owned()),
        server_message: message,
    }))
}

fn emit(cx: &mut Cx, milestone: &Milestone, verb: &str) -> Result<()> {
    emit_said(
        cx,
        milestone,
        &format!(
            "{verb} milestone {}",
            crate::output::table::defang_quoted_prose(&milestone.title)
        ),
    )
}

/// `milestone`, said for a person as `said` and its state and due date.
fn emit_said(cx: &mut Cx, milestone: &Milestone, said: &str) -> Result<()> {
    cx.emit.one_text(milestone, |_| {
        format!(
            "{said} ({}, due {})\n",
            milestone.state,
            support::render::due_date(milestone.due_on.as_ref(), Blank::EmDash)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::Term;
    use crate::output::capture::Buffer;
    use gitea_core::http::transport::Canned;
    use gitea_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use gitea_core::types::RepoSlug;
    use std::sync::Arc;

    macro_rules! method {
        ($name:literal) => {
            $name.parse().expect("a valid HTTP method")
        };
    }

    fn cx(
        fake: Arc<FakeTransport>,
        buf: &Buffer,
        globals: &GlobalOpts,
        term: Term,
        table: &'static [gitea_client::meta_types::FieldSpec],
    ) -> Cx {
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .expect("a well-formed base URL");
        let api = gitea_client::Api::new(client);
        Cx::for_test(api, Some(RepoSlug::new("perf3ct", "gea")), term, globals, table, buf)
    }

    fn text(buf: &Buffer) -> String {
        buf.text()
    }

    const MILESTONES: &str = r#"[
        {"id": 7, "title": "1.0", "state": "open", "open_issues": 2, "closed_issues": 3,
         "due_on": "2026-12-31T00:00:00Z", "description": "first stable release"},
        {"id": 8, "title": "2.0", "state": "open", "open_issues": 0, "closed_issues": 0}
    ]"#;

    fn with_milestones() -> FakeTransport {
        FakeTransport::new()
            .on(
                method!("GET"),
                "/api/v1/settings/api",
                Canned::json(200, r#"{"max_response_items":50}"#),
            )
            .on_sequence(
                method!("GET"),
                "/api/v1/repos/perf3ct/gea/milestones",
                Vec::from([Canned::json(200, MILESTONES), Canned::json(200, "[]")]),
            )
    }

    /// The whole reason this group exists: **a title on the command line becomes an id in the
    /// path.** Bug this prevents: sending the title as `{id}` (a 404, or worse a match against a
    /// numeric title), or requiring users to know that `1.0` is milestone 7.
    #[tokio::test]
    async fn a_title_is_resolved_to_the_id_the_route_wants() {
        let fake = Arc::new(with_milestones().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/gea/milestones/8",
            Canned::json(200, r#"{"id":8,"title":"2.0","state":"closed"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake.clone(), &buf, &globals, Term::piped(), gitea_client::fields::FIELDS_MILESTONE);
        set_state(&mut cx, &TitleArgs { title: "2.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap();

        let patch = fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/gea/milestones/8");
        assert_eq!(patch.len(), 1, "the id came from the lookup, not from the title");
        // Only the state: `EditMilestoneOption` would also send `description:""`, erasing it.
        assert_eq!(patch[0].body_str(), r#"{"state":"closed"}"#);
        // And the lookup asked for every state, so closing a closed milestone still finds it.
        let lookup = fake
            .calls()
            .into_iter()
            .find(|c| c.path == "/api/v1/repos/perf3ct/gea/milestones")
            .expect("the lookup");
        assert!(lookup.query.contains("state=all"), "{}", lookup.query);
        assert_eq!(text(&buf), "Closed milestone \"2.0\" (closed, due —)\n");
    }

    /// Bug this prevents: `milestone close 1.0` on Gitea 1.26 erasing its due date, because that
    /// version sets the due date from every `PATCH` and one without `due_on` clears it; and, on
    /// 28, which keeps it, sending it again anyway, which moves it on a server whose display zone
    /// is not its process zone. The `PATCH` leaves it out; an answer without it (1.26) is
    /// followed by one that sends it back as the server wrote it.
    #[tokio::test]
    async fn a_patch_that_leaves_the_due_date_alone_sends_it_only_where_it_was_cleared() {
        // `MILESTONES` lists 1.0 due 2026-12-31T00:00:00Z.
        let echoing = |keeps: bool| {
            move |call: &gitea_core::http::transport::RecordedCall| {
                let sent: serde_json::Value = serde_json::from_str(&call.body_str()).unwrap();
                let due = match (sent.get("due_on").cloned(), keeps) {
                    (Some(due), _) => due,
                    // 28 keeps what the patch leaves out; 1.26 clears it.
                    (None, true) => serde_json::json!("2026-12-31T00:00:00Z"),
                    (None, false) => serde_json::Value::Null,
                };
                Canned::json(
                    200,
                    serde_json::json!({"id": 7, "title": "1.0", "state": "closed", "due_on": due})
                        .to_string(),
                )
            }
        };
        for (keeps, bodies) in [
            (true, vec![serde_json::json!({"state": "closed"})]),
            (
                false,
                vec![
                    serde_json::json!({"state": "closed"}),
                    serde_json::json!({"due_on": "2026-12-31T00:00:00+00:00"}),
                ],
            ),
        ] {
            let now = r#"{"id":7,"title":"1.0","state":"open","due_on":"2026-12-31T00:00:00Z"}"#;
            let fake = Arc::new(
                with_milestones()
                    .on(
                        method!("GET"),
                        "/api/v1/repos/perf3ct/gea/milestones/7",
                        Canned::json(200, now),
                    )
                    .on_fn(
                        method!("PATCH"),
                        "/api/v1/repos/perf3ct/gea/milestones/7",
                        echoing(keeps),
                    ),
            );
            let buf = Buffer::default();
            let globals = GlobalOpts::default();
            let mut cx = cx(
                fake.clone(),
                &buf,
                &globals,
                Term::piped(),
                gitea_client::fields::FIELDS_MILESTONE,
            );
            set_state(&mut cx, &TitleArgs { title: "1.0".to_owned() }, OpenClosed::Closed)
                .await
                .unwrap();
            let sent: Vec<serde_json::Value> = fake
                .calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/gea/milestones/7")
                .iter()
                .map(|c| serde_json::from_str(&c.body_str()).unwrap())
                .collect();
            assert_eq!(sent, bodies, "keeps: {keeps}");
            assert!(text(&buf).contains("due 2026-12-31"), "{}", text(&buf));
        }
    }

    /// Bug this prevents: `milestone close` putting back a due date somebody else cleared since
    /// it was listed, on a server that keeps what a `PATCH` leaves out. The due date is read by
    /// id right before the `PATCH`; one gone already is not restored.
    #[tokio::test]
    async fn a_due_date_cleared_by_somebody_else_is_not_put_back() {
        let cleared = r#"{"id":7,"title":"1.0","state":"open","due_on":null}"#;
        let fake = Arc::new(
            with_milestones()
                .on(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/milestones/7",
                    Canned::json(200, cleared),
                )
                .on(
                    method!("PATCH"),
                    "/api/v1/repos/perf3ct/gea/milestones/7",
                    Canned::json(200, r#"{"id":7,"title":"1.0","state":"closed","due_on":null}"#),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake.clone(), &buf, &globals, Term::piped(), gitea_client::fields::FIELDS_MILESTONE);
        set_state(&mut cx, &TitleArgs { title: "1.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap();
        let patches = fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/gea/milestones/7");
        assert_eq!(patches.len(), 1, "nothing put back");
    }

    /// Bug this prevents: `milestone close 2.0` (id 8), deleted meanwhile, reporting success:
    /// Gitea 28 reads the `{id}` of `PATCH /milestones/8` as a title when no milestone has that
    /// id, and closes a milestone titled `8` instead. Its answer is another milestone's: refused,
    /// saying which one the change went to.
    #[tokio::test]
    async fn a_patch_answered_by_another_milestone_is_refused() {
        let fake = Arc::new(with_milestones().on(
            method!("PATCH"),
            "/api/v1/repos/perf3ct/gea/milestones/8",
            Canned::json(200, r#"{"id":12,"title":"8","state":"closed"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake.clone(), &buf, &globals, Term::piped(), gitea_client::fields::FIELDS_MILESTONE);
        let e = set_state(&mut cx, &TitleArgs { title: "2.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap_err();
        let said = match e.kind() {
            gitea_core::ErrorKind::StateConflict { server_message, .. } => server_message.clone(),
            _ => panic!("{e:?}"),
        };
        assert!(said.contains("milestone \"8\" (id 12)"), "{said}");
        assert!(!text(&buf).contains("Closed"), "{}", text(&buf));
    }

    /// Bug this prevents: `create 1.0 --update-existing -e` opening a blank buffer, so saving it
    /// erased the milestone's description. The editor starts from it, and an untouched buffer
    /// changes nothing.
    #[tokio::test]
    async fn update_existing_edits_the_current_description() {
        let fake = Arc::new(with_milestones());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake.clone(), &buf, &globals, Term::piped(), gitea_client::fields::FIELDS_MILESTONE);
        let a = CreateArgs {
            title: "1.0".to_owned(),
            deadline: None,
            description: None,
            description_file: None,
            editor: true,
            state: None,
            update_existing: true,
        };
        create(&mut cx, &a).await.unwrap();
        assert!(
            fake.calls_to(&method!("PATCH"), "/api/v1/repos/perf3ct/gea/milestones/7").is_empty()
        );
        assert!(text(&buf).contains("unchanged"), "{}", text(&buf));
    }

    /// Bug this prevents: resolving an ambiguous title to whichever milestone the server
    /// listed first. Gitea does not enforce unique titles — creating `1.0` twice succeeds —
    /// so "pick the first" would close, edit or delete the wrong milestone and report success.
    #[tokio::test]
    async fn two_milestones_with_one_title_are_refused_rather_than_guessed() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/gea/milestones",
                    Vec::from([
                        Canned::json(
                            200,
                            r#"[{"id":7,"title":"1.0","state":"open"},
                                {"id":8,"title":"1.0","state":"open"}]"#,
                        ),
                        Canned::json(200, "[]"),
                    ]),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake.clone(), &buf, &globals, Term::piped(), gitea_client::fields::FIELDS_MILESTONE);
        let e = set_state(&mut cx, &TitleArgs { title: "1.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("ids 7, 8"), "{e}");
        assert!(
            fake.calls().iter().all(|c| c.method.as_str() != "PATCH"),
            "nothing is changed while the title is ambiguous"
        );
    }

    /// [`cx`], over a client that retries what its policy lets it, with no wait between tries.
    fn retrying_cx(fake: Arc<FakeTransport>, buf: &Buffer, globals: &GlobalOpts) -> Cx {
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy {
                base: std::time::Duration::ZERO,
                jitter: 0.0,
                ..RetryPolicy::default()
            })
            .build()
            .expect("a well-formed base URL");
        let api = gitea_client::Api::new(client);
        let table = gitea_client::fields::FIELDS_MILESTONE;
        Cx::for_test(api, Some(RepoSlug::new("perf3ct", "gea")), Term::piped(), globals, table, buf)
    }

    /// Milestones `1.0` (7) and `2.0` (8), and after `deleted` first-page reads, only `2.0`.
    fn milestones_then(deleted: usize, delete: Vec<Canned>) -> FakeTransport {
        let reads = std::sync::atomic::AtomicUsize::new(0);
        FakeTransport::new()
            .on(
                method!("GET"),
                "/api/v1/settings/api",
                Canned::json(200, r#"{"max_response_items":50}"#),
            )
            .on_fn(method!("GET"), "/api/v1/repos/perf3ct/gea/milestones", move |call| {
                if call.query_param("page").is_some_and(|p| p != "1") {
                    return Canned::json(200, "[]");
                }
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n < deleted {
                    Canned::json(200, MILESTONES)
                } else {
                    Canned::json(200, r#"[{"id":8,"title":"2.0","state":"open"}]"#)
                }
            })
            .on_sequence(method!("DELETE"), "/api/v1/repos/perf3ct/gea/milestones/7", delete)
    }

    fn delete_args(title: &str) -> DeleteArgs {
        DeleteArgs {
            target: TitleArgs { title: title.to_owned() },
            yes: crate::args::YesArg { yes: true },
        }
    }

    /// Bug this prevents: `DELETE /milestones/7` retried after a `502` that came after the
    /// delete, so the retry reached Gitea's fallback from an id to a title and deleted the
    /// milestone titled `7`. The delete is sent once, and the milestone gone from the list is
    /// the delete done.
    #[tokio::test]
    async fn a_delete_whose_answer_was_lost_is_sent_once_and_settled_by_listing() {
        let fake = Arc::new(milestones_then(1, vec![Canned::new(502), Canned::new(204)]));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = retrying_cx(fake.clone(), &buf, &globals);
        delete(&mut cx, &delete_args("1.0")).await.unwrap();
        let deletes = fake.calls_to(&method!("DELETE"), "/api/v1/repos/perf3ct/gea/milestones/7");
        assert_eq!(deletes.len(), 1, "a DELETE by id-or-title is never repeated");
        assert_eq!(text(&buf), "Deleted milestone \"1.0\"\n");
    }

    /// The other half: the milestone still listed after a lost answer was not deleted, and the
    /// server's failure is the answer, with the delete still sent once.
    #[tokio::test]
    async fn a_delete_that_failed_and_left_the_milestone_is_an_error() {
        let fake = Arc::new(milestones_then(2, vec![Canned::new(502), Canned::new(204)]));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = retrying_cx(fake.clone(), &buf, &globals);
        let e = delete(&mut cx, &delete_args("1.0")).await.unwrap_err();
        assert!(matches!(*e.kind, gitea_core::ErrorKind::ServerError { .. }), "{e:?}");
        let deletes = fake.calls_to(&method!("DELETE"), "/api/v1/repos/perf3ct/gea/milestones/7");
        assert_eq!(deletes.len(), 1);
        assert_eq!(text(&buf), "");
    }

    /// Bug this prevents: `milestone delete v2 --yes` run a second time deleting `V2`, which a
    /// case-blind lookup found. Every verb that changes or deletes a milestone wants the title
    /// exactly, and points at the one differing only in case.
    #[tokio::test]
    async fn a_title_differing_only_in_case_is_refused_by_the_verbs_that_change_one() {
        for verb in ["delete", "close", "edit"] {
            let fake = Arc::new(
                FakeTransport::new()
                    .on(
                        method!("GET"),
                        "/api/v1/settings/api",
                        Canned::json(200, r#"{"max_response_items":50}"#),
                    )
                    .on_sequence(
                        method!("GET"),
                        "/api/v1/repos/perf3ct/gea/milestones",
                        Vec::from([
                            Canned::json(200, r#"[{"id":7,"title":"V2","state":"open"}]"#),
                            Canned::json(200, "[]"),
                        ]),
                    ),
            );
            let buf = Buffer::default();
            let globals = GlobalOpts::default();
            let mut cx = cx(
                fake.clone(),
                &buf,
                &globals,
                Term::piped(),
                gitea_client::fields::FIELDS_MILESTONE,
            );
            let title = TitleArgs { title: "v2".to_owned() };
            let e = match verb {
                "delete" => delete(&mut cx, &delete_args("v2")).await,
                "close" => set_state(&mut cx, &title, OpenClosed::Closed).await,
                _ => {
                    let a = EditArgs {
                        target: title,
                        new_title: None,
                        deadline: None,
                        description: Some("x".to_owned()),
                        state: None,
                    };
                    edit(&mut cx, &a).await
                }
            }
            .unwrap_err();
            assert_eq!(e.exit_code(), 2, "{verb}");
            assert!(e.to_string().contains(r#"did you mean "V2"?"#), "{verb}: {e}");
            assert!(
                fake.calls().iter().all(|c| c.method.as_str() == "GET"),
                "{verb}: nothing is changed"
            );
        }
    }

    /// A refused connection sent nothing: the delete's error is returned as it is, with no
    /// listing to settle it; a wait for the answer that ran out, or a `5xx`, may hide a delete
    /// that was done.
    #[test]
    fn only_an_answer_that_may_have_been_lost_is_settled_by_listing() {
        use gitea_core::error::Phase;
        let err = |kind| gitea_core::Error::new(kind);
        let connect = || {
            err(gitea_core::ErrorKind::Connect {
                host: "h".into(),
                port: 443,
                cause: "x".into(),
                scheme: "https".into(),
            })
        };
        // A connection that never opened sent nothing.
        assert!(!answer_lost(&connect().unsent()));
        // One closed or reset once open, before the answer, may hide a delete that was done.
        assert!(answer_lost(&connect()));
        let waited = err(gitea_core::ErrorKind::Timeout {
            host: "h".into(),
            after: std::time::Duration::from_secs(1),
            phase: Phase::Headers,
        });
        assert!(answer_lost(&waited));
        let failed =
            err(gitea_core::ErrorKind::ServerError { status: 502, server_message: String::new() });
        assert!(answer_lost(&failed));
    }

    #[tokio::test]
    async fn an_unknown_title_lists_the_titles_that_exist() {
        let fake = Arc::new(with_milestones());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake, &buf, &globals, Term::piped(), gitea_client::fields::FIELDS_MILESTONE);
        let e = set_state(&mut cx, &TitleArgs { title: "3.0".to_owned() }, OpenClosed::Closed)
            .await
            .unwrap_err();
        // Exit 2: the argument was wrong, and nothing reached the server — so this must not
        // render as "the server rejected the values in this request".
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("1.0, 2.0"), "{e}");
    }

    #[tokio::test]
    async fn list_renders_progress_counters() {
        let fake = Arc::new(with_milestones());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake, &buf, &globals, Term::tty(90), gitea_client::fields::FIELDS_MILESTONE);
        let args = ListArgs { state: StateFilter::Open, limit: None };
        list(&mut cx, &globals, &args).await.unwrap();
        insta::assert_snapshot!("list_human", text(&buf));
    }

    #[tokio::test]
    async fn list_json_uses_the_api_field_names() {
        let fake = Arc::new(with_milestones());
        let buf = Buffer::default();
        let globals = GlobalOpts {
            json: Some("title,open_issues,closed_issues".to_owned()),
            ..GlobalOpts::default()
        };
        let mut cx =
            cx(fake, &buf, &globals, Term::piped(), gitea_client::fields::FIELDS_MILESTONE);
        let args = ListArgs { state: StateFilter::Open, limit: None };
        list(&mut cx, &globals, &args).await.unwrap();
        insta::assert_snapshot!("list_json", text(&buf));
    }

    /// `issues` must send the milestone *and* `type=issues`; without the latter it lists pull
    /// requests attached to the milestone as well.
    #[tokio::test]
    async fn milestone_issues_filters_by_title_and_excludes_pull_requests() {
        let fake = Arc::new(with_milestones().on_sequence(
            method!("GET"),
            "/api/v1/repos/perf3ct/gea/issues",
            Vec::from([
                Canned::json(
                    200,
                    r#"[{"id":1,"number":42,"title":"It broke","state":"open","milestone":{"id":7,"title":"1.0"}}]"#,
                ),
                Canned::json(200, "[]"),
            ]),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake.clone(), &buf, &globals, Term::tty(90), gitea_client::fields::FIELDS_ISSUE);
        let args = IssuesArgs {
            target: TitleArgs { title: "1.0".to_owned() },
            state: StateFilter::Open,
            kind: IssueKind::Issues,
            limit: None,
        };
        issues(&mut cx, &globals, &args).await.unwrap();

        let call = fake
            .calls()
            .into_iter()
            .find(|c| c.path == "/api/v1/repos/perf3ct/gea/issues")
            .expect("the issue list request");
        assert!(call.query.contains("milestones=1.0"), "{}", call.query);
        assert!(call.query.contains("type=issues"), "{}", call.query);
        insta::assert_snapshot!("issues_human", text(&buf));
    }

    #[tokio::test]
    async fn edit_with_no_flags_is_a_usage_error_before_any_request() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx =
            cx(fake.clone(), &buf, &globals, Term::piped(), gitea_client::fields::FIELDS_MILESTONE);
        let args = EditArgs {
            target: TitleArgs { title: "1.0".to_owned() },
            new_title: None,
            deadline: None,
            description: None,
            state: None,
        };
        assert_eq!(edit(&mut cx, &args).await.unwrap_err().exit_code(), 2);
        assert_eq!(fake.call_count(), 0);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const MILESTONES: &str = r#"[
        {"id": 7, "title": "1.0", "state": "open", "open_issues": 2, "closed_issues": 3,
         "due_on": "2026-12-31T00:00:00Z", "description": "first stable release"},
        {"id": 8, "title": "2.0", "state": "open", "open_issues": 0, "closed_issues": 0}
    ]"#;
    const ONE: &str = r#"{"id": 7, "title": "1.0", "state": "closed", "open_issues": 2,
        "closed_issues": 3, "due_on": "2026-12-31T00:00:00Z"}"#;
    const ISSUES: &str = r#"[{"id": 942, "number": 42, "title": "It broke", "state": "open",
        "labels": [{"id": 4, "name": "bug", "color": "e11d21"}]}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/milestones", t::one_page(MILESTONES));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/milestones", t::one_page("[]"));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/milestones", Canned::json(201, ONE));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/milestones/7", Canned::json(200, ONE));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/milestones/7", Canned::json(200, ONE));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/milestones/7", t::empty());
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/issues", |call| {
            match call.query_param("milestones") {
                Some("1.0") => t::one_page(ISSUES),
                _ => t::one_page("[]"),
            }
        });

        let runs: [&[&str]; 30] = [
            &["milestone", "list"],
            &["milestone", "list", "--json", "title,open_issues"],
            &["milestone", "list", "--jq", ".[].title"],
            &["milestone", "list", "--json"],
            &["milestone", "list", "-R", "o/empty"],
            &["milestone", "list", "-R", "o/empty", "--json", "title"],
            &["milestone", "create", "3.0"],
            &["milestone", "create", "3.0", "--json", "id,title"],
            &["milestone", "create", "3.0", "--jq", ".due_on"],
            &["milestone", "create", "1.0"],
            &["milestone", "create", "1.0", "--update-existing", "-s", "closed"],
            &["milestone", "create", "1.0", "--update-existing"],
            &["milestone", "create", "1.0", "--update-existing", "-s", "open"],
            &["milestone", "edit", "1.0", "--description", "x"],
            &["milestone", "edit", "1.0", "--description", "x", "--json", "state"],
            &["milestone", "close", "1.0"],
            &["milestone", "close", "1.0", "--json", "state"],
            &["milestone", "close", "1.0", "--jq", ".state"],
            &["milestone", "reopen", "1.0"],
            &["milestone", "reopen", "1.0", "--json", "title"],
            &["milestone", "delete", "1.0", "--yes"],
            &["milestone", "delete", "1.0", "--yes", "--json", "title"],
            &["milestone", "delete", "1.0", "--yes", "--jq", ".id"],
            &["milestone", "delete", "1.0", "--json"],
            &["milestone", "issues", "1.0"],
            &["milestone", "issues", "1.0", "--json", "number,title"],
            &["milestone", "issues", "1.0", "--jq", ".[].number"],
            &["milestone", "issues", "1.0", "--json"],
            &["milestone", "issues", "2.0"],
            &["milestone", "issues", "2.0", "--json", "number"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }

    mod members {
        use std::sync::Arc;

        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing as t;

        const ISSUES: &str = "/api/v1/repos/o/r/issues";

        /// Milestone `1.0` (7) with 2 open and 3 closed, due 2026-12-31. Issue 1 is in it, issue
        /// 2 is in none, 3 is a pull request in none, 4 is missing.
        fn forge() -> Arc<FakeTransport> {
            Arc::new(fake())
        }

        fn fake() -> FakeTransport {
            let issue = |n: i64, extra: &str| {
                Canned::json(
                    200,
                    format!(r#"{{"number":{n},"title":"t{n}","state":"open"{extra}}}"#),
                )
            };
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/repos/o/r/milestones",
                t::one_page(
                    r#"[{"id":7,"title":"1.0","state":"open","open_issues":2,"closed_issues":3,"due_on":"2026-12-31T23:59:59Z","description":"first **stable** release"}]"#,
                ),
            );
            let fake = t::on(
                fake,
                "GET",
                &format!("{ISSUES}/1"),
                issue(1, r#","milestone":{"id":7,"title":"1.0"}"#),
            );
            let fake = t::on(fake, "GET", &format!("{ISSUES}/2"), issue(2, ""));
            let fake =
                t::on(fake, "GET", &format!("{ISSUES}/3"), issue(3, r#","pull_request":{}"#));
            let fake = t::on(
                fake,
                "GET",
                &format!("{ISSUES}/4"),
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            );
            let fake = t::on(fake, "GET", ISSUES, t::one_page("[]"));
            let mut fake = fake;
            for n in 1..=3 {
                // As Gitea answers: the issue in the milestone the patch asked for.
                fake = t::on_fn(fake, "PATCH", &format!("{ISSUES}/{n}"), move |call| {
                    let sent: serde_json::Value = serde_json::from_str(&call.body_str()).unwrap();
                    let milestone = match sent["milestone"].as_i64() {
                        Some(7) => r#","milestone":{"id":7,"title":"1.0"}"#,
                        _ => "",
                    };
                    Canned::json(
                        200,
                        format!(r#"{{"number":{n},"title":"t{n}","state":"open"{milestone}}}"#),
                    )
                });
            }
            fake
        }

        fn patches(fake: &FakeTransport) -> Vec<(String, String)> {
            fake.calls()
                .into_iter()
                .filter(|c| c.method.as_str() == "PATCH")
                .map(|c| (c.path.clone(), c.body_str()))
                .collect()
        }

        /// Bug this prevents: a description typed into the editor and then thrown away by the
        /// title clash. The clash is refused before the editor opens.
        #[test]
        fn a_title_clash_is_refused_before_the_editor_opens() {
            let (result, _) = t::run_captured(
                &["milestone", "create", "1.0", "-e", "-R", "o/r"],
                forge(),
                t::checkout,
            );
            let e = result.unwrap_err().to_string();
            assert!(e.contains("--update-existing"), "{e}");
        }

        /// Bug this prevents: `create beta --update-existing` changing the milestone `Beta`, or
        /// `create beta` refused over it. Whether the title exists is asked exactly; a title
        /// differing only in case is a new milestone.
        #[test]
        fn a_title_differing_only_in_case_is_a_new_milestone() {
            for extra in [&[][..], &["--update-existing"][..]] {
                let fake = t::on(
                    t::transport(),
                    "GET",
                    "/api/v1/repos/o/r/milestones",
                    t::one_page(r#"[{"id":7,"title":"Beta","state":"open"}]"#),
                );
                let fake = Arc::new(t::on(
                    fake,
                    "POST",
                    "/api/v1/repos/o/r/milestones",
                    Canned::json(201, r#"{"id":9,"title":"beta","state":"open"}"#),
                ));
                let mut argv = vec!["milestone", "create", "beta", "-R", "o/r"];
                argv.extend_from_slice(extra);
                let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
                result.unwrap();
                let posts = t::calls(&fake, "POST", "/api/v1/repos/o/r/milestones");
                assert_eq!(posts.len(), 1, "{argv:?}");
                assert!(t::calls(&fake, "PATCH", "/api/v1/repos/o/r/milestones/7").is_empty());
            }
        }

        /// Bug this prevents: `create ' Beta '` taken as a new title beside `Beta`, which Gitea
        /// then stores trimmed, as a second `Beta`. The title is trimmed before it is looked up
        /// and before it is sent, as Gitea trims it.
        #[test]
        fn the_title_is_trimmed_before_the_lookup_and_the_create() {
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/repos/o/r/milestones",
                t::one_page(r#"[{"id":7,"title":"Beta","state":"open"}]"#),
            );
            let fake = Arc::new(t::on(
                fake,
                "POST",
                "/api/v1/repos/o/r/milestones",
                Canned::json(201, r#"{"id":9,"title":"Gamma","state":"open"}"#),
            ));
            let (result, _) = t::run_captured(
                &["milestone", "create", " Beta ", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            let e = result.unwrap_err().to_string();
            assert!(e.contains("--update-existing"), "{e}");
            let (result, _) = t::run_captured(
                &["milestone", "create", " Gamma ", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            let sent = t::body(&fake, "POST", "/api/v1/repos/o/r/milestones");
            assert_eq!(sent["title"], "Gamma", "{sent}");
        }

        /// Bug this prevents: `milestone edit Beta --title ' 1.0 '` making a second `1.0`, which
        /// every later title lookup refuses as ambiguous, or `--title ' '` sending a blank one.
        /// The new title is trimmed, a blank one refused, and one another milestone already
        /// has refused, as create refuses it; nothing is sent.
        #[test]
        fn an_edited_title_is_trimmed_and_refused_when_blank_or_taken() {
            let listing =
                r#"[{"id":7,"title":"Beta","state":"open"},{"id":8,"title":"1.0","state":"open"}]"#;
            let routes = || {
                let fake = t::on(
                    t::transport(),
                    "GET",
                    "/api/v1/repos/o/r/milestones",
                    t::one_page(listing),
                );
                Arc::new(t::on(
                    fake,
                    "PATCH",
                    "/api/v1/repos/o/r/milestones/7",
                    Canned::json(200, r#"{"id":7,"title":"Gamma","state":"open"}"#),
                ))
            };
            for title in [" 1.0 ", "  "] {
                let fake = routes();
                let argv = ["milestone", "edit", "Beta", "--title", title, "-R", "o/r"];
                let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
                assert_eq!(result.unwrap_err().exit_code(), 2, "{title:?}");
                assert!(t::calls(&fake, "PATCH", "/api/v1/repos/o/r/milestones/7").is_empty());
            }
            let fake = routes();
            let argv = ["milestone", "edit", "Beta", "--title", " Gamma ", "-R", "o/r"];
            let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
            result.unwrap();
            let sent = t::body(&fake, "PATCH", "/api/v1/repos/o/r/milestones/7");
            assert_eq!(sent["title"], "Gamma", "{sent}");
            // Only the case changes: the milestone keeps its own title, which is not another's.
            let fake = routes();
            let argv = ["milestone", "edit", "Beta", "--title", "BETA", "-R", "o/r"];
            let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
            result.unwrap();
        }

        /// A new title is created with its state and a description read from a file.
        #[test]
        fn create_sends_state_and_a_description_from_a_file() {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let notes = dir.path().join("notes.md");
            std::fs::write(&notes, "the plan\n").expect("a notes file");
            let notes = notes.display().to_string();
            let fake = t::on(
                fake(),
                "POST",
                "/api/v1/repos/o/r/milestones",
                Canned::json(201, r#"{"id":9,"title":"2.0","state":"closed"}"#),
            );
            let fake = Arc::new(fake);
            let (result, _) = t::run_captured(
                &["milestone", "create", "2.0", "-s", "closed", "-F", &notes, "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            assert_eq!(
                t::body(&fake, "POST", "/api/v1/repos/o/r/milestones"),
                serde_json::json!({"title": "2.0", "state": "closed", "description": "the plan\n"})
            );
        }

        /// Bug this prevents: `create -d 2026-12-31` stored as midnight UTC, which Gitea keeps as
        /// sent, so the milestone was overdue for the whole of its last day. The create is
        /// followed by a `PATCH` of the day, which Gitea moves to the end of that day in its own
        /// zone; an edit sends the day the same way.
        #[test]
        fn a_due_date_is_moved_to_the_end_of_its_day_by_a_patch() {
            let created =
                r#"{"id":9,"title":"2.0","state":"open","due_on":"2026-12-31T10:59:59Z"}"#;
            let fake =
                t::on(fake(), "POST", "/api/v1/repos/o/r/milestones", Canned::json(201, created));
            let fake = t::on(
                fake,
                "PATCH",
                "/api/v1/repos/o/r/milestones/9",
                Canned::json(200, r#"{"id":9,"title":"2.0","state":"open"}"#),
            );
            let fake = Arc::new(t::on(
                fake,
                "PATCH",
                "/api/v1/repos/o/r/milestones/7",
                Canned::json(200, r#"{"id":7,"title":"1.0","state":"open"}"#),
            ));
            let argv =
                ["milestone", "create", "2.0", "-d", "2026-12-31T22:00:00-05:00", "-R", "o/r"];
            let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
            result.unwrap();
            assert_eq!(
                t::body(&fake, "PATCH", "/api/v1/repos/o/r/milestones/9"),
                serde_json::json!({"due_on": "2026-12-31T23:59:59+13:00"}),
                "the day as written, at a time on it however the server stores it"
            );
            let (result, _) = t::run_captured(
                &["milestone", "edit", "1.0", "-d", "2027-01-15", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            let edits = t::calls(&fake, "PATCH", "/api/v1/repos/o/r/milestones/7");
            assert_eq!(
                edits.last().map(|c| c.body_str()).as_deref(),
                Some(r#"{"due_on":"2027-01-15T23:59:59+13:00"}"#)
            );
        }

        /// Bug this prevents: on a server that stores a due date as sent (Gitea before 1.25), a
        /// due date sent as midnight UTC overdue all its day, and `create --update-existing -d D`
        /// saying "Updated" every time. What is sent is an instant on the day; a create answered
        /// with the day's end already sends nothing more; and an update the server answers with
        /// the due date it had is no change.
        #[test]
        fn a_due_date_settles_on_a_server_that_keeps_it_as_sent() {
            // Answered at the day's end already: no `PATCH` after the create.
            let created =
                r#"{"id":9,"title":"2.0","state":"open","due_on":"2026-12-31T23:59:59Z"}"#;
            let fake = Arc::new(t::on(
                fake(),
                "POST",
                "/api/v1/repos/o/r/milestones",
                Canned::json(201, created),
            ));
            let argv = ["milestone", "create", "2.0", "-d", "2026-12-31", "-R", "o/r"];
            t::run_captured(&argv, fake.clone(), t::checkout).0.unwrap();
            assert!(t::calls(&fake, "PATCH", "/api/v1/repos/o/r/milestones/9").is_empty());

            // Stored as sent: the instant gea sends, which is not the day's end where it is.
            let kept = r#"{"id":7,"title":"1.0","state":"open","due_on":"2026-12-31T10:59:59Z"}"#;
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/repos/o/r/milestones",
                t::one_page(&format!("[{kept}]")),
            );
            let fake = Arc::new(t::on(
                fake,
                "PATCH",
                "/api/v1/repos/o/r/milestones/7",
                Canned::json(200, kept),
            ));
            let argv = [
                "milestone",
                "create",
                "1.0",
                "-d",
                "2026-12-31",
                "--update-existing",
                "-R",
                "o/r",
            ];
            let (result, out) = t::run_captured(&argv, fake, t::checkout);
            result.unwrap();
            assert!(out.contains("unchanged"), "{out}");
        }

        /// Bug this prevents: `create --update-existing -d D` saying "unchanged" over a due date
        /// that is another day where the server is, because one instant is the end of a day in
        /// two zones, or leaving an older gea's early deadline where it was. The stored due date
        /// is read as the server writes it, and is D only at 23:59:59 on D in that zone.
        #[test]
        fn update_existing_compares_the_due_date_in_the_servers_zone() {
            for (written, sent) in [
                ("2026-12-31T23:59:59+09:00", false),
                ("2026-12-31T23:59:59Z", false),
                // Any other time is repaired: an older gea's early instant, or midnight.
                ("2026-12-31T10:59:59Z", true),
                ("2026-12-30T19:00:00-05:00", true),
                // The end of the 30th where the server is, though it is the 31st in UTC.
                ("2026-12-30T23:59:59-11:00", true),
                ("2026-12-30T23:59:59Z", true),
            ] {
                let listed =
                    format!(r#"[{{"id":7,"title":"1.0","state":"open","due_on":"{written}"}}]"#);
                let fake = t::on(
                    t::transport(),
                    "GET",
                    "/api/v1/repos/o/r/milestones",
                    t::one_page(&listed),
                );
                let one =
                    format!(r#"{{"id":7,"title":"1.0","state":"open","due_on":"{written}"}}"#);
                let fake = t::on(
                    fake,
                    "GET",
                    "/api/v1/repos/o/r/milestones/7",
                    Canned::json(200, one.clone()),
                );
                let fake = Arc::new(t::on(
                    fake,
                    "PATCH",
                    "/api/v1/repos/o/r/milestones/7",
                    Canned::json(200, one),
                ));
                let argv = [
                    "milestone",
                    "create",
                    "1.0",
                    "-d",
                    "2026-12-31",
                    "--update-existing",
                    "-R",
                    "o/r",
                ];
                let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
                result.unwrap();
                let patches = t::calls(&fake, "PATCH", "/api/v1/repos/o/r/milestones/7");
                assert_eq!(!patches.is_empty(), sent, "{written}");
            }
        }

        /// Bug this prevents: `milestone issues 'a, b'` listing the issues of milestones `a` and
        /// ` b`, or none: the filter is a comma-separated list. Such a milestone is asked for by
        /// its id; when another milestone is titled like that id, which a title would win, its
        /// issues are read without the filter and picked by its id.
        #[test]
        fn issues_of_a_title_with_a_comma_are_found_by_its_id() {
            let issues = r#"[{"number":1,"title":"in","state":"open","milestone":{"id":7,"title":"a, b"}},
                {"number":2,"title":"other","state":"open","milestone":{"id":8,"title":"7"}},
                {"number":3,"title":"none","state":"open"}]"#;
            for (others, filter) in [(r#""a""#, Some("7")), (r#""7""#, None)] {
                let listed = format!(
                    r#"[{{"id":7,"title":"a, b","state":"open"}},{{"id":8,"title":{others},"state":"open"}}]"#
                );
                let fake = t::on(
                    t::transport(),
                    "GET",
                    "/api/v1/repos/o/r/milestones",
                    t::one_page(&listed),
                );
                let fake = Arc::new(t::on(fake, "GET", ISSUES, t::one_page(issues)));
                let argv = ["milestone", "issues", "a, b", "-R", "o/r", "--json", "number"];
                let (result, out) = t::run_captured(&argv, fake.clone(), t::checkout);
                result.unwrap();
                let asked = t::calls(&fake, "GET", ISSUES);
                assert!(asked.iter().all(|c| c.query_param("milestones") == filter), "{asked:?}");
                if filter.is_none() {
                    let listed: serde_json::Value = serde_json::from_str(&out).unwrap();
                    assert_eq!(listed, serde_json::json!([{"number": 1}]));
                }
            }
        }

        /// Bug this prevents: `milestone issue add 1.0 2` reported as done when the issue's
        /// milestone did not change (an author without write access), or when somebody else put
        /// it in a third one at the same time. The answer is checked, and either is an error
        /// naming it.
        #[test]
        fn a_milestone_change_the_answer_does_not_show_is_an_error() {
            for (answer, said) in [
                (r#""milestone":null"#, "needs write access"),
                (r#""milestone":{"id":9,"title":"3.0"}"#, r#"now in milestone "3.0""#),
            ] {
                let fake = t::on(
                    t::transport(),
                    "GET",
                    "/api/v1/repos/o/r/milestones",
                    t::one_page(r#"[{"id":7,"title":"1.0","state":"open"}]"#),
                );
                let fake = t::on(
                    fake,
                    "GET",
                    &format!("{ISSUES}/2"),
                    Canned::json(200, r#"{"number":2,"title":"t2","state":"open"}"#),
                );
                let fake = Arc::new(t::on(
                    fake,
                    "PATCH",
                    &format!("{ISSUES}/2"),
                    Canned::json(
                        200,
                        format!(r#"{{"number":2,"title":"t2","state":"open",{answer}}}"#),
                    ),
                ));
                let argv = ["milestone", "issue", "add", "1.0", "2", "-R", "o/r"];
                let e = t::run_argv(&argv, fake, t::checkout).unwrap_err();
                let shown =
                    gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
                assert!(shown.contains(said), "{said}: {shown}");
            }
        }

        /// `milestone issue add 1.0 1 2 3` with #2's change left undone goes on to #3, and fails
        /// at the end naming #2 alone, with what was done printed.
        #[test]
        fn a_member_the_server_left_out_does_not_stop_the_rest() {
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/repos/o/r/milestones",
                t::one_page(r#"[{"id":7,"title":"1.0","state":"open"}]"#),
            );
            let mut fake = fake;
            for n in 1..=3 {
                let issue = format!(r#"{{"number":{n},"title":"t{n}","state":"open"}}"#);
                fake = t::on(fake, "GET", &format!("{ISSUES}/{n}"), Canned::json(200, issue));
                let milestone = if n == 2 { "" } else { r#","milestone":{"id":7,"title":"1.0"}"# };
                let answer =
                    format!(r#"{{"number":{n},"title":"t{n}","state":"open"{milestone}}}"#);
                fake = t::on(fake, "PATCH", &format!("{ISSUES}/{n}"), Canned::json(200, answer));
            }
            let fake = Arc::new(fake);
            let argv = ["milestone", "issue", "add", "1.0", "1", "2", "3", "-R", "o/r"];
            let (result, out) = t::run_captured(&argv, fake.clone(), t::checkout);
            let e = result.unwrap_err();
            let gitea_core::ErrorKind::TargetsFailed { failed, .. } = e.kind() else {
                panic!("{:?}", e.kind())
            };
            assert_eq!(failed.len(), 1, "{failed:?}");
            assert!(failed[0].0.contains('2'), "{failed:?}");
            assert_eq!(t::calls(&fake, "PATCH", &format!("{ISSUES}/3")).len(), 1);
            assert!(out.contains("Added #1") && out.contains("Added #3"), "{out}");
        }

        /// The detail view: progress as a share of everything in the milestone, the due date,
        /// the rendered description and where it lives.
        #[test]
        fn view_renders_progress_and_due_date() {
            let report = t::output_report(
                &[
                    &["milestone", "view", "1.0", "-R", "o/r"],
                    &["milestone", "view", "1.0", "-R", "o/r", "-w"],
                ],
                &forge(),
                t::checkout,
            );
            insta::assert_snapshot!(report);
        }

        /// `--kind all` leaves `type` out; the default keeps asking for issues only.
        #[test]
        fn issues_kind_all_sends_no_type() {
            let fake = forge();
            for (extra, want) in [(&["--kind", "all"][..], None), (&[][..], Some("issues"))] {
                let mut argv = vec!["milestone", "issues", "1.0", "-R", "o/r"];
                argv.extend_from_slice(extra);
                let (result, _) = t::run_captured(&argv, fake.clone(), t::checkout);
                result.unwrap();
                let call = t::calls(&fake, "GET", ISSUES).pop().expect("a list request");
                assert_eq!(call.query_param("type"), want, "{argv:?}: {}", call.query);
            }
        }

        /// Bug this prevents: #2 put in the milestone and then a typo in the next number.
        #[test]
        fn add_checks_every_number_before_patching() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["milestone", "issue", "add", "1.0", "2", "4", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            // #4 is missing, the one failure, so the batch exits 5 as a missing issue does.
            assert_eq!(result.unwrap_err().exit_code(), 5);
            assert!(patches(&fake).is_empty(), "{:?}", patches(&fake));
        }

        /// An issue already in the milestone is left alone; a pull request is welcome.
        #[test]
        fn add_skips_an_issue_already_in_the_milestone() {
            let fake = forge();
            let (result, out) = t::run_captured(
                &["milestone", "issue", "add", "1.0", "1", "2", "3", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            assert_eq!(
                patches(&fake),
                [
                    ("/api/v1/repos/o/r/issues/2".to_owned(), r#"{"milestone":7}"#.to_owned()),
                    ("/api/v1/repos/o/r/issues/3".to_owned(), r#"{"milestone":7}"#.to_owned()),
                ]
            );
            assert_eq!(out.lines().count(), 3, "{out}");
            assert!(out.starts_with("#1 (t1) is already in milestone \"1.0\"\n"), "{out}");
        }

        /// Removing sends Gitea's "no milestone" only for an issue that is in this one.
        #[test]
        fn remove_sends_milestone_zero_only_for_members() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["milestone", "issue", "remove", "1.0", "1", "2", "-R", "o/r", "--json", "number"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            assert_eq!(
                patches(&fake),
                [("/api/v1/repos/o/r/issues/1".to_owned(), r#"{"milestone":0}"#.to_owned())]
            );
        }
    }
}
