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
use gitea_core::error::Result;
use gitea_core::error::render::Command;
use gitea_core::types::ids::IssueIndex;
use gitea_core::types::{RepoSlug, Timestamp};
use gitea_model::Issue;
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

use super::shared::{self, Change, Direction};
use crate::args::{DueDay, Refusal};
use crate::cmd::project::model::ProjectRef;
use crate::cmd::project::ops::{self as project, Scope};
use crate::cmd::support::follow_ups::FollowUps;
use crate::cmd::support::{self, Compare, SetEdit};
use crate::output::Term;

// ------------------------------------------------------------------------------- due date

/// A due-date change: a date, or a clear. Never both: Gitea reads `unset_due_date` first, so a
/// body carrying both would clear a date the user asked to set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DueDate {
    Set(DueDay),
    Clear,
}

impl Serialize for DueDate {
    /// `{"due_date": ".."}` or `{"unset_due_date": true}`, to be flattened into a patch body.
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(1))?;
        match self {
            // Written at the offset Gitea keeps an edited due date on its day from.
            Self::Set(day) => map.serialize_entry("due_date", &day.edit_form())?,
            Self::Clear => map.serialize_entry("unset_due_date", &true)?,
        }
        map.end()
    }
}

/// `--deadline` on `create`.
#[derive(Debug, Default, ClapArgs)]
pub struct DeadlineArg {
    /// Due date: YYYY-MM-DD, or an RFC 3339 timestamp whose date is taken as written
    #[arg(long, value_name = "DATE")]
    pub deadline: Option<DueDay>,
}

impl DeadlineArg {
    /// The due date a create sends: the instant on its day everywhere ([`DueDay::instant`]).
    pub fn due(&self) -> Option<Timestamp> {
        self.deadline.map(DueDay::instant)
    }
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
    /// Put it on this project board, by title (or id): the repository's, or its owner's.
    /// Repeatable
    #[arg(short = 'p', long = "project", value_name = "TITLE")]
    pub projects: Vec<String>,
}

/// `--add-project` and `--remove-project` on `edit`.
#[derive(Debug, Default, ClapArgs)]
pub struct ProjectsEdit {
    /// Put it on this project board, by title (or id). Repeatable
    #[arg(long, value_name = "TITLE")]
    pub add_project: Vec<String>,

    /// Take it off this project board, by title (or id). Repeatable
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
    titles: &[String],
) -> Result<Vec<Board>> {
    if titles.is_empty() {
        return Ok(Vec::new());
    }
    let known = project::IssueBoards::of(api, slug).await?;
    let mut boards = Vec::with_capacity(titles.len());
    for title in titles {
        match known.lookup(title)? {
            Some((scope, board)) => boards.push(Board { scope, board }),
            None => support::warn(&format!(
                "the draft's board {title:?} is no longer on {slug} or {}; skipping it",
                slug.owner
            )),
        }
    }
    Ok(boards)
}

impl ProjectsEdit {
    /// The boards to join and to leave, all found before anything is written.
    pub async fn find(&self, api: &Api, slug: &RepoSlug) -> Result<(Vec<Board>, Vec<Board>)> {
        if self.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let known = project::IssueBoards::of(api, slug).await?;
        Ok((found(&known, &self.add_project)?, found(&known, &self.remove_project)?))
    }
}

fn found(known: &project::IssueBoards, titles: &[String]) -> Result<Vec<Board>> {
    titles
        .iter()
        .map(|title| known.find(title).map(|(scope, board)| Board { scope, board }))
        .collect()
}

/// Put `issue` on each board of `add` and take it off each of `remove`.
///
/// `issue` is an issue or a pull request **as an issue** (`get_issue(pr.number)`): the card
/// routes take an issue's database id, which for a pull request is not `PullRequest.id`. A board
/// already holding it (or, for a removal, not holding it) is a note on stderr and no write.
pub async fn apply_projects(
    api: &Api,
    term: &Term,
    issue: &Issue,
    add: &[Board],
    remove: &[Board],
) -> Result<()> {
    for board in add {
        place(api, term, issue, board).await?;
    }
    for board in remove {
        unplace(api, term, issue, board).await?;
    }
    Ok(())
}

