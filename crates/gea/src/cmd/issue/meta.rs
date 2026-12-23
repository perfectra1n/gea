//! The fields `issue create`/`edit` and `pr create`/`edit` share, defined once: the due date,
//! the branch or tag an issue refers to, project boards, and dependencies.
//!
//! A pull request is an issue to Gitea for every one of these, so `gea pr` flattens the same
//! structs and sends the same bodies. Only `--ref` is issue-only: a pull request's ref is its
//! head branch.

use std::fmt;
use std::str::FromStr;

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::error::render::Command;
use gitea_core::error::{NotFound, Result};
use gitea_core::types::ids::{IssueIndex, ProjectId};
use gitea_core::types::{RepoSlug, Timestamp};
use gitea_model::Issue;
use serde::Serialize;

use super::shared::{self, Change, Direction};
use crate::args::{DueDay, Refusal};
use crate::cmd::project::model::ProjectRef;
use crate::cmd::project::ops::{self as project, Scope};
use crate::cmd::support::follow_ups::FollowUps;
use crate::cmd::support::{self, Compare, SetEdit};
use crate::output::Term;

// ------------------------------------------------------------------------------- due date

/// A due-date change: a date, or a clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueDate {
    Set(DueDay),
    Clear,
}

impl DueDate {
    /// The `POST /issues/{n}/deadline` body: the day's [`DueDay::api_form`], or `null` to clear.
    fn body(self) -> serde_json::Value {
        match self {
            Self::Set(day) => serde_json::json!({ "due_date": day.api_form() }),
            Self::Clear => serde_json::json!({ "due_date": null }),
        }
    }
}

/// Set or clear the due date of issue or pull request `index`, through
/// `POST /repos/{owner}/{repo}/issues/{index}/deadline`, and answer the due date as stored.
///
/// Not in the issue's or pull request's `PATCH`, nor its create: those keep the instant sent
/// (or its day in the offset it was written at), and no instant is the end of a day in every
/// zone, so a server at UTC showed a due date overdue thirteen hours early. This route moves the
/// day to 23:59:59 in the server's own zone, as Gitea's own page does. It needs write access to
/// the issues or pull requests, and says so with a 403 rather than ignoring the date.
pub async fn set_due(
    api: &Api,
    slug: &RepoSlug,
    index: IssueIndex,
    due: DueDate,
) -> Result<Option<Timestamp>> {
    let path = format!(
        "/repos/{}/{}/issues/{}/deadline",
        gitea_core::http::encode::seg(&slug.owner)?,
        gitea_core::http::encode::seg(&slug.name)?,
        index
    );
    let req = gitea_core::http::Request::post(path).json_body(&due.body())?.scope("write:issue");
    let stored: gitea_model::IssueDeadline = api.client().json(req).await?;
    Ok(stored.due_date)
}

/// `--deadline` on `create`.
#[derive(Debug, Default, ClapArgs)]
pub struct DeadlineArg {
    /// Due date: YYYY-MM-DD, or an RFC 3339 timestamp whose date is taken as written
    #[arg(long, value_name = "DATE")]
    pub deadline: Option<DueDay>,
}

/// `--deadline` and `--remove-deadline` on `edit`.
#[derive(Debug, Default, ClapArgs)]
pub struct DeadlineEdit {
    /// Set the due date: YYYY-MM-DD, or an RFC 3339 timestamp whose date is taken as written
    #[arg(long, value_name = "DATE")]
    pub deadline: Option<DueDay>,

    /// Clear the due date
    #[arg(long, conflicts_with = "deadline")]
    pub remove_deadline: bool,
}

impl DeadlineEdit {
    /// The change these flags ask for, if any.
    pub fn change(&self) -> Option<DueDate> {
        match (self.deadline, self.remove_deadline) {
            (Some(deadline), _) => Some(DueDate::Set(deadline)),
            (None, true) => Some(DueDate::Clear),
            (None, false) => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.change().is_none()
    }
}

// ------------------------------------------------------------------------------------ ref

/// A branch or tag an issue refers to, as Gitea shows it on the issue. Never empty: an empty
/// `ref` is how the API clears one, which `--remove-ref` says out loud.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct IssueRef(String);

impl IssueRef {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for IssueRef {
    type Err = Refusal;

