//! The REST operations behind `gea project`, and the title→id resolution they all need.
//!
//! # Why every verb resolves a title
//!
//! Gitea's project routes are `/projects/{id}` and `/projects/{id}/columns/{column_id}`. Nobody
//! knows that `Roadmap` is 3 or that its `Done` column is 12, and a command that demanded those
//! numbers would be `gea raw` with extra steps. So each verb reads the listing (or the board) and
//! maps the name the user typed onto the id the route wants.
//!
//! An **ambiguous** name is refused with the matches listed, never guessed. Gitea is perfectly
//! willing to hold two boards called `Roadmap`, exactly as it holds two milestones called `1.0`
//! — which real testing found, and which is why `gea milestone` established this rule first.
//!
//! # History
//!
//! Gitea had no REST API for projects before 28, so this module used to drive the web routes
//! behind the board UI with a session cookie and scrape the board's HTML. Gitea 28 added the API
//! and this moved onto it, as `docs/layers.md` planned: the commands now need only a token, and
//! the markup parser and its captured fixtures are gone.

use futures::{StreamExt, TryStreamExt};
use gitea_client::Api;
use gitea_core::error::render::{Command, command_with};
use gitea_core::error::{Error, ErrorKind, Result, usage};
use gitea_core::types::ids::{ColumnId, IssueId, ProjectId};
use gitea_core::types::{HexColor, RepoSlug};
use gitea_model::{
    CreateProjectColumnOption, CreateProjectOption, EditProjectColumnOption, EditProjectOption,
    EditProjectOptionState, MoveProjectColumnsOption, MoveProjectIssueOption,
};

use super::model::{Board, Card, CardType, Column, ProjectRef};
use crate::args::{ColorEdit, StateFilter};
use crate::cmd::support::resolve::same_name_ci;
use crate::cmd::support::resolve::{Matching, Miss, pick};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// The most boards, columns or cards one listing is drained to. A board with more than this is
/// not something a terminal table serves, and an unbounded walk is a hang waiting to happen.
const RESOLVE_CAP: usize = 1000;

/// Whose boards: a repository's, an organization's, the signed-in user's, or — read-only —
/// another user's.
///
/// Gitea serves the same API under `/repos/{o}/{r}/projects`, `/orgs/{org}/projects` and
/// `/user/projects`. A user's boards can be *managed* only by that user, through `/user`;
/// anyone else gets the public listing at `/users/{u}/projects` and nothing more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// A repository's boards; `host` as saved, for the `--host` a suggested command carries.
    Repo { owner: String, repo: String, host: String },
    /// An organisation's boards.
    Org { name: String, host: String },
    /// The signed-in user's boards; `name` as `--owner` spelled it.
    Me { name: String, host: String },
    /// Another user's boards, which can only be listed.
    User { name: String, host: String },
}

impl Scope {
    /// `gea <words> <operands>` acting on this scope's boards again, wherever it is pasted,
    /// through [`command_with`]: with `--host <saved> -R owner/name` for the repository's, and
    /// `--host <saved> --owner X` for an organisation's or a user's. `operands` (titles the user
    /// or the server gave) are quoted.
    pub fn command(&self, words: &str, operands: &[&str]) -> Command {
        self.command_numbering(words, operands, None)
    }

    /// [`Scope::command`] whose `words` carry an issue number, which an owner's boards do not
    /// number: `-R numbered` says which repository's issue it is. A repository's boards number
    /// it already, so `numbered` is not used for them.
    pub fn command_numbering(
        &self,
        words: &str,
        operands: &[&str],
        numbered: Option<&RepoSlug>,
    ) -> Command {
        match self {
            Self::Repo { owner, repo, host } => {
                let slug = RepoSlug::new(owner.clone(), repo.clone());
                command_with(words, operands, Some(host), Some(&slug))
            }
            Self::Org { name, host } | Self::Me { name, host } | Self::User { name, host } => {
                command_with(words, operands, Some(host), numbered).flag_value("--owner", name)
            }
        }
    }
}

/// How a command lets the user name a board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    /// A title only: the command has no `--id`.
    Title,
    /// A title, or the board `--id` names when one is given.
    TitleOrId(Option<ProjectId>),
}

impl Scope {
    /// `--owner` names an organization or a user, and the API addresses the two differently,
    /// so which one it is gets asked rather than assumed.
    pub async fn resolve(
        rt: &Runtime,
        globals: &GlobalOpts,
        api: &Api,
        owner: Option<&str>,
    ) -> Result<Self> {
        let host = rt.host().to_string();
        let Some(owner) = owner else {
            let repo = rt.repo(globals)?;
            return Ok(Self::of_repo(&repo.slug, &host));
        };
        Self::of_owner(api, owner, &host).await
    }

    /// A repository's own boards, on `host` as saved.
    pub fn of_repo(slug: &RepoSlug, host: &str) -> Self {
        Self::Repo { owner: slug.owner.clone(), repo: slug.name.clone(), host: host.to_owned() }
    }