/// Put `issue` on `board`, in its default column; a note and no write when it is there already.
pub async fn place(api: &Api, term: &Term, issue: &Issue, board: &Board) -> Result<()> {
    let Board { scope, board } = board;
    let view = project::view(api, scope, board).await?;
    if project::column_holding(&view, issue.id).is_some() {
        support::note(term, &format!("#{} is already on {:?}", issue.number, board.title));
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
        support::note(term, &format!("#{} is not on {:?}", issue.number, board.title));
        return Ok(());
    };
    project::remove_card(api, scope, board.id, column, issue.id).await
}

impl Board {
    /// The board's title, as Gitea has it.
    pub fn title(&self) -> &str {
        &self.board.title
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

/// Write every one of `links` for `this`, saying each on stderr.
pub async fn write_links(
    api: &Api,
    slug: &RepoSlug,
    term: &Term,
    this: IssueIndex,
    links: &[Link],
) -> Result<()> {
    if links.is_empty() {
        return Ok(());
    }
    let current = current_links(api, slug, this).await?;
    for link in links {
        write_link(api, slug, term, this, *link, &current).await?;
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
                        e.kind(),
                        gitea_core::ErrorKind::ResourceNotFound { .. }
                            | gitea_core::ErrorKind::RepoNotFound { .. }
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

// ------------------------------------------------------------------------- after a create

/// What a create puts in place once the issue exists, found before it was created.
#[derive(Debug, Clone, Copy)]
pub struct Extras<'a> {
    pub boards: &'a [Board],
    pub links: &'a [Link],
}

/// The steps a create takes once `issue` exists: each board, then each dependency, every one
/// recorded in `steps` with the `gea {group} edit` command that retries it. They are independent,
/// so a failure does not stop the rest.
pub async fn after_create(
    steps: &mut FollowUps,
    api: &Api,
    slug: &RepoSlug,
    term: &Term,
    group: &str,
    issue: &Issue,
    Extras { boards, links }: Extras<'_>,
) -> Result<()> {
    let n = issue.number;
    for board in boards {
        let title = board.title();
        steps.record(
            format!("put it on {title:?}"),
            Command::new(&format!("{group} edit {n}")).flag_value("--add-project", title),
            place(api, term, issue, board).await,
        )?;
    }
    // A new issue has no dependencies yet, so there is nothing to read first.
    let none = (Vec::new(), Vec::new());
    for link in links {
        steps.record(
            link.describe(),
            Command::new(&format!("{group} edit {n}")).flag(&link.flag()),
            write_link(api, slug, term, n, *link, &none).await,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a body with both fields, which Gitea reads as a clear.
    #[test]
    fn due_date_and_unset_are_never_sent_together() {
        let day = "2026-12-31".parse::<DueDay>().unwrap();
        assert_eq!(
            serde_json::to_value(DueDate::Set(day)).unwrap(),
            serde_json::json!({"due_date": "2026-12-31T23:59:59+13:00"})
        );
        assert_eq!(
            serde_json::to_value(DueDate::Clear).unwrap(),
            serde_json::json!({"unset_due_date": true})
        );
    }

    #[test]
    fn an_empty_ref_is_refused() {
        assert!("  ".parse::<IssueRef>().is_err());
        assert_eq!("main".parse::<IssueRef>().unwrap().as_str(), "main");
        let clear = RefEdit { set: None, remove_ref: true };
        assert_eq!(clear.change().as_deref(), Some(""));
    }

    mod boards {
        use std::sync::Arc;

        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing as t;

        const REPO: &str = "/api/v1/repos/o/r/projects";
        const ORG: &str = "/api/v1/orgs/o/projects";

        /// `o` is an organization. The repository has boards `Roadmap` (3) and `Shared` (4), the
        /// organization `Shared` (8), `Org` (9) and `roadmap` (10). Board 3 has columns 30 (default) and 31, and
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
                    r#"[{"id":8,"title":"Shared","state":"open"},{"id":9,"title":"Org","state":"open"},{"id":10,"title":"roadmap","state":"open"}]"#,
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
                Canned::json(404, r#"{"message":"not found"}"#),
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
            assert!(e.contains("id 4") && e.contains("id 8") && e.contains("its id"), "{e}");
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