    fn from_str(s: &str) -> Result<Self, Refusal> {
        let s = s.trim();
        if s.is_empty() {
            return Err(Refusal::new("--ref needs a branch or tag; --remove-ref clears it"));
        }
        Ok(Self(s.to_owned()))
    }
}

impl fmt::Display for IssueRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The full ref `r` names in `slug`, as the issue's ref is stored: `refs/heads/NAME` for a
/// branch, `refs/tags/NAME` for a tag, which is what Gitea's own branch selector stores and
/// what its page links to (a bare name links nowhere). A bare name is looked up as a branch and
/// as a tag; one that is both is refused with the two forms to choose from, and one that is
/// neither is refused: Gitea stores whatever it is given, and the issue would point at nothing.
///
/// A commit id (40 or 64 hex digits) goes as it is: Gitea links one too. When the lookups
/// cannot tell (the token may not read the code, a `403`; or the repository has its code switched
/// off, so neither exists), the ref goes as typed, with a warning.
pub async fn resolve_ref(api: &Api, slug: &RepoSlug, r: &IssueRef) -> Result<String> {
    let name = r.as_str();
    let hex = name.bytes().all(|b| b.is_ascii_hexdigit());
    // A whole commit id is looked up as a commit first; one there is not may still be a branch
    // or a tag of that name, looked up below.
    let whole = hex && matches!(name.len(), 40 | 64);
    if whole && let Some(found) = commit(api, slug, name).await {
        return Ok(found);
    }
    // Another kind of ref (`refs/pull/3/head`, `refs/notes/…`): Gitea stores it, and nothing
    // here can look it up.
    if name.starts_with("refs/")
        && !name.starts_with("refs/heads/")
        && !name.starts_with("refs/tags/")
    {
        return Ok(name.to_owned());
    }
    match looked_up(api, slug, name).await {
        Ok(Some(full)) => Ok(full),
        // An abbreviated commit id, which Gitea links too: looked up as a commit.
        Ok(None) if whole => {
            unchecked_if_no_code(api, slug, name, "has no branch, tag or commit", "one").await
        }
        Ok(None) if hex && name.len() >= 7 => match commit(api, slug, name).await {
            Some(found) => Ok(found),
            None => {
                unchecked_if_no_code(api, slug, name, "has no branch, tag or commit", "one").await
            }
        },
        Ok(None) => {
            unchecked_if_no_code(api, slug, name, "has no branch or tag", "a branch or a tag").await
        }
        Err(e)
            if matches!(
                e.kind(),
                gitea_core::ErrorKind::Forbidden { .. }
                    | gitea_core::ErrorKind::InsufficientScope { .. }
            ) =>
        {
            support::warn(&format!(
                "--ref {} could not be checked ({e}); it is sent as typed",
                crate::output::table::defang_quoted(name)
            ));
            Ok(name.to_owned())
        }
        Err(e) => Err(e),
    }
}

/// `name`, hex, as a commit of `slug`: `Some(name)` when there is one (Gitea links it), or
/// when it cannot be looked up (a `403`; sent as typed, with a warning); `None` when there is
/// none.
async fn commit(api: &Api, slug: &RepoSlug, name: &str) -> Option<String> {
    let query = Default::default();
    match api.repo().get_single_commit(&slug.owner, &slug.name, name, &query).await {
        Ok(_) => Some(name.to_owned()),
        Err(e) if e.answered_not_found() => None,
        Err(e) => {
            support::warn(&format!(
                "--ref {} could not be checked as a commit ({e}); it is sent as typed",
                crate::output::table::defang_quoted(name)
            ));
            Some(name.to_owned())
        }
    }
}

/// A ref nothing in `slug` answers to: refused (`{slug} {missing} NAME; --ref names {what}`),
/// unless the repository has its code switched off, where nothing could, and it is sent as typed
/// with a warning.
async fn unchecked_if_no_code(
    api: &Api,
    slug: &RepoSlug,
    name: &str,
    missing: &str,
    what: &str,
) -> Result<String> {
    let has_code = code_on(api, slug).await;
    if has_code {
        return Err(support::usage(format!(
            "{slug} {missing} {}; --ref names {what}",
            crate::output::table::defang_quoted(name)
        )));
    }
    support::warn(&format!(
        "{slug} has its code switched off, so --ref {} could not be checked; it is sent as typed",
        crate::output::table::defang_quoted(name)
    ));
    Ok(name.to_owned())
}

/// Whether `slug` has its code on, as its own record says: read raw, since a server that leaves
/// `has_code` out (one before the field) has code, which the typed model would read as off.
/// A repository that cannot be read is taken to have it.
async fn code_on(api: &Api, slug: &RepoSlug) -> bool {
    let path = match (
        gitea_core::http::encode::seg(&slug.owner),
        gitea_core::http::encode::seg(&slug.name),
    ) {
        (Ok(o), Ok(n)) => format!("/repos/{o}/{n}"),
        _ => return true,
    };
    let read = api.client().json::<serde_json::Value>(gitea_core::http::Request::get(path)).await;
    read.ok().and_then(|r| r.get("has_code").and_then(serde_json::Value::as_bool)).unwrap_or(true)
}

/// [`resolve_ref`]'s lookups: the full ref `name` is, `None` for no branch or tag, or a refusal
/// for one that is both, or a full ref that is not there.
async fn looked_up(api: &Api, slug: &RepoSlug, name: &str) -> Result<Option<String>> {
    let (o, n) = (&slug.owner, &slug.name);
    let is_branch = |b: String| async move {
        match api.repo().get_branch(o, n, &b).await {
            Ok(_) => Ok(true),
            Err(e) if e.answered_not_found() => Ok(false),
            Err(e) => Err(e),
        }
    };
    let is_tag = |t: String| async move {
        match api.repo().get_tag(o, n, &t).await {
            Ok(_) => Ok(true),
            Err(e) if e.answered_not_found() => Ok(false),
            Err(e) => Err(e),
        }
    };
    if let Some(branch) = name.strip_prefix("refs/heads/") {
        return Ok(is_branch(branch.to_owned()).await?.then(|| name.to_owned()));
    }
    if let Some(tag) = name.strip_prefix("refs/tags/") {
        return Ok(is_tag(tag.to_owned()).await?.then(|| name.to_owned()));
    }
    match (is_branch(name.to_owned()).await?, is_tag(name.to_owned()).await?) {
        (true, false) => Ok(Some(format!("refs/heads/{name}"))),
        (false, true) => Ok(Some(format!("refs/tags/{name}"))),
        (true, true) => {
            let name = crate::output::table::defang_line(name);
            // raw on purpose: `name` is defanged on the line above.
            Err(support::usage(format!(
                "{name:?} is a branch and a tag of {slug}; pass --ref refs/heads/{name} or --ref \
                 refs/tags/{name}"
            )))
        }
        (false, false) => Ok(None),
    }
}

/// `--ref` and `--remove-ref` on `issue edit`.
#[derive(Debug, Default, ClapArgs)]
pub struct RefEdit {
    /// The branch or tag the issue refers to
    #[arg(long = "ref", value_name = "REF")]
    pub set: Option<IssueRef>,

    /// Clear the issue's branch or tag
    #[arg(long, conflicts_with = "set")]
    pub remove_ref: bool,
}

impl RefEdit {
    /// The `ref` to send: the new one, or `""` to clear it.
    pub fn change(&self) -> Option<String> {
        match (&self.set, self.remove_ref) {
            (Some(r), _) => Some(r.as_str().to_owned()),
            (None, true) => Some(String::new()),
            (None, false) => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.change().is_none()
    }
}

// ------------------------------------------------------------------------------- projects

/// `-p/--project` on `create`.
#[derive(Debug, Default, ClapArgs)]
pub struct ProjectsArg {
    /// Put it on this project board, by title (or id:N): the repository's, or its owner's.
    /// Repeatable
    #[arg(short = 'p', long = "project", value_name = "TITLE")]
    pub projects: Vec<String>,
}

/// `--add-project` and `--remove-project` on `edit`.
#[derive(Debug, Default, ClapArgs)]
pub struct ProjectsEdit {
    /// Put it on this project board, by title (or id:N). Repeatable
    #[arg(long, value_name = "TITLE")]
    pub add_project: Vec<String>,