    /// The boards of `owner`: an organization's, yours, or another user's (read-only).
    pub async fn of_owner(api: &Api, owner: &str, host: &str) -> Result<Self> {
        let host = host.to_owned();
        match api.org().get(owner).await {
            Ok(_) => return Ok(Self::Org { name: owner.to_owned(), host }),
            Err(e) if e.is_not_found() => {}
            Err(e) => return Err(e),
        }
        let me = api.user().get_current().await?;
        let name = owner.to_owned();
        if same_name_ci(&me.login, owner) {
            Ok(Self::Me { name, host })
        } else {
            Ok(Self::User { name, host })
        }
    }
}

/// Run one project operation at whichever owner the scope names.
///
/// The three route families take the same arguments after their owner prefix, and the
/// generated user methods are the repository ones with a `current_` prefix, so one macro keeps
/// each operation written once rather than three times.
macro_rules! at {
    ($api:expr, $scope:expr, $repo_fn:ident / $user_fn:ident ( $($arg:expr),* $(,)? )) => {
        match $scope {
            Scope::Repo { owner, repo, .. } => $api.repo().$repo_fn(owner, repo, $($arg),*).await,
            Scope::Org { name: org, .. } => $api.org().$repo_fn(org, $($arg),*).await,
            Scope::Me { .. } => $api.user().$user_fn($($arg),*).await,
            Scope::User { name, host } => Err(read_only(name, host)),
        }
    };
}

/// The same, for the streaming listings, which are collected rather than awaited.
macro_rules! all {
    ($api:expr, $scope:expr, $repo_fn:ident / $user_fn:ident ( $($arg:expr),* $(,)? )) => {
        match $scope {
            Scope::Repo { owner, repo, .. } => {
                $api.repo().$repo_fn(owner, repo, $($arg,)* &Default::default())
                    .take(RESOLVE_CAP).try_collect().await
            }
            Scope::Org { name: org, .. } => {
                $api.org().$repo_fn(org, $($arg,)* &Default::default())
                    .take(RESOLVE_CAP).try_collect().await
            }
            Scope::Me { .. } => {
                $api.user().$user_fn($($arg,)* &Default::default())
                    .take(RESOLVE_CAP).try_collect().await
            }
            Scope::User { name, host } => Err(read_only(name, host)),
        }
    };
}

/// Every board in one state.
pub async fn list(api: &Api, scope: &Scope, state: StateFilter) -> Result<Vec<ProjectRef>> {
    let state = Some(state.as_query().to_owned());
    let boards: Vec<gitea_model::Project> = match scope {
        Scope::Repo { owner, repo, .. } => {
            let q = gitea_client::query::RepoListProjectsQuery { state, ..Default::default() };
            api.repo().list_projects(owner, repo, &q).take(RESOLVE_CAP).try_collect().await?
        }
        Scope::Org { name: org, .. } => {
            let q = gitea_client::query::OrgListProjectsQuery { state, ..Default::default() };
            api.org().list_projects(org, &q).take(RESOLVE_CAP).try_collect().await?
        }
        Scope::Me { .. } => {
            let q =
                gitea_client::query::UserCurrentListProjectsQuery { state, ..Default::default() };
            api.user().current_list_projects(&q).take(RESOLVE_CAP).try_collect().await?
        }
        Scope::User { name, .. } => {
            let q = gitea_client::query::UserListProjectsQuery { state, ..Default::default() };
            api.user().list_projects(name, &q).take(RESOLVE_CAP).try_collect().await?
        }
    };
    Ok(boards.into_iter().map(ProjectRef::from).collect())
}

/// The board a user named, by title or by `--id`.
pub async fn find(api: &Api, scope: &Scope, name: &str, by: By) -> Result<ProjectRef> {
    // Closed boards are searched too: closing one must not make it unreachable, which is the
    // rule `gea milestone list -s all` already follows.
    let all = list(api, scope, StateFilter::All).await?;
    find_in(&all, scope, name, by).cloned()
}

/// [`find`] in a listing already read. Titles match as every lookup by name does: ignoring
/// case, an exact match winning, ambiguous when no single board matches exactly and several
/// match ignoring case.
pub fn find_in<'a>(
    all: &'a [ProjectRef],
    scope: &Scope,
    name: &str,
    by: By,
) -> Result<&'a ProjectRef> {
    if let By::TitleOrId(Some(id)) = by {
        let board = all
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| not_found(&format!("no board with id {id}")))?;
        // `--id` picks between boards the title names; a title naming another board is a
        // mistake, and acting on the id alone would change the wrong board.
        if !same_name_ci(&board.title, name) {
            return Err(usage(format!(
                "board {id} is called {}, not {}; give its title with --id, or drop --id",
                crate::output::table::defang_quoted_prose(&board.title),
                crate::output::table::defang_quoted_prose(name)
            )));
        }
        return Ok(board);
    }
    pick(all, name, |p| p.title.as_str(), Matching::IgnoreCase).map_err(|miss| match miss {
        Miss::None { .. } => not_found(&format!(
            "no board called {}",
            crate::output::table::defang_quoted_prose(name)
        )),
        Miss::Ambiguous { hits } => ambiguous(scope, name, &hits, by),
    })
}