    /// Take it off this project board, by title (or id:N). Repeatable
    #[arg(long, value_name = "TITLE")]
    pub remove_project: Vec<String>,
}

impl ProjectsEdit {
    /// The pair, refused before the runtime when one title is on both sides.
    pub fn sets(&self) -> Result<SetEdit<'_>> {
        let sets = SetEdit::new(&self.add_project, &self.remove_project);
        sets.validate("project", Compare::IgnoreCase)?;
        Ok(sets)
    }

    pub fn is_empty(&self) -> bool {
        self.add_project.is_empty() && self.remove_project.is_empty()
    }
}

/// A board found by title, and whose it is.
#[derive(Debug, Clone)]
pub struct Board {
    scope: Scope,
    board: ProjectRef,
}

/// Every title in `titles`, found before anything is written: a typo in the second must not
/// leave the issue on the first board, or (on `create`) leave an issue created at all.
pub async fn find_boards(api: &Api, slug: &RepoSlug, titles: &[String]) -> Result<Vec<Board>> {
    if titles.is_empty() {
        return Ok(Vec::new());
    }
    let known = project::IssueBoards::of(api, slug).await?;
    found(&known, titles)
}

/// The boards a recovered draft names, found as [`find_boards`] finds them, except that one no
/// longer there is skipped with a warning naming it: the draft's text is still worth creating.
pub async fn find_saved_boards(
    api: &Api,
    slug: &RepoSlug,
    ids: &[ProjectId],
) -> Result<Vec<Board>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let known = project::IssueBoards::of(api, slug).await?;
    let mut boards = Vec::with_capacity(ids.len());
    for &id in ids {
        match known.by_id(id) {
            Some((scope, board)) => boards.push(Board { scope, board }),
            None => support::warn(&saved_board_skipped(id, slug, &known.unreadable())),
        }
    }
    Ok(boards)
}

/// The warning for a recovered draft's board `id` that was not found: gone, or, when a side's
/// boards could not be read (`unread`, each with its reason), perhaps only out of sight.
fn saved_board_skipped(id: ProjectId, slug: &RepoSlug, unread: &[String]) -> String {
    if unread.is_empty() {
        format!("the draft's board id:{id} is no longer on {slug} or {}; skipping it", slug.owner)
    } else {
        format!(
            "the draft's board id:{id} was not found, and not every board could be read ({}); \
             skipping it",
            unread.join("; ")
        )
    }
}

impl ProjectsEdit {
    /// The boards to join and to leave, all found before anything is written.
    pub async fn find(&self, api: &Api, slug: &RepoSlug) -> Result<(Vec<Board>, Vec<Board>)> {
        if self.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let known = project::IssueBoards::of(api, slug).await?;
        let (add, remove) =
            (found(&known, &self.add_project)?, found(&known, &self.remove_project)?);
        // Two spellings of one board (a title and its `id:N`) on both sides: the flags cancel
        // out, as the same value on both does.
        if let Some(both) = add.iter().find(|a| remove.iter().any(|r| r.board.id == a.board.id)) {
            return Err(support::usage(format!(
                "board {} (id:{}) is in both --add-project and --remove-project; drop one",
                crate::output::table::defang_quoted_prose(both.title()),
                both.board.id
            )));
        }
        Ok((add, remove))
    }
}

fn found(known: &project::IssueBoards, titles: &[String]) -> Result<Vec<Board>> {
    titles
        .iter()
        .map(|title| known.find(title).map(|(scope, board)| Board { scope, board }))
        .collect()
}

/// Put `issue` on `board`, in its default column; a note and no write when it is there already.
pub async fn place(api: &Api, term: &Term, issue: &Issue, board: &Board) -> Result<()> {
    let Board { scope, board } = board;
    let view = project::view(api, scope, board).await?;
    if project::column_holding(&view, issue.id).is_some() {
        support::note(
            term,
            &format!(
                "#{} is already on {}",
                issue.number,
                crate::output::table::defang_quoted_prose(&board.title)
            ),
        );
        return Ok(());
    }
    let column = project::default_column(&view, scope)?;
    project::add_card(api, scope, board.id, column, issue.id).await
}

/// Take `issue` off `board`; a note and no write when it is not there.
pub async fn unplace(api: &Api, term: &Term, issue: &Issue, board: &Board) -> Result<()> {
    let Board { scope, board } = board;
    let view = project::view(api, scope, board).await?;
    let Some(column) = project::column_holding(&view, issue.id) else {
        support::note(
            term,
            &format!(
                "#{} is not on {}",
                issue.number,
                crate::output::table::defang_quoted_prose(&board.title)
            ),
        );
        return Ok(());
    };
    project::remove_card(api, scope, board.id, column, issue.id).await
}

impl Board {
    /// The board's title, as Gitea has it.
    pub fn title(&self) -> &str {
        &self.board.title
    }

    /// The board's id, which a saved draft keeps.
    pub fn id(&self) -> ProjectId {
        self.board.id
    }

    /// `gea {group} edit {n} --add-project <id>` (or `--remove-project`), the command that
    /// retries putting the issue on this board or taking it off. By id, which always finds the
    /// board: its title may be on both the repository's boards and the owner's. `n` is the
    /// issue's number, or `NUMBER` for a pull request whose number is not known.
    fn retry(
        &self,
        steps: &FollowUps,
        group: &str,
        n: impl std::fmt::Display,
        flag: BoardFlag,
    ) -> Command {
        let flag = match flag {
            BoardFlag::Add => "--add-project",
            BoardFlag::Remove => "--remove-project",
        };
        steps
            .gea(format_args!("{group} edit {n}"))
            .flag_value(flag, &format!("id:{}", self.board.id))
    }
}

/// Which way a board retry goes.
#[derive(Debug, Clone, Copy)]
enum BoardFlag {
    Add,
    Remove,
}

impl BoardFlag {
    /// The step, as a partial report names it: `put it on "Roadmap"`.
    fn step(self, title: &str) -> String {
        match self {
            Self::Add => format!("put it on {}", crate::output::table::defang_quoted_prose(title)),
            Self::Remove => {
                format!("take it off {}", crate::output::table::defang_quoted_prose(title))
            }
        }
    }
}

// --------------------------------------------------------------------------- dependencies

/// One dependency to record or remove, against the issue being created or edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub other: IssueIndex,
    pub direction: Direction,
    pub change: Change,
}

/// `--blocked-by` and `--blocks` on `create`.
#[derive(Debug, Default, ClapArgs)]
pub struct DependsArg {
    /// The issue must wait for this one: its number. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub blocked_by: Vec<IssueIndex>,

    /// This one must wait for the issue: its number. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub blocks: Vec<IssueIndex>,
}

impl DependsArg {
    /// Refuse a number on both `--blocked-by` and `--blocks` before any request: two issues
    /// waiting on each other can never be finished.
    pub fn validate(&self) -> Result<()> {
        refuse_both_ways(&self.blocked_by, &self.blocks, "--blocked-by", "--blocks")
    }

    /// Every dependency the flags record, each once.
    pub fn links(&self) -> Vec<Link> {
        once_each(
            [(&self.blocked_by, Direction::BlockedBy), (&self.blocks, Direction::Blocks)]
                .into_iter()
                .flat_map(|(numbers, direction)| {
                    numbers.iter().map(move |&other| Link { other, direction, change: Change::Add })
                }),
        )
    }
}

/// Refuse a number in both `blocked_by` and `blocks`.
fn refuse_both_ways(
    blocked_by: &[IssueIndex],
    blocks: &[IssueIndex],
    by_flag: &str,
    blocks_flag: &str,
) -> Result<()> {
    match blocked_by.iter().find(|n| blocks.contains(n)) {
        Some(n) => Err(support::usage(format!(
            "#{n} is on both {by_flag} and {blocks_flag}: two issues that wait on each other can \
             never be finished; drop one"
        ))),
        None => Ok(()),
    }
}

/// `links` in order, a repeat of one already seen dropped.
fn once_each(links: impl IntoIterator<Item = Link>) -> Vec<Link> {
    let mut out: Vec<Link> = Vec::new();
    for link in links {
        if !out.contains(&link) {
            out.push(link);
        }
    }
    out
}

impl Link {
    /// The `edit` flag that makes this change: `--add-blocked-by 7`.
    pub fn flag(&self) -> String {
        let change = match self.change {
            Change::Add => "add",
            Change::Remove => "remove",
        };
        let direction = match self.direction {
            Direction::BlockedBy => "blocked-by",
            Direction::Blocks => "blocks",
        };
        format!("--{change}-{direction} {}", self.other)
    }

    /// What the step does, for a report: `record that it is blocked by #7`.
    pub fn describe(&self) -> String {
        let (verb, direction) = match (self.change, self.direction) {
            (Change::Add, Direction::BlockedBy) => ("record", "is blocked by"),
            (Change::Add, Direction::Blocks) => ("record", "blocks"),
            (Change::Remove, Direction::BlockedBy) => ("remove", "is blocked by"),
            (Change::Remove, Direction::Blocks) => ("remove", "blocks"),
        };
        format!("{verb} that it {direction} #{}", self.other)
    }
}

/// `--add-blocked-by`, `--remove-blocked-by`, `--add-blocks` and `--remove-blocks` on `edit`.
#[derive(Debug, Default, ClapArgs)]
pub struct DependsEdit {
    /// Record that it must wait for this issue. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub add_blocked_by: Vec<IssueIndex>,

    /// Remove that it must wait for this issue. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub remove_blocked_by: Vec<IssueIndex>,

    /// Record that this issue must wait for it. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub add_blocks: Vec<IssueIndex>,

    /// Remove that this issue must wait for it. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub remove_blocks: Vec<IssueIndex>,
}

impl DependsEdit {
    /// Refuse a number on both sides of a pair, and an issue depending on itself, before any
    /// request.
    pub fn validate(&self, this: IssueIndex) -> Result<()> {
        let text = |ns: &[IssueIndex]| ns.iter().map(ToString::to_string).collect::<Vec<_>>();
        for (flag, add, remove) in [
            ("blocked-by", &self.add_blocked_by, &self.remove_blocked_by),
            ("blocks", &self.add_blocks, &self.remove_blocks),
        ] {
            let (add, remove) = (text(add), text(remove));
            SetEdit::new(&add, &remove).validate(flag, Compare::Exact)?;
        }
        refuse_both_ways(
            &self.add_blocked_by,
            &self.add_blocks,
            "--add-blocked-by",
            "--add-blocks",
        )?;
        if self.links().iter().any(|l| l.other == this) {
            return Err(support::usage(format!("#{this} cannot depend on itself")));
        }
        Ok(())
    }