/// Several boards a title names and no single one exactly, when looking one up: `--id` picks
/// one where the command takes it, and elsewhere the way out is renaming one of them.
pub fn ambiguous(scope: &Scope, name: &str, hits: &[&ProjectRef], by: By) -> Error {
    let what = matching(name, hits);
    match by {
        By::TitleOrId(_) => usage(format!("{what}. Name one with --id <ID>.")),
        By::Title => usage(format!("{what}; {}", rename_one(scope, name, hits))),
    }
}

/// Several boards a new title would clash with and no single one exactly, before creating or
/// renaming one: `--id` would not help (it names the board being changed, if any), so the way
/// out is another title or renaming one of them.
pub fn clash(scope: &Scope, name: &str, hits: &[&ProjectRef]) -> Error {
    usage(format!(
        "{}; pick another title, or {}",
        matching(name, hits),
        rename_one(scope, name, hits)
    ))
}

/// `N boards match "x" ignoring case (ids 1, 2)`: true of boards that differ only in case and
/// of boards with the very same title alike.
fn matching(name: &str, hits: &[&ProjectRef]) -> String {
    let ids = hits.iter().map(|p| p.id.to_string()).collect::<Vec<_>>().join(", ");
    format!(
        "{} boards match {} ignoring case (ids {ids})",
        hits.len(),
        crate::output::table::defang_quoted_prose(name)
    )
}

/// The advice to rename one of `hits`, as a command that acts on the same boards.
fn rename_one(scope: &Scope, name: &str, hits: &[&ProjectRef]) -> String {
    // raw on purpose: the title goes into a printed command, which `Command` defangs
    format!(
        "rename one of them with `{}`",
        scope
            .command("project edit", &[hits.first().map_or(name, |p| p.title.as_str())])
            .flag("--id <ID> --title <NEW>")
    )
}

/// A board's full contents: its columns in order, and each column's cards.
pub async fn view(api: &Api, scope: &Scope, board: &ProjectRef) -> Result<Board> {
    let mut columns: Vec<gitea_model::ProjectColumn> =
        all!(api, scope, list_project_columns / current_list_project_columns(board.id.get()))?;
    columns.sort_by_key(|c| (c.sorting, c.id));
    let mut out = Vec::with_capacity(columns.len());
    for column in columns {
        let issues: Vec<gitea_model::Issue> = all!(
            api,
            scope,
            list_project_column_issues
                / current_list_project_column_issues(board.id.get(), column.id)
        )?;
        out.push(Column::new(column, issues.into_iter().map(Card::from).collect()));
    }
    Ok(Board { id: board.id, title: board.title.clone(), card_type: board.card_type, columns: out })
}