    /// Every change the flags ask for, removals first, each once.
    pub fn links(&self) -> Vec<Link> {
        once_each(
            [
                (&self.remove_blocked_by, Direction::BlockedBy, Change::Remove),
                (&self.remove_blocks, Direction::Blocks, Change::Remove),
                (&self.add_blocked_by, Direction::BlockedBy, Change::Add),
                (&self.add_blocks, Direction::Blocks, Change::Add),
            ]
            .into_iter()
            .flat_map(|(numbers, direction, change)| {
                numbers.iter().map(move |&other| Link { other, direction, change })
            }),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.links().is_empty()
    }
}

/// Read every other issue `links` names, before anything is written: a typo in one must not
/// leave the others recorded, or (on `create`) an issue created.
pub async fn check_links(api: &Api, slug: &RepoSlug, links: &[Link]) -> Result<()> {
    let mut seen = Vec::with_capacity(links.len());
    for link in links {
        if !seen.contains(&link.other) {
            shared::get_issue(api, slug, link.other).await?;
            seen.push(link.other);
        }
    }
    Ok(())
}

/// The numbers `links` adds dependencies on, as `(blocked by, blocks)`: what a draft saves.
pub fn link_numbers(links: &[Link]) -> (Vec<IssueIndex>, Vec<IssueIndex>) {
    let of = |direction: Direction| {
        links.iter().filter(|l| l.direction == direction).map(|l| l.other).collect()
    };
    (of(Direction::BlockedBy), of(Direction::Blocks))
}

/// The dependencies of a recovered draft whose other issue still exists: one that is gone is
/// skipped with a warning naming it, rather than refusing the recover.
pub async fn keep_existing_links(
    api: &Api,
    slug: &RepoSlug,
    links: Vec<Link>,
) -> Result<Vec<Link>> {
    let mut kept = Vec::with_capacity(links.len());
    let mut gone: Vec<IssueIndex> = Vec::new();
    for link in links {
        if gone.contains(&link.other) {
            continue;
        }
        if !kept.iter().any(|k: &Link| k.other == link.other) {
            match shared::get_issue(api, slug, link.other).await {
                Ok(_) => {}
                // A 404 for the issue; were the repository gone, the create would say so.
                Err(e)
                    if matches!(
                        e.not_found(),
                        Some(NotFound::Object | NotFound::Unprobed | NotFound::Repository)
                    ) =>
                {
                    support::warn(&format!(
                        "the draft's dependency on #{} is gone from {slug}; skipping it",
                        link.other
                    ));
                    gone.push(link.other);
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        kept.push(link);
    }
    Ok(kept)
}

/// The dependencies `this` has now: `(blocked by, blocks)`, as numbers in `slug`.
pub async fn current_links(
    api: &Api,
    slug: &RepoSlug,
    this: IssueIndex,
) -> Result<(Vec<IssueIndex>, Vec<IssueIndex>)> {
    use futures::TryStreamExt;
    let index = this.get().to_string();
    let (o, r) = (&slug.owner, &slug.name);
    let here = |issues: Vec<Issue>| -> Vec<IssueIndex> {
        issues
            .into_iter()
            .filter(|i| {
                i.repository.as_ref().is_none_or(|repo| {
                    repo.full_name.is_empty()
                        || repo.full_name.eq_ignore_ascii_case(&slug.to_string())
                })
            })
            .map(|i| i.number)
            .collect()
    };
    let blocked_by: Vec<Issue> = api
        .issue()
        .list_issue_dependencies(o, r, &index, &Default::default())
        .try_collect()
        .await?;
    let blocks: Vec<Issue> =
        api.issue().list_blocks(o, r, &index, &Default::default()).try_collect().await?;
    Ok((here(blocked_by), here(blocks)))
}

/// One dependency change for `this`, given what it has now (`current`): one already recorded,
/// or a removal of one that is not, is a note and no write.
pub async fn write_link(
    api: &Api,
    slug: &RepoSlug,
    term: &Term,
    this: IssueIndex,
    link: Link,
    current: &(Vec<IssueIndex>, Vec<IssueIndex>),
) -> Result<()> {
    let Link { other, direction, change } = link;
    let present = match direction {
        Direction::BlockedBy => current.0.contains(&other),
        Direction::Blocks => current.1.contains(&other),
    };
    match (change, present) {
        (Change::Add, true) | (Change::Remove, false) => {
            let state = if present { "already" } else { "not" };
            support::note(term, &format!("#{this} {state}: {}; nothing to do", link.describe()));
            Ok(())
        }
        (Change::Add, false) | (Change::Remove, true) => {
            shared::link(api, slug, this, other, direction, change).await?;
            support::note(term, &shared::link_sentence(this, other, direction, change));
            Ok(())
        }
    }
}

// ------------------------------------------------------------------ after a create or an edit

/// What a create puts in place once the issue exists, found before it was created.
#[derive(Debug, Clone, Copy)]
pub struct Extras<'a> {
    pub boards: &'a [Board],
    pub links: &'a [Link],
}

/// What an edit changes after its `PATCH`, found before anything was written.
#[derive(Debug, Clone, Copy)]
pub struct EditExtras<'a> {
    pub add: &'a [Board],
    pub remove: &'a [Board],
    pub links: &'a [Link],
}

impl EditExtras<'_> {
    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.remove.is_empty() && self.links.is_empty()
    }

    /// Leave every change to retry with its own `gea {group} edit {n}` command: a read they all
    /// needed failed (recorded with [`FollowUps::fail`]), and each is named under it. `n` is the
    /// issue's number, or `NUMBER` when it is not known.
    pub fn skip(&self, steps: &mut FollowUps, group: &str, n: impl std::fmt::Display + Copy) {
        let boards = (self.add.iter().map(|b| (BoardFlag::Add, b)))
            .chain(self.remove.iter().map(|b| (BoardFlag::Remove, b)));
        let skipped = boards
            .map(|(flag, board)| (flag.step(board.title()), board.retry(steps, group, n, flag)))
            .chain(self.links.iter().map(|link| {
                (link.describe(), steps.gea(format_args!("{group} edit {n}")).flag(&link.flag()))
            }))
            .collect::<Vec<_>>();
        for (what, command) in skipped {
            steps.skip(what, command);
        }
    }
}

/// Where the steps after a write act: the client, the repository, the terminal for notes, and
/// `issue` or `pr` for the commands that retry them.
#[derive(Clone, Copy)]
pub struct Steps<'a> {
    pub api: &'a Api,
    pub slug: &'a RepoSlug,
    pub term: &'a Term,
    pub group: &'a str,
}

/// The steps a create takes once `issue` exists: each board, then each dependency, every one
/// recorded in `steps` with the `gea {group} edit` command that retries it. They are independent,
/// so a failure does not stop the rest.
pub async fn after_create(
    steps: &mut FollowUps,
    at: Steps<'_>,
    issue: &Issue,
    Extras { boards, links }: Extras<'_>,
) -> Result<()> {
    put_on(steps, at, issue, boards).await?;
    // A new issue has no dependencies yet, so there is nothing to read first.
    record_links(steps, at, issue.number, links, &(Vec::new(), Vec::new())).await
}

/// The steps an edit takes after its `PATCH`: each board to join, each to leave, then each
/// dependency, every one recorded in `steps` as [`after_create`] records them, so a failed one
/// neither stops the rest nor hides that the edit was partly made.
pub async fn after_edit(
    steps: &mut FollowUps,
    at: Steps<'_>,
    issue: &Issue,
    EditExtras { add, remove, links }: EditExtras<'_>,
) -> Result<()> {
    let n = issue.number;
    put_on(steps, at, issue, add).await?;
    for board in remove {
        let title = board.title();
        let retry = board.retry(steps, at.group, n, BoardFlag::Remove);
        let result = unplace(at.api, at.term, issue, board).await;
        steps.record(BoardFlag::Remove.step(title), retry, result)?;
    }
    if links.is_empty() {
        return Ok(());
    }
    match current_links(at.api, at.slug, n).await {
        Ok(current) => record_links(steps, at, n, links, &current).await,
        Err(e) => {
            // Without them no change can be told from a repeat; every one is left to retry.
            steps.fail(format!("read #{n}'s dependencies"), e)?;
            EditExtras { add: &[], remove: &[], links }.skip(steps, at.group, n);
            Ok(())
        }
    }
}

/// Put `issue` on each of `boards`, each a step in `steps`.
async fn put_on(
    steps: &mut FollowUps,
    at: Steps<'_>,
    issue: &Issue,
    boards: &[Board],
) -> Result<()> {
    let n = issue.number;
    for board in boards {
        let title = board.title();
        let retry = board.retry(steps, at.group, n, BoardFlag::Add);
        let result = place(at.api, at.term, issue, board).await;
        steps.record(BoardFlag::Add.step(title), retry, result)?;
    }
    Ok(())
}