/// A column on a board, by title.
pub fn column_of(board: &Board, name: &str) -> Result<ColumnId> {
    pick(&board.columns, name, |c| c.title.as_str(), Matching::Exact).map(|c| c.id).map_err(
        |miss| match miss {
            Miss::None { known } => not_found(&format!(
                "no column called {} on {}. It has: {}",
                crate::output::table::defang_quoted_prose(name),
                crate::output::table::defang_quoted_prose(&board.title),
                // The server's titles, each quoted and defanged as prose, so a comma in one
                // cannot pass for two.
                known
                    .iter()
                    .map(|t| crate::output::table::defang_quoted_prose(t))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            Miss::Ambiguous { hits } => usage(format!(
                "{} columns on {} are called {}; rename one",
                hits.len(),
                crate::output::table::defang_quoted_prose(&board.title),
                crate::output::table::defang_quoted_prose(name)
            )),
        },
    )
}

pub async fn create(
    api: &Api,
    scope: &Scope,
    title: &str,
    description: &str,
    template: &str,
    card_type: CardType,
) -> Result<ProjectRef> {
    let body = CreateProjectOption {
        title: title.to_owned(),
        description: Some(description.to_owned()),
        template_type: Some(template.to_owned()),
        card_type: Some(card_type.as_gitea().to_owned()),
    };
    let made: gitea_model::Project =
        at!(api, scope, create_project / current_create_project(&body))?;
    Ok(made.into())
}

pub async fn set_state(api: &Api, scope: &Scope, id: ProjectId, closed: bool) -> Result<()> {
    let state = if closed { EditProjectOptionState::Closed } else { EditProjectOptionState::Open };
    let body = EditProjectOption { state: Some(state), ..Default::default() };
    let _: gitea_model::Project =
        at!(api, scope, edit_project / current_edit_project(id.get(), &body))?;
    Ok(())
}

/// The fields `project edit` (and `create --update-existing`) change; `None` leaves one alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectPatch {
    pub title: Option<String>,
    pub description: Option<String>,
    pub card_type: Option<CardType>,
}

impl ProjectPatch {
    /// Whether there is anything to send.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Change a board's title, description or card type. The body is sparse, so its state and
/// everything else stay as they are.
pub async fn edit(
    api: &Api,
    scope: &Scope,
    id: ProjectId,
    patch: &ProjectPatch,
) -> Result<ProjectRef> {
    let body = EditProjectOption {
        title: patch.title.clone(),
        description: patch.description.clone(),
        card_type: patch.card_type.map(|t| t.as_gitea().to_owned()),
        state: None,
    };
    let edited: gitea_model::Project =
        at!(api, scope, edit_project / current_edit_project(id.get(), &body))?;
    Ok(edited.into())
}

pub async fn delete(api: &Api, scope: &Scope, id: ProjectId) -> Result<()> {
    at!(api, scope, delete_project / current_delete_project(id.get()))
}

pub async fn add_column(
    api: &Api,
    scope: &Scope,
    id: ProjectId,
    title: &str,
    color: Option<&HexColor>,
) -> Result<()> {
    let body = CreateProjectColumnOption {
        title: title.to_owned(),
        color: color.map(HexColor::to_string),
    };
    let _: gitea_model::ProjectColumn =
        at!(api, scope, create_project_column / current_create_project_column(id.get(), &body))?;
    Ok(())
}

/// Rename or recolour a column. The body is a partial update, so only what changes is sent and
/// the column's position is left alone.
pub async fn edit_column(
    api: &Api,
    scope: &Scope,
    id: ProjectId,
    column: ColumnId,
    title: Option<&str>,
    color: Option<&ColorEdit>,
) -> Result<()> {
    let body = EditProjectColumnOption {
        title: title.map(str::to_owned),
        // Gitea stores what it is sent, so `""` is how a colour is cleared.
        color: color.map(|c| c.as_api().to_owned()),
        sorting: None,
    };
    let _: gitea_model::ProjectColumn = at!(
        api,
        scope,
        edit_project_column / current_edit_project_column(id.get(), column.get(), &body)
    )?;
    Ok(())
}

/// Write a new column order for a whole board.
pub async fn reorder_columns(
    api: &Api,
    scope: &Scope,
    id: ProjectId,
    ordered: &[ColumnId],
) -> Result<()> {
    let body = MoveProjectColumnsOption { column_ids: ordered.iter().map(|c| c.get()).collect() };
    at!(api, scope, move_project_columns / current_move_project_columns(id.get(), &body))
}

pub async fn delete_column(api: &Api, scope: &Scope, id: ProjectId, column: &Column) -> Result<()> {
    // Checked here rather than left to the server, so the refusal says what to do about it.
    if column.default {
        return Err(usage(format!(
            "{} is the board's default column, where issues land when no column is given, and \
             Gitea will not delete it. Make another column the default first.",
            crate::output::table::defang_quoted_prose(&column.title)
        )));
    }
    at!(
        api,
        scope,
        delete_project_column / current_delete_project_column(id.get(), column.id.get())
    )
}

/// Put an issue on a board, in `column`.
///
/// Unlike the web route this replaced, which *set* an issue's whole collection of boards and so
/// had to be sent the ones it was already on, the API adds one placement and leaves the issue's
/// other boards alone.
pub async fn add_card(
    api: &Api,
    scope: &Scope,
    id: ProjectId,
    column: ColumnId,
    issue: IssueId,
) -> Result<()> {
    let (id, column, issue) = (id.get(), column.get(), issue.get());
    at!(
        api,
        scope,
        add_issue_to_project_column / current_add_issue_to_project_column(id, column, issue)
    )
}

/// Take an issue off a board: out of `column`, the one holding it.
pub async fn remove_card(
    api: &Api,
    scope: &Scope,
    id: ProjectId,
    column: ColumnId,
    issue: IssueId,
) -> Result<()> {
    let (id, column, issue) = (id.get(), column.get(), issue.get());
    at!(
        api,
        scope,
        remove_issue_from_project_column
            / current_remove_issue_from_project_column(id, column, issue)
    )
}

/// The column of `board` that holds `issue`, if any.
pub fn column_holding(board: &Board, issue: IssueId) -> Option<ColumnId> {
    board.columns.iter().find(|c| c.cards.iter().any(|card| card.id == issue)).map(|c| c.id)
}

/// The boards an issue in a repository can join: the repository's own, and its owner's (an
/// organization's or a user's), read once for any number of titles.
#[derive(Debug)]
pub struct IssueBoards {
    slug: RepoSlug,
    repo: Side,
    owner: Side,
}

/// One side of [`IssueBoards`]: its scope and boards, or why they could not be read.
#[derive(Debug)]
enum Side {
    Read(Scope, Vec<ProjectRef>),
    /// A 404 or 403 reading this side: the projects unit is off, or the boards are not yours to
    /// see. Not an error while the title is found on the other side.
    Unreadable(Error),
    /// Another user's boards: only that user can put an issue on them, so they are not searched
    /// and a title there is never picked, before anything is created.
    Unwritable(String),
}

impl Side {
    fn of(listing: Result<(Scope, Vec<ProjectRef>)>) -> Result<Self> {
        match listing {
            Ok((Scope::User { name, .. }, _)) => Ok(Self::Unwritable(name)),
            Ok((scope, boards)) => Ok(Self::Read(scope, boards)),
            Err(e) if e.is_not_found() || matches!(e.kind(), ErrorKind::Forbidden { .. }) => {
                Ok(Self::Unreadable(e))
            }
            Err(e) => Err(e),
        }
    }

    /// The board titled `title` on this side, matched ignoring case (an exact-case title
    /// wins), with whether the case matched too. `gea project` itself matches exactly; an
    /// issue's `--project` is typed in passing, so it forgives case where nothing is ambiguous.
    fn titled(&self, title: &str) -> Result<Option<(Scope, ProjectRef, bool)>> {
        let Self::Read(scope, boards) = self else { return Ok(None) };
        match pick(boards, title, |p| p.title.as_str(), Matching::IgnoreCase) {
            Ok(hit) => Ok(Some((scope.clone(), hit.clone(), hit.title == title))),
            Err(Miss::None { .. }) => Ok(None),
            Err(Miss::Ambiguous { hits }) => Err(usage(format!(
                "{} boards are called {} ({}); pass id:N instead",
                hits.len(),
                crate::output::table::defang_quoted_prose(title),
                hits.iter().map(|p| format!("id:{}", p.id)).collect::<Vec<_>>().join(", ")
            ))),
        }
    }

    /// The board whose id is `id` on this side.
    fn with_id(&self, id: ProjectId) -> Option<(Scope, ProjectRef)> {
        let Self::Read(scope, boards) = self else { return None };
        boards.iter().find(|p| p.id == id).map(|p| (scope.clone(), p.clone()))
    }

    /// Why this side was not searched, for a title found nowhere.
    fn unread(&self, whose: &str) -> Option<String> {
        match self {
            Self::Read(..) => None,
            Self::Unreadable(e) => Some(format!("{whose} boards could not be read: {e}")),
            Self::Unwritable(user) => Some(format!(
                "{whose} boards are {user}'s, and only {user} can put an issue on them"
            )),
        }
    }
}

impl IssueBoards {
    /// Read both listings, closed boards included. A side that answers 404 or 403 counts as
    /// having no boards, so a repository whose owner's boards you cannot see still finds its own.
    pub async fn of(api: &Api, slug: &RepoSlug) -> Result<Self> {
        // The instance the command talks to, for the `--host` a suggested command carries.
        let host = crate::session::instance().unwrap_or_default();
        let repo = Scope::of_repo(slug, &host);
        let read_repo = async { Ok((repo.clone(), list(api, &repo, StateFilter::All).await?)) };
        let read_owner = async {
            let owner = Scope::of_owner(api, &slug.owner, &host).await?;
            // Another user's boards are never written to, so they are not read either.
            if let Scope::User { .. } = owner {
                return Ok((owner, Vec::new()));
            }
            let boards = list(api, &owner, StateFilter::All).await?;
            Ok((owner, boards))
        };
        let (in_repo, in_owner) = futures::join!(read_repo, read_owner);
        Ok(Self { slug: slug.clone(), repo: Side::of(in_repo)?, owner: Side::of(in_owner)? })
    }

    /// The board called `title`, ignoring case: the repository's or the owner's. On both, the
    /// one whose case matches too wins; otherwise the title is ambiguous, and refused with both
    /// listed rather than guessed. A title no board has that is a board's id picks that board,
    /// which is the way out of two boards with one title.
    pub fn find(&self, title: &str) -> Result<(Scope, ProjectRef)> {
        let slug = &self.slug;
        match self.lookup(title)? {
            Some(hit) => Ok(hit),
            None => {
                let unread = self.unread();
                let host = crate::session::instance();
                let list = |repo| command_with("project list", &[], host.as_deref(), repo);
                let mut message = format!(
                    "neither {slug} nor {} has a board called {}; `{}` and `{}` list \
                     them",
                    slug.owner,
                    crate::output::table::defang_quoted_prose(title),
                    list(Some(slug)),
                    list(None).flag_value("--owner", &slug.owner),
                );
                if !unread.is_empty() {
                    message.push_str(&format!(" ({})", unread.join("; ")));
                }
                Err(not_found(&message))
            }
        }
    }

    /// [`IssueBoards::find`], with a title no board has (by title or id) as `None` rather than
    /// an error; a title on both sides that case does not settle is still refused.
    pub fn lookup(&self, title: &str) -> Result<Option<(Scope, ProjectRef)>> {
        let slug = &self.slug;
        // `id:N` is an id and nothing else.
        if let Some(id) = title.trim().strip_prefix("id:") {
            let id = id.trim().parse::<ProjectId>().map_err(|_| {
                usage(format!(
                    "{} is not a board id; write it as id:12",
                    crate::output::table::defang_quoted_prose(title)
                ))
            })?;
            return Ok(self.by_id(id));
        }
        // Bare digits are a title first and an id only when no title has them; both at once
        // are refused rather than guessed.
        let by_id = title.trim().parse::<ProjectId>().ok().and_then(|id| self.by_id(id));
        let titled = match (self.repo.titled(title)?, self.owner.titled(title)?) {
            (Some((scope, hit, _)), None) | (None, Some((scope, hit, _))) => Some((scope, hit)),
            (Some((scope, hit, true)), Some((_, _, false)))
            | (Some((_, _, false)), Some((scope, hit, true))) => Some((scope, hit)),
            (Some((_, here, _)), Some((_, there, _))) => {
                return Err(usage(format!(
                    "{} is a board of {slug} (id:{}) and of {} (id:{}); pass id:N instead",
                    crate::output::table::defang_quoted_prose(title),
                    here.id,
                    slug.owner,
                    there.id
                )));
            }
            (None, None) => None,
        };
        match (titled, by_id) {
            (Some((_, named)), Some((_, numbered))) if named.id != numbered.id => {
                Err(usage(format!(
                    "{} is the title of board id:{} and the id of board {}; pass \
                     id:{} or id:{} instead",
                    crate::output::table::defang_quoted_prose(title),
                    named.id,
                    crate::output::table::defang_quoted_prose(&numbered.title),
                    numbered.id,
                    named.id
                )))
            }
            (Some(hit), _) | (None, Some(hit)) => Ok(Some(hit)),
            (None, None) => Ok(None),
        }
    }

    /// Why each side whose boards were not searched was not: unreadable (with the reason), or
    /// another user's.
    pub fn unread(&self) -> Vec<String> {
        let slug = &self.slug;
        [self.repo.unread(&format!("{slug}'s")), self.owner.unread(&format!("{}'s", slug.owner))]
            .into_iter()
            .flatten()
            .collect()
    }

    /// Why each side whose boards could not be read was not, with the reason: the sides where a
    /// board not found may still be. Another user's side, never searched on purpose, is not one.
    pub fn unreadable(&self) -> Vec<String> {
        let slug = &self.slug;
        [(&self.repo, format!("{slug}'s")), (&self.owner, format!("{}'s", slug.owner))]
            .into_iter()
            .filter(|(side, _)| matches!(side, Side::Unreadable(_)))
            .filter_map(|(side, whose)| side.unread(&whose))
            .collect()
    }

    /// The board with id `id`, on either side.
    pub fn by_id(&self, id: ProjectId) -> Option<(Scope, ProjectRef)> {
        self.repo.with_id(id).or_else(|| self.owner.with_id(id))
    }
}

/// Move an issue that is already on a board into another of its columns.
pub async fn move_card(
    api: &Api,
    scope: &Scope,
    id: ProjectId,
    column: ColumnId,
    issue: IssueId,
) -> Result<()> {
    let body = MoveProjectIssueOption { column_id: column.get(), sorting: None };
    at!(api, scope, move_project_issue / current_move_project_issue(id.get(), issue.get(), &body))
}

/// The column an issue lands in when none is named: the board's default, as in the web UI.
pub fn default_column(board: &Board, scope: &Scope) -> Result<ColumnId> {
    board
        .columns
        .iter()
        .find(|c| c.default)
        .or_else(|| board.columns.first())
        .map(|c| c.id)
        .ok_or_else(|| {
            // raw on purpose: the title goes into a printed command, which `Command` defangs
            usage(format!(
                "{} has no columns to put the issue in; add one with `{}`",
                crate::output::table::defang_quoted_prose(&board.title),
                add_column_command(scope, &board.title)
            ))
        })
}

/// `gea project column add <board> <TITLE>` for `scope`'s board `board`: the placeholder is an
/// operand after the board, so a title that starts with `-` (both then follow `--`) keeps them in
/// order.
pub fn add_column_command(scope: &Scope, board: &str) -> Command {
    scope.command("project column add", &[board]).placeholder("<TITLE>")
}

fn read_only(user: &str, host: &str) -> Error {
    usage(format!(
        "{user} is another user, and Gitea lets only a user manage their own boards. Their boards \
         can be listed (`{}`); to change one, sign in as {user}.",
        command_with("project list", &[], Some(host), None).flag_value("--owner", user)
    ))
}

/// Where a column should end up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move<'a> {
    First,
    Last,
    Before(&'a str),
    After(&'a str),
}

/// The new column order, as ids.
///
/// Pure, and separated from the request for exactly that reason: off-by-one is the entire risk
/// in a reorder, and this is the part a test can pin without a server. Every case below was a
/// wrong answer in a first draft.
pub fn reordered(columns: &[Column], moving: ColumnId, to: Move<'_>) -> Result<Vec<ColumnId>> {
    let mut ids: Vec<ColumnId> = columns.iter().map(|c| c.id).collect();
    let Some(from) = ids.iter().position(|id| *id == moving) else {
        return Err(not_found("that column is not on this board"));
    };
    ids.remove(from);

    let index_of = |name: &str| -> Result<usize> {
        let target = pick(columns, name, |c| c.title.as_str(), Matching::Exact).map_err(
            |miss| match miss {
                Miss::None { .. } => not_found(&format!(
                    "no column called {} on this board",
                    crate::output::table::defang_quoted_prose(name)
                )),
                Miss::Ambiguous { hits } => usage(format!(
                    "{} columns on this board are called {}; rename one",
                    hits.len(),
                    crate::output::table::defang_quoted_prose(name)
                )),
            },
        )?;
        if target.id == moving {
            return Err(usage("a column cannot be moved relative to itself".to_owned()));
        }
        // Positions are looked up in the list with the moving column ALREADY REMOVED, so the
        // anchor's index is the one that matters after the removal, not before it. Computing it
        // against the original list is off by one whenever the column moves rightwards.
        ids.iter()
            .position(|id| *id == target.id)
            .ok_or_else(|| not_found("the anchor column vanished from the board"))
    };

    let at = match to {
        Move::First => 0,
        Move::Last => ids.len(),
        Move::Before(name) => index_of(name)?,
        Move::After(name) => index_of(name)? + 1,
    };
    ids.insert(at, moving);
    Ok(ids)
}

fn not_found(msg: &str) -> Error {
    usage(msg.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a board or column title the user typed quoted as a name in a
    /// message, so a joined emoji or a direction mark in it came out escaped. A title is prose.
    #[test]
    fn a_typed_title_is_quoted_as_prose() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let said = matching(&format!("for the {family}"), &[]);
        assert!(said.contains(&format!("\"for the {family}\"")), "{said:?}");
    }
    use crate::cmd::project::model::Column;

    /// Bug this prevents: a recovered draft's missing board said to be perhaps out of sight
    /// because the owner is another user, whose boards are never searched on purpose. Only a
    /// side that could not be read is a reason the board may still be there.
    #[test]
    fn only_an_unreadable_side_is_unreadable() {
        let slug: RepoSlug = "o/r".parse().unwrap();
        let boards = IssueBoards {
            slug: slug.clone(),
            repo: Side::Unreadable(usage("forbidden")),
            owner: Side::Unwritable("o".into()),
        };
        let unreadable = boards.unreadable();
        assert_eq!(unreadable.len(), 1, "{unreadable:?}");
        assert!(unreadable[0].contains("forbidden"), "{unreadable:?}");
        assert_eq!(boards.unread().len(), 2);
    }

    /// **Security.** Bug this prevents: a column that matched nothing answered with the
    /// board's column titles as the server sent them, so a title holding an escape sequence
    /// drove the terminal from the error. The titles are listed defanged, as prose.
    #[test]
    fn a_missing_column_lists_the_titles_defanged() {
        let mut columns = board();
        columns[0].title = "Back\u{1b}]0;x\u{7}log".to_owned();
        let b = Board { id: ProjectId::new(1), title: "B".into(), card_type: None, columns };
        let e = column_of(&b, "Nope").unwrap_err().to_string();
        assert!(e.contains("Back^[]0;x^Glog") && !e.contains('\u{1b}'), "{e:?}");
        // Each title is quoted, so a comma inside one cannot split it into two.
        assert!(e.contains("\"To Do\", \"Doing\""), "{e:?}");
    }

    fn board() -> Vec<Column> {
        ["Backlog", "To Do", "Doing", "Done"]
            .iter()
            .enumerate()
            .map(|(i, t)| Column {
                id: ColumnId::new(i as i64 + 1),
                title: (*t).to_owned(),
                color: None,
                sorting: i as i64,
                default: i == 0,
                cards: Vec::new(),
            })
            .collect()
    }

    /// Bug this prevents: `<TITLE>` added as a flag, so for a board titled like a flag (`-wip`)
    /// it printed before the `--` that ends the flags while the board title came after it,
    /// swapping the two when filled in. The placeholder is the second operand, after the board.
    #[test]
    fn the_add_column_command_keeps_the_placeholder_after_the_board() {
        let scope = Scope::Repo { owner: "o".into(), repo: "r".into(), host: "h.test".into() };
        assert_eq!(
            add_column_command(&scope, "Roadmap").to_string(),
            "gea project column add Roadmap <TITLE> --host h.test -R o/r"
        );
        assert_eq!(
            add_column_command(&scope, "-wip").to_string(),
            "gea project column add --host h.test -R o/r -- -wip <TITLE>"
        );
    }

    fn order(moving: i64, to: Move<'_>) -> Vec<i64> {
        let ids = reordered(&board(), ColumnId::new(moving), to).expect("reorders");
        ids.into_iter().map(ColumnId::get).collect()
    }

    #[test]
    fn a_column_can_be_sent_to_either_end() {
        assert_eq!(order(3, Move::First), [3, 1, 2, 4]);
        assert_eq!(order(2, Move::Last), [1, 3, 4, 2]);
        // A no-op move is still a valid order, not an error.
        assert_eq!(order(1, Move::First), [1, 2, 3, 4]);
        assert_eq!(order(4, Move::Last), [1, 2, 3, 4]);
    }

    /// Bug this prevents: computing the anchor's index against the ORIGINAL list. The moving
    /// column is removed first, so every anchor to its right shifts left by one — which makes a
    /// rightward move land one place short, and only for rightward moves, which is exactly the
    /// kind of asymmetry that survives a casual test.
    #[test]
    fn a_rightward_move_accounts_for_the_gap_the_column_left_behind() {
        // Backlog(1) after Doing(3): remove 1 -> [2,3,4]; 3 is at index 1; insert at 2.
        assert_eq!(order(1, Move::After("Doing")), [2, 3, 1, 4]);
        // And the leftward direction, where the naive answer happens to be right.
        assert_eq!(order(4, Move::After("Backlog")), [1, 4, 2, 3]);
    }

    #[test]
    fn before_and_after_the_same_anchor_differ_by_exactly_one_place() {
        assert_eq!(order(1, Move::Before("Done")), [2, 3, 1, 4]);
        assert_eq!(order(1, Move::After("Done")), [2, 3, 4, 1]);
    }

    #[test]
    fn every_order_is_a_permutation_of_the_board() {
        for to in [Move::First, Move::Last, Move::Before("Doing"), Move::After("To Do")] {
            for moving in 1..=4 {
                // Anchoring a column against itself is refused on purpose, and is covered by
                // its own test; a sweep over every pair necessarily produces those combinations.
                let anchor = match to {
                    Move::Before(n) | Move::After(n) => {
                        board().iter().find(|c| c.title == n).map(|c| c.id)
                    }
                    _ => None,
                };
                if anchor == Some(ColumnId::new(moving)) {
                    continue;
                }
                let got = order(moving, to);
                let mut sorted = got.clone();
                sorted.sort_unstable();
                assert_eq!(sorted, [1, 2, 3, 4], "{to:?} of {moving} lost or duplicated a column");
                assert_eq!(got.len(), 4);
            }
        }
    }

    /// Moving a column relative to itself has no meaningful answer, so it is refused rather than
    /// silently treated as a no-op — the user meant something, and it was not this.
    #[test]
    fn a_column_cannot_anchor_against_itself() {
        let err =
            reordered(&board(), ColumnId::new(2), Move::Before("To Do")).expect_err("refuses");
        assert!(err.to_string().contains("itself"), "{err}");
    }

    #[test]
    fn an_unknown_column_or_anchor_is_named_in_the_error() {
        let err = reordered(&board(), ColumnId::new(99), Move::First).expect_err("refuses");
        assert!(err.to_string().contains("not on this board"), "{err}");
        let err = reordered(&board(), ColumnId::new(1), Move::Before("Nope")).expect_err("refuses");
        assert!(err.to_string().contains("Nope"), "{err}");
    }

    /// Bug this prevents: no way to take a column's colour off. Gitea stores the `color` it is
    /// sent as is, so clearing sends `""`; setting sends the API form; and a title-only edit
    /// sends no `color` at all, leaving the colour alone.
    #[tokio::test]
    async fn a_column_colour_is_set_cleared_or_left_alone() {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let path = "/api/v1/repos/o/r/projects/3/columns/9";
        let reply = Canned::json(200, r#"{"id":9,"title":"Done"}"#);
        let fake = std::sync::Arc::new(testing::on(testing::transport(), "PATCH", path, reply));
        let api = testing::api(fake.clone());
        let scope =
            Scope::Repo { owner: "o".to_owned(), repo: "r".to_owned(), host: "h".to_owned() };
        let (id, column) = (ProjectId::new(3), ColumnId::new(9));
        let red: ColorEdit = "E11D21".parse().expect("a colour");
        for color in [Some(&ColorEdit::Clear), Some(&red), None] {
            edit_column(&api, &scope, id, column, Some("Done"), color).await.expect("edited");
        }
        let bodies: Vec<String> =
            testing::calls(&fake, "PATCH", path).iter().map(|c| c.body_str()).collect();
        assert_eq!(
            bodies,
            [
                r#"{"color":"","title":"Done"}"#,
                r##"{"color":"#e11d21","title":"Done"}"##,
                r#"{"title":"Done"}"#,
            ]
        );
    }
}