/// Write each of `links` for `n`, given the dependencies it has now, each a step in `steps`.
async fn record_links(
    steps: &mut FollowUps,
    at: Steps<'_>,
    n: IssueIndex,
    links: &[Link],
    current: &(Vec<IssueIndex>, Vec<IssueIndex>),
) -> Result<()> {
    for link in links {
        let retry = steps.gea(format_args!("{} edit {n} {}", at.group, link.flag()));
        let result = write_link(at.api, at.slug, at.term, n, *link, current).await;
        steps.record(link.describe(), retry, result)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The deadline route is sent the day at midnight UTC, whose date Gitea moves to the end
    /// of in its own zone, or `null` to clear it.
    #[test]
    fn the_deadline_route_takes_the_day_or_null() {
        let day = "2026-12-31".parse::<DueDay>().unwrap();
        assert_eq!(
            DueDate::Set(day).body(),
            serde_json::json!({"due_date": "2026-12-31T00:00:00Z"})
        );
        assert_eq!(DueDate::Clear.body(), serde_json::json!({"due_date": null}));
    }

    #[test]
    fn an_empty_ref_is_refused() {
        assert!("  ".parse::<IssueRef>().is_err());
        assert_eq!("main".parse::<IssueRef>().unwrap().as_str(), "main");
        let clear = RefEdit { set: None, remove_ref: true };
        assert_eq!(clear.change().as_deref(), Some(""));
    }

    /// Bug this prevents: a recovered draft's board reported as "no longer there" when it is
    /// only that one side's boards could not be read (a 403, the projects unit off); the
    /// warning says which and why.
    #[test]
    fn a_saved_board_on_an_unreadable_side_says_so() {
        let slug: RepoSlug = "o/r".parse().unwrap();
        let id = ProjectId::new(9);
        let gone = saved_board_skipped(id, &slug, &[]);
        assert!(gone.contains("id:9") && gone.contains("no longer on o/r or o"), "{gone}");
        let unread = ["o's boards could not be read: forbidden (HTTP 403)".to_owned()];
        let hidden = saved_board_skipped(id, &slug, &unread);
        assert!(!hidden.contains("no longer"), "{hidden}");
        assert!(hidden.contains("id:9") && hidden.contains("forbidden (HTTP 403)"), "{hidden}");
    }

    /// Bug this prevents: a retry that names a board by a title that is on both the
    /// repository's boards and its owner's, which the retry then refuses as ambiguous. A
    /// printed command names the board by id, which always finds it.
    #[test]
    fn a_board_retry_names_the_board_by_id() {
        let board = |id: i64, title: &str| Board {
            scope: Scope::Org { name: "o".into(), host: String::new() },
            board: ProjectRef {
                id: gitea_core::types::ids::ProjectId::new(id),
                title: title.into(),
                closed: false,
                card_type: None,
                html_url: String::new(),
            },
        };
        let mut steps = FollowUps::new(
            "issue #5 was updated",
            crate::cmd::support::follow_ups::Carry::default(),
        );
        let (add, remove) = ([board(8, "Shared")], [board(4, "Shared")]);
        steps.fail("read #5 as an issue".into(), gitea_core::error::usage("boom")).unwrap();
        EditExtras { add: &add, remove: &remove, links: &[] }.skip(
            &mut steps,
            "issue",
            IssueIndex::new(5),
        );
        let e = steps.finish().unwrap_err();
        let gitea_core::ErrorKind::PartlyDone { retry, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(
            retry.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["gea issue edit 5 --add-project id:8", "gea issue edit 5 --remove-project id:4"]
        );
    }

    mod boards {
        use std::sync::Arc;

        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing as t;

        const REPO: &str = "/api/v1/repos/o/r/projects";
        const ORG: &str = "/api/v1/orgs/o/projects";

        /// `o` is an organization. The repository has boards `Roadmap` (3) and `Shared` (4), the
        /// organization `Shared` (8), `Org` (9), `roadmap` (10) and `3` (11). Board 3 has columns 30 (default) and 31, and
        /// issue 1 (database id 101) sits in 31. Pull request 2 is issue id 102, pull id 902.
        fn forge() -> Arc<FakeTransport> {
            let issue = |n: i64, id: i64, pull: &str| {
                format!(
                    r#"{{"id":{id},"number":{n},"title":"t{n}","state":"open","html_url":"https://forge.test/o/r/issues/{n}"{pull}}}"#
                )
            };
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/orgs/o",
                Canned::json(200, r#"{"username":"o"}"#),
            );
            let fake = t::on(
                fake,
                "GET",
                REPO,
                t::one_page(
                    r#"[{"id":3,"title":"Roadmap","state":"open"},{"id":4,"title":"Shared","state":"open"}]"#,
                ),
            );
            let fake = t::on(
                fake,
                "GET",
                ORG,
                t::one_page(
                    r#"[{"id":8,"title":"Shared","state":"open"},{"id":9,"title":"Org","state":"open"},{"id":10,"title":"roadmap","state":"open"},{"id":11,"title":"3","state":"open"}]"#,
                ),
            );
            let fake = t::on(
                fake,
                "GET",
                &format!("{REPO}/3/columns"),
                t::one_page(
                    r#"[{"id":30,"title":"Todo","default":true,"sorting":0},{"id":31,"title":"Doing","sorting":1}]"#,
                ),
            );
            let fake =
                t::on(fake, "GET", &format!("{REPO}/3/columns/30/issues"), t::one_page("[]"));
            let fake = t::on(
                fake,
                "GET",
                &format!("{REPO}/3/columns/31/issues"),
                t::one_page(&format!("[{}]", issue(1, 101, ""))),
            );
            let fake = t::on(
                fake,
                "GET",
                &format!("{ORG}/9/columns"),
                t::one_page(r#"[{"id":90,"title":"Todo","default":true,"sorting":0}]"#),
            );
            let fake = t::on(fake, "GET", &format!("{ORG}/9/columns/90/issues"), t::one_page("[]"));
            let fake = t::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/issues/1",
                Canned::json(200, issue(1, 101, "")),
            );
            let fake = t::on(
                fake,
                "PATCH",
                "/api/v1/repos/o/r/issues/1",
                Canned::json(200, issue(1, 101, "")),
            );
            let fake = t::on(
                fake,
                "POST",
                "/api/v1/repos/o/r/issues",
                Canned::json(201, issue(5, 105, "")),
            );
            let fake = t::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/issues/2",
                Canned::json(200, issue(2, 102, r#","pull_request":{}"#)),
            );
            let fake = t::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/pulls/2",
                Canned::json(
                    200,
                    r#"{"id":902,"number":2,"title":"p","state":"open","html_url":"https://forge.test/o/r/pulls/2"}"#,
                ),
            );
            let fake = t::on(fake, "POST", &format!("{ORG}/9/columns/90/issues/101"), t::empty());
            let fake = t::on(fake, "POST", &format!("{ORG}/9/columns/90/issues/102"), t::empty());
            let fake = t::on(fake, "POST", &format!("{REPO}/3/columns/30/issues/101"), t::empty());
            let fake =
                t::on(fake, "DELETE", &format!("{REPO}/3/columns/31/issues/101"), t::empty());
            Arc::new(fake)
        }

        fn writes(fake: &FakeTransport) -> Vec<String> {
            t::requests(fake).into_iter().filter(|r| !r.starts_with("GET")).collect()
        }

        /// Bug this prevents: an issue created and then a typo in the board title, leaving the
        /// issue without its board. Titles are found before the create.
        #[test]
        fn create_resolves_projects_before_creating() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["issue", "create", "--title", "x", "-b", "", "-p", "Nope", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            assert!(result.unwrap_err().to_string().contains("\"Nope\""));
            assert!(writes(&fake).is_empty(), "{:?}", t::requests(&fake));
        }

        /// Bug this prevents: an editor session thrown away by a board typo found only after
        /// it. Boards are found before the body is composed: the error is the board's, not the
        /// editor's.
        #[test]
        fn a_board_typo_is_refused_before_the_editor_opens() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["issue", "create", "-e", "-p", "Nope", "-R", "o/r"],
                fake,
                t::checkout,
            );
            let e = result.unwrap_err().to_string();
            assert!(e.contains("\"Nope\""), "{e}");
        }

        /// Titles match ignoring case, as `gea project` matches them.
        #[test]
        fn a_board_title_matches_ignoring_case() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["issue", "edit", "1", "--add-project", "org", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            assert_eq!(writes(&fake), ["POST /api/v1/orgs/o/projects/9/columns/90/issues/101"]);
        }

        /// The owner's boards answering 403 still finds the repository's; a title found nowhere
        /// says the owner's boards could not be read.
        #[test]
        fn an_unreadable_owner_side_counts_as_no_boards() {
            let fake = t::on(
                t::transport(),
                "GET",
                ORG,
                Canned::json(403, r#"{"message":"you may not see these"}"#),
            );
            let fake =
                t::on(fake, "GET", "/api/v1/orgs/o", Canned::json(200, r#"{"username":"o"}"#));
            let fake = Arc::new(t::on(
                fake,
                "GET",
                REPO,
                t::one_page(r#"[{"id":3,"title":"Roadmap","state":"open"}]"#),
            ));
            let known = |title: &str| {
                let (result, _) = t::run_captured(
                    &[
                        "issue",
                        "create",
                        "--title",
                        "x",
                        "-b",
                        "",
                        "-p",
                        title,
                        "--dry-run",
                        "-R",
                        "o/r",
                    ],
                    fake.clone(),
                    t::checkout,
                );
                result
            };
            // Found, so the create is reached, and withheld by the dry run.
            let found = known("Roadmap");
            assert!(
                found.as_ref().map_or_else(gitea_core::dry_run::withheld, |()| true),
                "{found:?}"
            );
            let e = known("Nope").unwrap_err().to_string();
            assert!(e.contains("could not be read"), "{e}");
        }

        /// Bug this prevents: an issue created, then a board of another user's that nobody but
        /// that user can write to. Such a board is never picked, and the refusal says why.
        #[test]
        fn another_users_boards_are_never_picked() {
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/orgs/o",
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            );
            let fake = t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
            let fake = Arc::new(t::on(
                fake,
                "GET",
                REPO,
                t::one_page(r#"[{"id":3,"title":"Roadmap","state":"open"}]"#),
            ));
            let (result, _) = t::run_captured(
                &["issue", "create", "--title", "x", "-b", "", "-p", "Theirs", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            let e = result.unwrap_err().to_string();
            assert!(e.contains("only o can put an issue on them"), "{e}");
            assert!(writes(&fake).is_empty());
            assert!(
                t::requests(&fake).iter().all(|r| !r.contains("/users/o/projects")),
                "{:?}",
                t::requests(&fake)
            );
        }

        /// `create -w` refuses what the page it opens cannot carry, before any request.
        #[test]
        fn create_web_refuses_what_the_page_cannot_carry() {
            for argv in [
                &["issue", "create", "-w", "--title", "x", "-p", "Roadmap", "-R", "o/r"][..],
                &["pr", "create", "-w", "--deadline", "2026-12-31", "-R", "o/r"][..],
            ] {
                let fake = forge();
                let (result, _) = t::run_captured(argv, fake.clone(), t::checkout);
                let e = result.unwrap_err();
                assert_eq!(e.exit_code(), 2, "{argv:?}");
                assert!(e.to_string().contains("cannot carry"), "{e}");
                assert!(fake.calls().is_empty(), "{argv:?}");
            }
        }

        /// A title on both the repository's boards and the owner's is refused, naming both and
        /// offering the id.
        #[test]
        fn a_title_on_repo_and_owner_boards_is_ambiguous() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["issue", "edit", "1", "--add-project", "Shared", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            let e = result.unwrap_err().to_string();
            assert!(e.contains("id:4") && e.contains("id:8") && e.contains("id:N"), "{e}");
            assert!(writes(&fake).is_empty(), "{:?}", t::requests(&fake));
        }

        /// Bug this prevents: `--add-project Roadmap` refused as ambiguous because the owner has
        /// a `roadmap`. The exact-case title wins, as it does on one side.
        #[test]
        fn an_exact_case_title_wins_over_the_other_sides_case_insensitive_one() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["issue", "edit", "1", "--remove-project", "Roadmap", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            let requests = t::requests(&fake);
            assert!(
                requests.iter().any(|r| r.contains(&format!("{REPO}/3/columns"))),
                "{requests:?}"
            );
            assert!(!requests.iter().any(|r| r.contains("/projects/10")), "{requests:?}");
        }

        /// `id:N` is a board's id and nothing else; bare digits that are both a title and an id
        /// are refused rather than guessed.
        #[test]
        fn id_prefix_is_an_id_and_bare_digits_on_both_are_refused() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["issue", "edit", "1", "--add-project", "id:9", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            assert_eq!(writes(&fake), ["POST /api/v1/orgs/o/projects/9/columns/90/issues/101"]);

            // `3` is the title of board 11 and the id of board 3.
            let fake = forge();
            let (result, _) = t::run_captured(
                &["issue", "edit", "1", "--add-project", "3", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            let e = result.unwrap_err().to_string();
            assert!(e.contains("id:3") && e.contains("id:11"), "{e}");
            assert!(writes(&fake).is_empty());

            // `id:` with no such board is not found, never a title.
            let (result, _) = t::run_captured(
                &["issue", "edit", "1", "--add-project", "id:77", "-R", "o/r"],
                forge(),
                t::checkout,
            );
            assert!(result.is_err());
        }

        /// Bug this prevents: `--add-project Org --remove-project id:9`, one board on both
        /// sides, putting the issue on it and taking it off again. Refused before any write.
        #[test]
        fn one_board_on_both_sides_is_refused() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &[
                    "issue",
                    "edit",
                    "1",
                    "--add-project",
                    "Org",
                    "--remove-project",
                    "id:9",
                    "-R",
                    "o/r",
                ],
                fake.clone(),
                t::checkout,
            );
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(writes(&fake).is_empty());
        }

        /// A board's id picks it whatever its title: the way out of two boards with one title.
        #[test]
        fn a_board_id_is_accepted() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["issue", "edit", "1", "--add-project", "9", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            assert_eq!(writes(&fake), ["POST /api/v1/orgs/o/projects/9/columns/90/issues/101"]);
        }

        /// Adding a board the issue is already on writes nothing; an owner's board gets a card
        /// in its default column, by the issue's database id.
        #[test]
        fn add_project_skips_a_board_already_holding_it() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &[
                    "issue",
                    "edit",
                    "1",
                    "--add-project",
                    "Roadmap",
                    "--add-project",
                    "Org",
                    "-R",
                    "o/r",
                ],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            assert_eq!(writes(&fake), ["POST /api/v1/orgs/o/projects/9/columns/90/issues/101"]);
        }

        /// Removing finds the column that holds the issue, wherever it is on the board.
        #[test]
        fn remove_project_finds_the_column_holding_the_issue() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["issue", "edit", "1", "--remove-project", "Roadmap", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            assert_eq!(
                writes(&fake),
                ["DELETE /api/v1/repos/o/r/projects/3/columns/31/issues/101"]
            );
        }

        /// Bug this prevents: a pull request's card made with `PullRequest.id` (902), which
        /// names some other issue or none. The card routes take its issue id (102).
        #[test]
        fn pr_cards_use_the_issue_id_not_the_pull_id() {
            let fake = forge();
            let (result, _) = t::run_captured(
                &["pr", "edit", "2", "--add-project", "Org", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            result.unwrap();
            assert_eq!(writes(&fake), ["POST /api/v1/orgs/o/projects/9/columns/90/issues/102"]);
        }

        /// The same title on both sides is refused before any request.
        #[test]
        fn add_and_remove_the_same_project_is_a_usage_error() {
            for group in ["issue", "pr"] {
                let fake = forge();
                let (result, _) = t::run_captured(
                    &[
                        group,
                        "edit",
                        "1",
                        "--add-project",
                        "Org",
                        "--remove-project",
                        "org",
                        "-R",
                        "o/r",
                    ],
                    fake.clone(),
                    t::checkout,
                );
                assert_eq!(result.unwrap_err().exit_code(), 2);
                assert!(fake.calls().is_empty(), "{group}: {:?}", t::requests(&fake));
            }
        }
    }
}
