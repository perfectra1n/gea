//! `gea project` — Gitea's kanban boards.
//!
//! Built on Gitea 28's REST projects API (`gea raw repo list-projects` and friends). Before 28
//! there was no such API and these were layer 0 commands driving the board UI's web routes with
//! a session cookie; see `docs/layers.md`.
//!
//! What this adds over `gea raw`, which reaches the same routes: **everything is named by
//! title.** Gitea's project routes are all `/projects/{id}/{columnID}`, and nobody knows that
//! a board called `Roadmap` is id 3 or that its `Done` column is id 12. The same reasoning put
//! `support::resolve::milestone` behind `gea milestone`, and the same corollary applies — an ambiguous
//! title is refused with the matches listed, never guessed, because Gitea is perfectly happy
//! to hold two boards called `Roadmap`.
//!
pub mod model;
pub mod ops;

use crate::output::table::Cell;
use clap::{Args as ClapArgs, Subcommand, ValueEnum};

use gitea_client::Api;
use gitea_core::error::Result;
use gitea_core::types::ids::{IssueId, IssueIndex, ProjectId};
use gitea_core::types::{HexColor, RepoSlug};

pub use model::{Board, Card, CardType, Column, ProjectRef};

use crate::args::{ColorEdit, StateFilter, YesArg};
use crate::cmd::support::resolve::{Matching, Miss, pick};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, usage};
use crate::global::GlobalOpts;
use crate::output::project::{FieldKind, FieldSpec};
use crate::output::table::defang_prose_line;
use crate::runtime::Runtime;
use ops::{By, Scope};

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage project boards (kanban).

Boards are named by title, not by id. Titles match ignoring case, a
single exact match winning; several matches and no single exact one
(titles that differ only in case, or two of the same title) are refused
rather than guessed. Closed boards are searched too, so closing
one does not make it unreachable.

These use Gitea's projects API, which needs Gitea 28 or later, and an
ordinary token: no web session is involved.

  gea project list
  gea project view Roadmap
  gea project create Roadmap --card-type text-only
  gea project edit Roadmap --title 'Roadmap 2027' --card-type images-and-text
  gea project card move 42 --to Done
  gea project card remove 42 --project Roadmap
  gea project close Q1 Q2";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List boards
    List(ListArgs),
    /// Show a board's columns and cards
    View(ViewArgs),
    /// Create a board
    Create(CreateArgs),
    /// Change a board's title, description or card type
    Edit(EditArgs),
    /// Close boards
    Close(TargetsArgs),
    /// Reopen closed boards
    Reopen(TargetsArgs),
    /// Delete boards
    Delete(DeleteArgs),
    /// Columns on a board
    #[command(subcommand)]
    Column(ColumnCmd),
    /// Cards (issues) on a board
    #[command(subcommand)]
    Card(CardCmd),
}

/// Which starter columns a new board gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Template {
    /// No columns
    None,
    /// Backlog, To Do, In Progress, Done
    BasicKanban,
    /// Gitea's bug-triage layout
    BugTriage,
}

impl Template {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::BasicKanban => "basic_kanban",
            Self::BugTriage => "bug_triage",
        }
    }
}

/// Where the boards live: a repository (the default) or an owner.
#[derive(Debug, ClapArgs)]
pub struct ScopeArgs {
    /// An organisation or user's boards instead of the repository's
    #[arg(long, value_name = "ORG")]
    pub owner: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Which boards to show
    #[arg(short = 's', long, value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

/// A board, by title — or by id when two share a title.
#[derive(Debug, ClapArgs)]
pub struct NameArgs {
    /// Board title
    #[arg(value_name = "TITLE")]
    pub title: String,
    /// Pick by id, when a title is ambiguous
    #[arg(value_parser = crate::args::refusing::<ProjectId>, long, value_name = "ID")]
    pub id: Option<ProjectId>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

/// Boards by title, several at once — or one by id when two share a title.
#[derive(Debug, ClapArgs)]
pub struct TargetsArgs {
    /// Board titles. All are checked before any is changed
    #[arg(value_name = "TITLE", required = true, num_args = 1..)]
    pub titles: Vec<String>,
    /// Pick by id, when a title is ambiguous. Only with one title
    #[arg(value_parser = crate::args::refusing::<ProjectId>, long, value_name = "ID")]
    pub id: Option<ProjectId>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[command(flatten)]
    pub name: NameArgs,
    /// New title
    #[arg(long = "title", value_name = "TITLE")]
    pub new_title: Option<String>,
    /// New description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
    /// How the board draws its cards
    #[arg(long, value_enum, value_name = "TYPE")]
    pub card_type: Option<CardType>,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    #[command(flatten)]
    pub name: NameArgs,
    /// Open the board in a browser instead
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Board title
    #[arg(value_name = "TITLE")]
    pub title: String,
    /// Description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
    /// Starter columns
    ///
    /// Named `--from-template` and not `--template` because the global `-t/--template` already
    /// owns that name, and clap answers a duplicate long name with a **panic** rather than an
    /// error — so the collision crashes on an ordinary command line instead of printing usage.
    /// `repo create --from-template` exists for exactly this reason; see
    /// docs/porcelain-conventions.md.
    #[arg(long = "from-template", value_enum, default_value_t = Template::None)]
    pub template: Template,
    /// How the board draws its cards; images-and-text, as the web UI does, when omitted
    #[arg(long, value_enum, value_name = "TYPE")]
    pub card_type: Option<CardType>,
    /// Update the board of this title if there is one (only the description and card type
    /// given here), instead of refusing
    #[arg(long)]
    pub update_existing: bool,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[command(flatten)]
    pub targets: TargetsArgs,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, Subcommand)]
pub enum ColumnCmd {
    /// Add a column
    Add(ColumnAddArgs),
    /// Rename a column or change its colour
    Edit(ColumnEditArgs),
    /// Reorder a column
    Move(ColumnMoveArgs),
    /// Delete a column
    Delete(ColumnRefArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ColumnEditArgs {
    /// Board title
    #[arg(value_name = "PROJECT")]
    pub project: String,
    /// Column to change
    #[arg(value_name = "COLUMN")]
    pub column: String,
    /// New title
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,
    /// New colour, as `#rrggbb`; an empty value clears it (see `column add --hex` for why it is
    /// not `--color`)
    #[arg(long = "hex", value_name = "RRGGBB")]
    pub color: Option<ColorEdit>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
#[command(group = clap::ArgGroup::new("where").required(true).multiple(false))]
pub struct ColumnMoveArgs {
    /// Board title
    #[arg(value_name = "PROJECT")]
    pub project: String,
    /// Column to move
    #[arg(value_name = "COLUMN")]
    pub column: String,
    /// Put it before this column
    #[arg(long, value_name = "COLUMN", group = "where")]
    pub before: Option<String>,
    /// Put it after this column
    #[arg(long, value_name = "COLUMN", group = "where")]
    pub after: Option<String>,
    /// Put it first
    #[arg(long, group = "where")]
    pub first: bool,
    /// Put it last
    #[arg(long, group = "where")]
    pub last: bool,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct ColumnAddArgs {
    /// Board title
    #[arg(value_name = "PROJECT")]
    pub project: String,
    /// New column's title
    #[arg(value_name = "TITLE")]
    pub title: String,
    /// The column's colour, as `#rrggbb`
    ///
    /// Named `--hex` and not `--color` because the global `--color` (when to colourise output)
    /// already owns that name, and a duplicate long name makes clap **panic** rather than error.
    /// `quota rules create --bytes` names the value type for the same reason; see
    /// docs/porcelain-conventions.md.
    // An empty value means no colour, as it does on `column edit`.
    #[arg(long = "hex", value_name = "RRGGBB")]
    pub color: Option<ColorEdit>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct ColumnRefArgs {
    /// Board title
    #[arg(value_name = "PROJECT")]
    pub project: String,
    /// Column title
    #[arg(value_name = "COLUMN")]
    pub column: String,
    #[command(flatten)]
    pub yes: YesArg,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, Subcommand)]
pub enum CardCmd {
    /// Put an issue on a board
    Add(CardAddArgs),
    /// Move an issue into a column
    Move(CardMoveArgs),
    /// Take an issue off a board
    Remove(CardRemoveArgs),
}

#[derive(Debug, ClapArgs)]
pub struct CardRemoveArgs {
    /// Issue number
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: IssueIndex,
    /// Board title
    #[arg(long, value_name = "TITLE")]
    pub project: String,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct CardAddArgs {
    /// Issue number
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: IssueIndex,
    /// Board title
    #[arg(long, value_name = "TITLE")]
    pub project: String,
    /// Column to place it in; defaults to the board's own default column
    #[arg(long, value_name = "COLUMN")]
    pub column: Option<String>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct CardMoveArgs {
    /// Issue number
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: IssueIndex,
    /// Column to move it into
    #[arg(long, value_name = "COLUMN")]
    pub to: String,
    /// Board title; inferred from the issue when omitted
    #[arg(long, value_name = "TITLE")]
    pub project: Option<String>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

/// `--json` selectable fields for `project list`: [`ProjectRef`] as it is printed.
pub(crate) const LIST_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "id", kind: FieldKind::Int, doc: "the board's id" },
    FieldSpec { name: "title", kind: FieldKind::Str, doc: "the board's title" },
    FieldSpec { name: "closed", kind: FieldKind::Bool, doc: "whether the board is closed" },
    FieldSpec {
        name: "card_type",
        kind: FieldKind::Str,
        doc: "text_only or images_and_text; null for a value gea does not know",
    },
];

const CARD_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "number", kind: FieldKind::Int, doc: "the issue's number, as in #42" },
    FieldSpec { name: "id", kind: FieldKind::Int, doc: "the issue's database id" },
    FieldSpec { name: "title", kind: FieldKind::Str, doc: "the issue's title" },
];

const COLUMN_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "id", kind: FieldKind::Int, doc: "the column's id" },
    FieldSpec { name: "title", kind: FieldKind::Str, doc: "the column's title" },
    FieldSpec { name: "color", kind: FieldKind::Str, doc: "its colour, or null for none" },
    FieldSpec { name: "sorting", kind: FieldKind::Int, doc: "its position on the board" },
    FieldSpec {
        name: "default",
        kind: FieldKind::Bool,
        doc: "whether new cards land in this column",
    },
    FieldSpec {
        name: "cards",
        kind: FieldKind::Array(&FieldKind::Object(CARD_FIELDS)),
        doc: "the issues in the column",
    },
];

/// `--json` selectable fields for `project view`: [`Board`] as it is printed.
pub(crate) const BOARD_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "id", kind: FieldKind::Int, doc: "the board's id" },
    FieldSpec { name: "title", kind: FieldKind::Str, doc: "the board's title" },
    FieldSpec {
        name: "card_type",
        kind: FieldKind::Str,
        doc: "text_only or images_and_text; null for a value gea does not know",
    },
    FieldSpec {
        name: "columns",
        kind: FieldKind::Array(&FieldKind::Object(COLUMN_FIELDS)),
        doc: "the board's columns, each with its cards",
    },
];

/// The field table `--json` resolves against.
fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Local(LIST_FIELDS),
        Cmd::View(_) => FieldTable::Local(BOARD_FIELDS),
        // Each says what it did in one line, which no filter can work on.
        Cmd::Create(_)
        | Cmd::Edit(_)
        | Cmd::Close(_)
        | Cmd::Reopen(_)
        | Cmd::Delete(_)
        | Cmd::Column(_)
        | Cmd::Card(_) => FieldTable::Prose("this command prints a confirmation, not a document"),
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so a bare `gea project list --json` lists the fields with no host,
    // no token and no request.
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    let rt = Runtime::new(globals)?;
    let api = support::api(&rt);
    let mut emit = emit.bind(rt.term());
    crate::runtime::block_on(dispatch(&rt, globals, &api, args, &mut emit))
}

async fn dispatch(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &Args,
    emit: &mut Emit,
) -> Result<()> {
    match &args.command {
        Cmd::List(a) => cmd_list(rt, globals, api, a, emit).await,
        Cmd::View(a) => cmd_view(rt, globals, api, a, emit).await,
        Cmd::Create(a) => cmd_create(rt, globals, api, a, emit).await,
        Cmd::Edit(a) => cmd_edit(rt, globals, api, a, emit).await,
        Cmd::Close(a) => set_state(rt, globals, api, a, true, "closed", emit).await,
        Cmd::Reopen(a) => set_state(rt, globals, api, a, false, "reopened", emit).await,
        Cmd::Delete(a) => cmd_delete(rt, globals, api, a, emit).await,
        Cmd::Column(c) => cmd_column(rt, globals, api, c, emit).await,
        Cmd::Card(c) => cmd_card(rt, globals, api, c, emit).await,
    }
}

async fn cmd_list(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    a: &ListArgs,
    emit: &mut Emit,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, api, a.scope.owner.as_deref()).await?;
    let boards = ops::list(api, &scope, a.state).await?;
    write_boards(emit, &boards)
}

/// `project list`'s output: the boards, as a table or as machine output.
///
/// One document rather than a counted list: an empty board list is the bare header, with no
/// note, as it always was.
fn write_boards(emit: &mut Emit, boards: &[ProjectRef]) -> Result<()> {
    emit.one(boards, |table| {
        table.headers(["TITLE", "STATE", "ID"]);
        for b in boards {
            table.row([
                Cell::prose(b.title.clone()),
                Cell::name(if b.closed { "closed" } else { "open" }.to_owned()),
                Cell::name(b.id.to_string()),
            ]);
        }
    })
}

async fn cmd_view(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    a: &ViewArgs,
    emit: &mut Emit,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, api, a.name.scope.owner.as_deref()).await?;
    let found = ops::find(api, &scope, &a.name.title, By::TitleOrId(a.name.id)).await?;

    if a.web {
        // The server's own link to the board, so there is no second way to build the URL.
        return support::Interact::of(rt).open(&support::WebUrl::from_server(&found.html_url));
    }

    let board = ops::view(api, &scope, &found).await?;
    write_board(emit, &board)
}

/// `project view`'s output: one board's columns and cards, as a table or as machine output.
fn write_board(emit: &mut Emit, board: &Board) -> Result<()> {
    emit.one(board, |table| {
        table.headers(["COLUMN", "ISSUE", "TITLE"]);
        for column in &board.columns {
            if column.cards.is_empty() {
                table.row([
                    Cell::prose(column.title.clone()),
                    Cell::name("-".to_owned()),
                    Cell::name("(empty)".to_owned()),
                ]);
                continue;
            }
            for card in &column.cards {
                table.row([
                    Cell::prose(column.title.clone()),
                    Cell::name(format!("#{}", card.number)),
                    Cell::prose(card.title.clone()),
                ]);
            }
        }
        let n = board.columns.len();
        table.banner(match board.card_type {
            Some(card_type) => {
                format!(
                    "{} — {n} columns, {} cards",
                    defang_prose_line(&board.title),
                    card_type.words()
                )
            }
            // An older server says nothing of the card type: nothing is better than "unknown".
            None => format!("{} — {n} columns", defang_prose_line(&board.title)),
        });
    })
}

async fn set_state(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    a: &TargetsArgs,
    closed: bool,
    said: &str,
    emit: &mut Emit,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, api, a.scope.owner.as_deref()).await?;
    let plan = boards(api, &scope, a).await?;
    plan.run(async |found| {
        ops::set_state(api, &scope, found.id, closed).await?;
        emit.line(&format!(
            "✓ {said} board {}",
            crate::output::table::defang_quoted_prose(&found.title)
        ))
    })
    .await
}

async fn cmd_delete(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    a: &DeleteArgs,
    emit: &mut Emit,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, api, a.targets.scope.owner.as_deref()).await?;
    let plan = boards(api, &scope, &a.targets).await?;
    // Deleting a board destroys its columns and its cards' placement. Confirming is the house
    // rule for a destructive verb, and `--yes` is how a script says it meant it.
    plan.confirm(a.yes, |found| {
        format!(
            "delete board {} and its columns",
            crate::output::table::defang_quoted_prose(&found.title)
        )
    })?;
    plan.run(async |found| {
        ops::delete(api, &scope, found.id).await?;
        emit.line(&format!(
            "✓ deleted board {}",
            crate::output::table::defang_quoted_prose(&found.title)
        ))
    })
    .await
}

/// Every board named, found before any is changed.
async fn boards(api: &Api, scope: &Scope, a: &TargetsArgs) -> Result<Plan<ProjectRef>> {
    if a.id.is_some() && a.titles.len() > 1 {
        return Err(usage("--id picks one board, so it takes one title"));
    }
    Plan::resolve(
        &a.titles,
        async |title: &String| ops::find(api, scope, title, By::TitleOrId(a.id)).await,
        |board| board.id,
    )
    .await
}

async fn cmd_create(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    a: &CreateArgs,
    emit: &mut Emit,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, api, a.scope.owner.as_deref()).await?;
    // Titles are how every other verb finds a board, and Gitea would accept a second one with
    // the same title, which `--id` is then the only way to tell apart.
    let all = ops::list(api, &scope, StateFilter::All).await?;
    // Which one to update would be a guess when several match and none exactly, and the rule
    // here is never to guess a board.
    let taken = match pick(&all, &a.title, |b| b.title.as_str(), Matching::IgnoreCase) {
        Ok(board) => Some(board),
        Err(Miss::None { .. }) => None,
        Err(Miss::Ambiguous { hits }) => return Err(ops::clash(&scope, &a.title, &hits)),
    };
    if let Some(taken) = taken {
        if !a.update_existing {
            // raw on purpose: the title goes into a printed command, which `Command` defangs
            return Err(usage(format!(
                "there is already a board called {} (id {}); pass --update-existing to update \
                 it, or `{}` to change it",
                crate::output::table::defang_quoted_prose(&taken.title),
                taken.id,
                scope.command("project edit", &[&taken.title])
            )));
        }
        // Columns come only with a new board; an existing one keeps the columns it has.
        if a.template != Template::None {
            // raw on purpose: the title goes into a printed command, which `Command` defangs
            return Err(usage(format!(
                "board {} already exists, and --from-template only sets up a new board's \
                 columns; add columns with `{}`",
                crate::output::table::defang_quoted_prose(&taken.title),
                ops::add_column_command(&scope, &taken.title)
            )));
        }
        let patch = ops::ProjectPatch {
            title: None,
            description: a.description.clone(),
            card_type: a.card_type,
        };
        if patch.is_empty() {
            return Err(usage(format!(
                "nothing to change on board {}; with --update-existing, pass --description or \
                 --card-type",
                crate::output::table::defang_quoted_prose(&taken.title)
            )));
        }
        let edited = ops::edit(api, &scope, taken.id, &patch).await?;
        return emit.line(&format!(
            "✓ updated board {} (id {})",
            crate::output::table::defang_quoted_prose(&edited.title),
            edited.id
        ));
    }
    let description = a.description.as_deref().unwrap_or_default();
    let card_type = a.card_type.unwrap_or_default();
    let made =
        ops::create(api, &scope, &a.title, description, a.template.as_str(), card_type).await?;
    emit.line(&format!(
        "✓ created board {} (id {})",
        crate::output::table::defang_quoted_prose(&made.title),
        made.id
    ))
}

async fn cmd_edit(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    a: &EditArgs,
    emit: &mut Emit,
) -> Result<()> {
    let patch = ops::ProjectPatch {
        title: a.new_title.clone(),
        description: a.description.clone(),
        card_type: a.card_type,
    };
    if patch.is_empty() {
        return Err(usage("nothing to change: pass --title, --description or --card-type"));
    }
    let scope = Scope::resolve(rt, globals, api, a.name.scope.owner.as_deref()).await?;
    let all = ops::list(api, &scope, StateFilter::All).await?;
    let found = ops::find_in(&all, &scope, &a.name.title, By::TitleOrId(a.name.id))?;
    // Boards are addressed by title, so a rename onto a title another board answers to (by the
    // lookup rule) would leave one of them reachable only by id.
    if let Some(new) = &a.new_title {
        let others: Vec<ProjectRef> = all.iter().filter(|b| b.id != found.id).cloned().collect();
        match pick(&others, new, |b| b.title.as_str(), Matching::IgnoreCase) {
            Err(Miss::None { .. }) => {}
            Ok(other) => {
                return Err(usage(format!(
                    "board {} is already called {}; pick another title",
                    other.id,
                    crate::output::table::defang_quoted_prose(&other.title)
                )));
            }
            Err(Miss::Ambiguous { hits }) => return Err(ops::clash(&scope, new, &hits)),
        }
    }
    let edited = ops::edit(api, &scope, found.id, &patch).await?;
    emit.line(&format!(
        "✓ updated board {}",
        crate::output::table::defang_quoted_prose(&edited.title)
    ))
}

/// The board a column command names, read whole.
async fn board_of(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    owner: Option<&str>,
    project: &str,
) -> Result<(Scope, Board)> {
    let scope = Scope::resolve(rt, globals, api, owner).await?;
    let found = ops::find(api, &scope, project, By::Title).await?;
    let board = ops::view(api, &scope, &found).await?;
    Ok((scope, board))
}

/// The colour `column add` gives the new column: none for no `--hex`, or an empty one.
fn new_column_colour(a: &ColumnAddArgs) -> Option<&HexColor> {
    a.color.as_ref().and_then(ColorEdit::color)
}

async fn cmd_column(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    c: &ColumnCmd,
    emit: &mut Emit,
) -> Result<()> {
    match c {
        ColumnCmd::Add(a) => {
            let scope = Scope::resolve(rt, globals, api, a.scope.owner.as_deref()).await?;
            let found = ops::find(api, &scope, &a.project, By::Title).await?;
            ops::add_column(api, &scope, found.id, &a.title, new_column_colour(a)).await?;
            emit.line(&format!(
                "✓ added column {} to {}",
                crate::output::table::defang_quoted_prose(&a.title),
                crate::output::table::defang_quoted_prose(&found.title)
            ))
        }
        ColumnCmd::Edit(a) => {
            // Nothing to change is a usage error before any request, the rule every other edit
            // command here follows (see `gea milestone edit`).
            if a.title.is_none() && a.color.is_none() {
                return Err(usage("nothing to change: pass --title, --hex, or both"));
            }
            let (scope, board) =
                board_of(rt, globals, api, a.scope.owner.as_deref(), &a.project).await?;
            let column = ops::column_of(&board, &a.column)?;
            let (title, color) = (a.title.as_deref(), a.color.as_ref());
            ops::edit_column(api, &scope, board.id, column, title, color).await?;
            emit.line(&format!(
                "✓ updated column {} on {}",
                crate::output::table::defang_quoted_prose(&a.column),
                crate::output::table::defang_quoted_prose(&board.title)
            ))
        }
        ColumnCmd::Move(a) => {
            let (scope, board) =
                board_of(rt, globals, api, a.scope.owner.as_deref(), &a.project).await?;
            let moving = ops::column_of(&board, &a.column)?;
            let to = match (&a.before, &a.after, a.first, a.last) {
                (Some(x), _, _, _) => ops::Move::Before(x),
                (_, Some(x), _, _) => ops::Move::After(x),
                (_, _, true, _) => ops::Move::First,
                (_, _, _, true) => ops::Move::Last,
                // clap's ArgGroup is `required`, so this cannot be reached; an error beats a
                // panic for a shape clap has not thought of.
                _ => return Err(usage("say where: --before, --after, --first or --last")),
            };
            let ordered = ops::reordered(&board.columns, moving, to)?;
            ops::reorder_columns(api, &scope, board.id, &ordered).await?;
            emit.line(&format!(
                "✓ moved column {} on {}",
                crate::output::table::defang_quoted_prose(&a.column),
                crate::output::table::defang_quoted_prose(&board.title)
            ))
        }
        ColumnCmd::Delete(a) => {
            let (scope, board) =
                board_of(rt, globals, api, a.scope.owner.as_deref(), &a.project).await?;
            let column_id = ops::column_of(&board, &a.column)?;
            let column = board
                .columns
                .iter()
                .find(|c| c.id == column_id)
                .ok_or_else(|| usage("that column vanished from the board"))?;
            support::confirm(
                a.yes,
                support::Action::Fragment(&format!(
                    "delete column {} from {}",
                    crate::output::table::defang_quoted_prose(&a.column),
                    crate::output::table::defang_quoted_prose(&board.title)
                )),
            )?;
            ops::delete_column(api, &scope, board.id, column).await?;
            emit.line(&format!(
                "✓ deleted column {}",
                crate::output::table::defang_quoted_prose(&a.column)
            ))
        }
    }
}

async fn cmd_card(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    c: &CardCmd,
    emit: &mut Emit,
) -> Result<()> {
    match c {
        CardCmd::Add(a) => {
            let (scope, board) =
                board_of(rt, globals, api, a.scope.owner.as_deref(), &a.project).await?;
            let issue = issue_id(rt, globals, api, a.issue).await?;
            let column = match &a.column {
                Some(name) => ops::column_of(&board, name)?,
                None => ops::default_column(&board, &scope)?,
            };
            ops::add_card(api, &scope, board.id, column, issue).await?;
            emit.line(&format!(
                "✓ put #{} on {}",
                a.issue,
                crate::output::table::defang_quoted_prose(&board.title)
            ))
        }
        CardCmd::Move(a) => {
            let scope = Scope::resolve(rt, globals, api, a.scope.owner.as_deref()).await?;
            let issue = issue_id(rt, globals, api, a.issue).await?;
            // Naming the board is unnecessary when the issue is on exactly one, which is what
            // makes `gea project card move 42 --to Done` a one-liner in CI.
            // Where `a.issue` is numbered, for a suggested `card add` on an owner's board: the
            // board's scope does not say, and a pasted number means whatever repository is here.
            let numbered = match &scope {
                Scope::Repo { .. } => None,
                Scope::Org { .. } | Scope::Me { .. } | Scope::User { .. } => {
                    Some(rt.repo(globals)?.slug.clone())
                }
            };
            let number = (a.issue, numbered.as_ref());
            let board = locate(api, &scope, a.project.as_deref(), issue, number).await?;
            let column = ops::column_of(&board, &a.to)?;
            ops::move_card(api, &scope, board.id, column, issue).await?;
            emit.line(&format!(
                "✓ moved #{} to {} on {}",
                a.issue,
                crate::output::table::defang_quoted_prose(&a.to),
                crate::output::table::defang_quoted_prose(&board.title)
            ))
        }
        CardCmd::Remove(a) => {
            let (scope, board) =
                board_of(rt, globals, api, a.scope.owner.as_deref(), &a.project).await?;
            let issue = issue_id(rt, globals, api, a.issue).await?;
            let column = ops::column_holding(&board, issue).ok_or_else(|| {
                // raw on purpose: the title goes into a printed command, which `Command` defangs
                usage(format!(
                    "#{} is not on {}; `{}` shows what is",
                    a.issue,
                    crate::output::table::defang_quoted_prose(&board.title),
                    scope.command("project view", &[&board.title])
                ))
            })?;
            ops::remove_card(api, &scope, board.id, column, issue).await?;
            emit.line(&format!(
                "✓ took #{} off {}",
                a.issue,
                crate::output::table::defang_quoted_prose(&board.title)
            ))
        }
    }
}

/// The board an issue is already on, or the one the user named. `number` is the issue as the
/// user gave it, with the `-R` that numbers it when the board's scope does not.
async fn locate(
    api: &Api,
    scope: &Scope,
    named: Option<&str>,
    issue: IssueId,
    number: (IssueIndex, Option<&RepoSlug>),
) -> Result<Board> {
    let (number, numbered) = number;
    if let Some(title) = named {
        let found = ops::find(api, scope, title, By::Title).await?;
        return ops::view(api, scope, &found).await;
    }
    // Gitea lets an issue sit on several boards, so every open board is read and more than
    // one hit is refused rather than resolved to whichever the listing returned first.
    let mut hits = Vec::new();
    for found in ops::list(api, scope, StateFilter::Open).await? {
        let board = ops::view(api, scope, &found).await?;
        if board.columns.iter().any(|c| c.cards.iter().any(|card| card.id == issue)) {
            hits.push(board);
        }
    }
    match hits.len() {
        0 => Err(usage(format!(
            "that issue is not on any open board. Put it on one with `{}`, or name the board \
             with --project.",
            scope
                .command_numbering("project card add", &[&number.to_string()], numbered)
                .flag("--project <BOARD>")
        ))),
        1 => Ok(hits.remove(0)),
        // raw on purpose: each title is quoted with `defang_quoted_prose`, which defangs it
        _ => Err(usage(format!(
            "that issue is on {} open boards ({}); name the one you mean with --project",
            hits.len(),
            hits.iter()
                .map(|b| crate::output::table::defang_quoted_prose(&b.title))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// The global id of issue `#number` in the current repository — the id every project route
/// takes, which differs from the number the user typed as soon as an issue is transferred.
async fn issue_id(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    number: IssueIndex,
) -> Result<IssueId> {
    let repo = rt.repo(globals)?;
    let issue = api.issue().get_issue(&repo.slug.owner, &repo.slug.name, number.get()).await?;
    Ok(issue.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use crate::output::Term;

    fn boards() -> Vec<ProjectRef> {
        vec![
            ProjectRef {
                id: ProjectId::new(3),
                title: "Roadmap".into(),
                closed: false,
                card_type: Some(CardType::ImagesAndText),
                html_url: String::new(),
            },
            ProjectRef {
                id: ProjectId::new(4),
                title: "Old".into(),
                closed: true,
                card_type: Some(CardType::TextOnly),
                html_url: String::new(),
            },
        ]
    }

    fn board() -> Board {
        let card = |number, id, title: &str| Card {
            number: IssueIndex::new(number),
            id: IssueId::new(id),
            title: title.into(),
        };
        let column = |id, title: &str, default, cards| Column {
            id: gitea_core::types::ids::ColumnId::new(id),
            title: title.into(),
            color: None,
            sorting: id,
            default,
            cards,
        };
        Board {
            id: ProjectId::new(3),
            title: "Roadmap".into(),
            card_type: Some(CardType::ImagesAndText),
            columns: vec![
                column(11, "To Do", true, vec![card(42, 942, "add the thing"), card(7, 907, "x")]),
                column(12, "Done", false, Vec::new()),
            ],
        }
    }

    /// Every output mode of `project list` and `project view` for one fixture, so a change to
    /// either shows up as a reviewed diff.
    #[test]
    fn list_and_view_output_goldens() {
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(100), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            ("json id,title", Term::piped(), testing::json_globals("id,title")),
            ("jq .", Term::piped(), GlobalOpts { jq: Some(".".into()), ..Default::default() }),
        ] {
            let list = testing::emitted(&globals, FieldTable::Local(LIST_FIELDS), &term, |e| {
                write_boards(e, &boards())
            });
            let view = testing::emitted(&globals, FieldTable::Local(BOARD_FIELDS), &term, |e| {
                write_board(e, &board())
            });
            for (what, text) in [("list", list), ("view", view)] {
                report.push_str(&format!("== {what} / {label}\n{text}"));
            }
        }
        insta::assert_snapshot!(report);
    }

    /// Bug this prevents: `--hex red` reaching the server, which stored it as the column's
    /// colour, rather than being refused with the format.
    #[test]
    fn a_column_colour_that_is_not_hex_is_a_usage_error_naming_the_format() {
        use clap::Parser;
        let parse = |argv: &[&str]| crate::cli::Cli::try_parse_from(argv);
        for argv in [
            ["gea", "project", "column", "add", "Roadmap", "Done", "--hex", "red"],
            ["gea", "project", "column", "edit", "Roadmap", "Done", "--hex", "red"],
        ] {
            let Err(e) = parse(&argv) else { panic!("{argv:?} parsed") };
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains("RRGGBB"), "{e}");
        }
        assert!(
            parse(&["gea", "project", "column", "add", "Roadmap", "Done", "--hex", "#0E8A16"])
                .is_ok()
        );
        assert!(parse(&["gea", "project", "column", "add", "Roadmap", "Done"]).is_ok());
    }

    /// Bug this prevents: `column add --hex ""` refused as not a colour, while `column edit
    /// --hex ""` takes it to mean no colour. On a new column it means the same: none.
    #[test]
    fn an_empty_colour_on_a_new_column_means_none() {
        use clap::Parser;
        #[derive(Parser)]
        struct Harness {
            #[command(subcommand)]
            cmd: ColumnCmd,
        }
        let colour = |argv: &[&str]| {
            let parsed = Harness::try_parse_from(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let ColumnCmd::Add(a) = parsed.cmd else { panic!("add") };
            new_column_colour(&a).map(HexColor::to_string)
        };
        assert_eq!(colour(&["t", "add", "Roadmap", "Done", "--hex", ""]), None);
        assert_eq!(colour(&["t", "add", "Roadmap", "Done"]), None);
        assert_eq!(
            colour(&["t", "add", "Roadmap", "Done", "--hex", "#0E8A16"]).as_deref(),
            Some("#0e8a16")
        );
    }

    /// Bug this prevents: `gea project list | head -1` failing with a usage error (exit 2).
    /// A reader that stops early is not a mistake on the command line; a closed pipe is an I/O
    /// error, which the binary treats as success like every other listing.
    #[test]
    fn a_closed_pipe_is_an_io_error_not_a_usage_error() {
        let Prepared::Ready(emit) =
            Emit::prepare(&GlobalOpts::default(), FieldTable::Ignored).expect("no flags")
        else {
            panic!("no --json, nothing to list")
        };
        let mut emit = emit.bind(&Term::piped()).to(crate::cmd::support::Sink::ClosedPipe);
        let err = write_boards(&mut emit, &boards()).unwrap_err();
        assert!(crate::exit::is_broken_pipe(&err), "{:?}", err.kind());
        let err = write_board(&mut emit, &board()).unwrap_err();
        assert!(crate::exit::is_broken_pipe(&err), "{:?}", err.kind());
    }

    /// The whole output contract of `project list` and `project view`, as the binary runs them:
    /// the human view (piped), `--json <fields>`, `--jq`, a bare `--json`, and an empty list.
    #[test]
    fn list_and_view_whole_command_output() {
        use std::sync::Arc;
        const BOARDS: &str = r#"[{"id":3,"title":"Roadmap","state":"open"},
            {"id":4,"title":"Old","state":"closed"}]"#;
        const COLUMNS: &str = r#"[{"id":11,"title":"To Do","sorting":1,"default":true},
            {"id":12,"title":"Done","sorting":2,"default":false}]"#;
        const ISSUES: &str = r#"[{"id":942,"number":42,"title":"add the thing"}]"#;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/projects", |c| {
            let state = c.query_param("state").unwrap_or("open");
            testing::paged(c, if state == "closed" { "[]" } else { BOARDS })
        });
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/projects/3/columns", |c| {
            testing::paged(c, COLUMNS)
        });
        let fake =
            testing::on_fn(fake, "GET", "/api/v1/repos/o/r/projects/3/columns/11/issues", |c| {
                testing::paged(c, ISSUES)
            });
        let fake =
            testing::on_fn(fake, "GET", "/api/v1/repos/o/r/projects/3/columns/12/issues", |c| {
                testing::paged(c, "[]")
            });
        let report = testing::output_report(
            &[
                &["project", "list", "-R", "o/r"],
                &["project", "list", "-R", "o/r", "--json", "id,title"],
                &["project", "list", "-R", "o/r", "--jq", ".[].title"],
                &["project", "list", "-R", "o/r", "--json"],
                &["project", "list", "-R", "o/r", "--state", "closed"],
                &["project", "list", "-R", "o/r", "--state", "closed", "--json", "id"],
                &["project", "view", "Roadmap", "-R", "o/r"],
                &["project", "view", "Roadmap", "-R", "o/r", "--json", "title,columns"],
                &["project", "view", "Roadmap", "-R", "o/r", "--jq", ".columns[].title"],
                &["project", "view", "Roadmap", "-R", "o/r", "--json"],
            ],
            &Arc::new(fake),
            testing::checkout,
        );
        insta::assert_snapshot!(report);
    }

    /// Every board mutation confirms on stdout, so the line lands in `--output` like any other
    /// output; and since a confirmation is not a document, `--json`/`--jq`/`--template` are
    /// refused before anything is sent rather than silently ignored.
    #[test]
    fn a_mutation_confirms_on_stdout_and_refuses_machine_flags_before_sending() {
        use std::sync::Arc;
        let reads = [
            ("/api/v1/repos/o/r/projects", r#"[{"id":7,"title":"B","state":"open"}]"#),
            (
                "/api/v1/repos/o/r/projects/7/columns",
                r#"[{"id":11,"title":"Todo","sorting":1,"default":true},
                    {"id":12,"title":"Done","sorting":2,"default":false}]"#,
            ),
            ("/api/v1/repos/o/r/projects/7/columns/11/issues", "[]"),
            ("/api/v1/repos/o/r/projects/7/columns/12/issues", r#"[{"id":4,"number":4}]"#),
            ("/api/v1/repos/o/r/issues/4", r#"{"id":4,"number":4,"title":"t"}"#),
        ];
        let mut fake = gitea_core::http::FakeTransport::new()
            .fallback(gitea_core::http::transport::Canned::json(200, r#"{"id":7,"title":"B"}"#));
        for (path, body) in reads {
            fake = testing::on(fake, "GET", path, testing::one_page(body));
        }
        let fake = Arc::new(fake);
        let r = ["-R", "o/r"];
        let line = |args: &[&'static str]| -> Vec<&'static str> {
            args.iter().copied().chain(r.iter().copied()).collect()
        };
        let runs = [
            line(&["project", "create", "New"]),
            line(&["project", "close", "B"]),
            line(&["project", "reopen", "B"]),
            line(&["project", "delete", "B", "--yes"]),
            line(&["project", "column", "add", "B", "Later"]),
            line(&["project", "column", "edit", "B", "Done", "--title", "Shipped"]),
            line(&["project", "column", "move", "B", "Done", "--first"]),
            line(&["project", "column", "delete", "B", "Done", "--yes"]),
            line(&["project", "card", "add", "4", "--project", "B"]),
            line(&["project", "card", "move", "4", "--project", "B", "--to", "Todo"]),
            line(&["project", "create", "B", "--json"]),
            line(&["project", "close", "B", "--json", "id"]),
            line(&["project", "card", "move", "4", "--to", "Todo", "--jq", "."]),
            line(&["project", "delete", "B", "--yes", "--template", "{{.}}"]),
        ];
        let runs: Vec<&[&str]> = runs.iter().map(Vec::as_slice).collect();
        let report = testing::output_report(&runs[..10], &fake, testing::checkout);
        insta::assert_snapshot!(report);

        let writes = |f: &gitea_core::http::FakeTransport| {
            f.calls().into_iter().filter(|c| c.method != *"GET").count()
        };
        let before = writes(&fake);
        let refused = testing::output_report(&runs[10..], &fake, testing::checkout);
        assert_eq!(writes(&fake), before, "a refused flag must not let a write through");
        assert_eq!(refused.matches("-> exit 2:").count(), 4, "{refused}");
        assert!(!refused.contains('✓'), "{refused}");

        // `--output` receives the confirmation.
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("out.txt");
        let path_arg = path.to_str().expect("a UTF-8 path");
        let (result, stdout) = testing::run_captured(
            &["project", "close", "B", "-R", "o/r", "--output", path_arg],
            Arc::clone(&fake),
            testing::checkout,
        );
        result.expect("close succeeds");
        assert_eq!(stdout, "");
        assert_eq!(std::fs::read_to_string(&path).expect("written"), "✓ closed board \"B\"\n");
    }

    /// A repository with boards `B` (7) and `C` (8); `B`'s `Todo` column holds issue #4.
    fn forge() -> std::sync::Arc<gitea_core::http::FakeTransport> {
        use gitea_core::http::transport::Canned;
        let reads = [
            (
                "/api/v1/repos/o/r/projects",
                r#"[{"id":7,"title":"B","state":"open"},{"id":8,"title":"C","state":"open"}]"#,
            ),
            (
                "/api/v1/repos/o/r/projects/7/columns",
                r#"[{"id":11,"title":"Todo","sorting":1,"default":true},
                    {"id":12,"title":"Done","sorting":2,"default":false}]"#,
            ),
            ("/api/v1/repos/o/r/projects/7/columns/11/issues", r#"[{"id":40,"number":4}]"#),
            ("/api/v1/repos/o/r/projects/7/columns/12/issues", "[]"),
        ];
        let mut fake = testing::transport();
        for (path, body) in reads {
            fake = testing::on(fake, "GET", path, testing::one_page(body));
        }
        for n in [4, 5] {
            let issue = format!(r#"{{"id":{},"number":{n},"title":"t"}}"#, n * 10);
            fake = testing::on(
                fake,
                "GET",
                &format!("/api/v1/repos/o/r/issues/{n}"),
                Canned::json(200, issue),
            );
        }
        let board = Canned::json(200, r#"{"id":7,"title":"B2","card_type":"text_only"}"#);
        let fake = testing::on(fake, "PATCH", "/api/v1/repos/o/r/projects/7", board);
        let other = Canned::json(200, r#"{"id":8,"title":"C"}"#);
        let fake = testing::on(fake, "PATCH", "/api/v1/repos/o/r/projects/8", other);
        let fake = testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/projects",
            Canned::json(201, r#"{"id":9,"title":"D"}"#),
        );
        std::sync::Arc::new(fake.fallback(testing::empty()))
    }

    fn run(argv: &[&str]) -> (Result<()>, String, std::sync::Arc<gitea_core::http::FakeTransport>) {
        let fake = forge();
        let argv: Vec<&str> = argv.iter().copied().chain(["-R", "o/r"]).collect();
        let (result, out) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        (result, out, fake)
    }

    fn writes(fake: &gitea_core::http::FakeTransport) -> Vec<String> {
        testing::requests(fake).into_iter().filter(|r| !r.starts_with("GET")).collect()
    }

    #[test]
    fn edit_sends_only_the_given_fields() {
        let (result, out, fake) = run(&["project", "edit", "B", "--card-type", "text-only"]);
        result.unwrap();
        assert_eq!(out, "✓ updated board \"B2\"\n");
        assert_eq!(
            testing::body(&fake, "PATCH", "/api/v1/repos/o/r/projects/7"),
            serde_json::json!({"card_type": "text_only"})
        );
        let (result, _, fake) = run(&["project", "edit", "B"]);
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(writes(&fake).is_empty());
    }

    /// Bug this prevents: renaming a board onto another's title, after which neither can be
    /// named by title.
    #[test]
    fn edit_refuses_a_title_another_board_has() {
        let (result, _, fake) = run(&["project", "edit", "B", "--title", "c"]);
        let e = result.unwrap_err();
        assert!(e.to_string().contains("already called \"C\""), "{e}");
        assert!(writes(&fake).is_empty());
    }

    #[test]
    fn card_remove_finds_the_column() {
        let (result, out, fake) = run(&["project", "card", "remove", "4", "--project", "B"]);
        result.unwrap();
        assert_eq!(out, "✓ took #4 off \"B\"\n");
        assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/projects/7/columns/11/issues/40"]);
    }

    #[test]
    fn card_remove_of_an_issue_not_on_the_board_sends_no_delete() {
        let (result, _, fake) = run(&["project", "card", "remove", "5", "--project", "B"]);
        let e = result.unwrap_err();
        assert!(e.to_string().contains("#5 is not on \"B\""), "{e}");
        assert!(writes(&fake).is_empty());
    }

    #[test]
    fn create_sends_the_chosen_card_type_and_refuses_a_taken_title() {
        let (result, _, fake) = run(&["project", "create", "D", "--card-type", "text-only"]);
        result.unwrap();
        let body = testing::body(&fake, "POST", "/api/v1/repos/o/r/projects");
        assert_eq!(body["card_type"], "text_only");

        let (result, _, fake) = run(&["project", "create", "b"]);
        assert!(result.unwrap_err().to_string().contains("--update-existing"));
        assert!(writes(&fake).is_empty());

        let (result, out, fake) =
            run(&["project", "create", "b", "--update-existing", "--description", "x"]);
        result.unwrap();
        assert_eq!(out, "✓ updated board \"B2\" (id 7)\n");
        assert_eq!(writes(&fake), ["PATCH /api/v1/repos/o/r/projects/7"]);
    }

    #[test]
    fn update_existing_refuses_an_ambiguous_title_and_an_empty_change() {
        use gitea_core::http::transport::Canned;
        let boards =
            r#"[{"id":7,"title":"Plan","state":"open"},{"id":8,"title":"PLAN","state":"open"}]"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/projects",
            testing::one_page(boards),
        );
        let fake = std::sync::Arc::new(fake.fallback(Canned::json(200, "{}")));
        let argv =
            ["project", "create", "plan", "--update-existing", "--description", "x", "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        let e = result.unwrap_err();
        let msg = e.to_string();
        assert!(msg.contains("2 boards match \"plan\" ignoring case (ids 7, 8)"), "{msg}");
        // `project create` has no --id, so the way out is a rename, not --id.
        assert!(!msg.contains("Name one with --id"), "{msg}");
        assert!(
            msg.contains("gea project edit Plan --host forge.test -R o/r --id <ID> --title <NEW>`"),
            "the host and the repository are carried: {msg}"
        );
        assert!(writes(&fake).is_empty());

        let (result, _, fake) = run(&["project", "create", "B", "--update-existing"]);
        let e = result.unwrap_err();
        assert!(e.to_string().starts_with("nothing to change on board \"B\""), "{e}");
        assert!(writes(&fake).is_empty());
    }

    /// Bug this prevents: `card move 42 --owner acme` on an issue no board holds suggesting
    /// `card add 42 --owner acme` with no repository, so the pasted number meant whatever
    /// repository the shell was in.
    #[tokio::test]
    async fn an_owner_scoped_card_hint_carries_the_issues_repository() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/orgs/acme/projects",
            testing::one_page("[]"),
        );
        let api = testing::api(std::sync::Arc::new(fake));
        let scope = Scope::Org { name: "acme".into(), host: "h.test".into() };
        let api_repo = RepoSlug::new("acme", "api");
        let number = (IssueIndex::new(42), Some(&api_repo));
        let e = locate(&api, &scope, None, IssueId::new(5), number).await.unwrap_err().to_string();
        assert!(
            e.contains(
                "`gea project card add 42 --host h.test -R acme/api --owner acme --project <BOARD>`"
            ),
            "{e}"
        );
    }

    /// Titles match as every lookup does: ignoring case (`roadmap` finds `Roadmap`), an exact
    /// match winning (`b` is `b`, not `B`), ambiguous only with no exact match.
    #[test]
    fn titles_match_ignoring_case_with_an_exact_match_winning() {
        let board = |id, title: &str| ProjectRef {
            id: ProjectId::new(id),
            title: title.into(),
            closed: false,
            card_type: None,
            html_url: String::new(),
        };
        let repo = Scope::Repo { owner: "o".into(), repo: "r".into(), host: "h.test".into() };
        let find = |all: &[ProjectRef], name: &str, by| {
            ops::find_in(all, &repo, name, by).map(|b| b.id).map_err(|e| e.to_string())
        };
        let all = [board(1, "Roadmap"), board(2, "B"), board(3, "b")];
        assert_eq!(find(&all, "roadmap", By::Title), Ok(ProjectId::new(1)));
        assert_eq!(find(&all, "b", By::Title), Ok(ProjectId::new(3)));
        assert_eq!(find(&all, "B", By::Title), Ok(ProjectId::new(2)));
        let e = find(&all, "nope", By::Title).unwrap_err();
        assert!(e.contains("no board"), "{e}");
        let only_case = [board(4, "Ops"), board(5, "OPS")];
        let e = find(&only_case, "ops", By::TitleOrId(None)).unwrap_err();
        assert_eq!(e, "2 boards match \"ops\" ignoring case (ids 4, 5). Name one with --id <ID>.");
        assert_eq!(
            find(&only_case, "ops", By::TitleOrId(Some(ProjectId::new(5)))),
            Ok(ProjectId::new(5))
        );
        // `--id` with a title naming another board is refused, not acted on by id alone.
        let e = find(&all, "Roadmap", By::TitleOrId(Some(ProjectId::new(2)))).unwrap_err();
        assert_eq!(
            e,
            "board 2 is called \"B\", not \"Roadmap\"; give its title with --id, or drop --id"
        );
    }

    /// Bug this prevents: `card remove --project plan` with two boards called that advising
    /// `--id`, which the card and column commands do not take, so the user was stuck; and a
    /// suggested command without `--owner` acting on the repository's boards instead.
    #[test]
    fn an_ambiguous_title_without_id_advises_a_rename_on_the_same_boards() {
        let board = |id, title: &str| ProjectRef {
            id: ProjectId::new(id),
            title: title.into(),
            closed: false,
            card_type: None,
            html_url: String::new(),
        };
        // Two boards of the very same title are as ambiguous as two that differ in case.
        let twins = [board(7, "Q3 plan"), board(8, "Q3 plan")];
        let org = Scope::Org { name: "acme".into(), host: "h.test".into() };
        let e = ops::find_in(&twins, &org, "Q3 plan", By::Title).unwrap_err().to_string();
        assert_eq!(
            e,
            "2 boards match \"Q3 plan\" ignoring case (ids 7, 8); rename one of them with \
             `gea project edit 'Q3 plan' --host h.test --owner acme --id <ID> --title <NEW>`"
        );
        // A repository's boards: the command carries the host and the repository.
        let repo = Scope::Repo { owner: "o".into(), repo: "r".into(), host: "h.test".into() };
        let e = ops::find_in(&twins, &repo, "Q3 plan", By::Title).unwrap_err().to_string();
        assert!(
            e.ends_with(
                "`gea project edit 'Q3 plan' --host h.test -R o/r --id <ID> --title <NEW>`"
            ),
            "{e}"
        );
    }

    /// `--from-template` builds a new board's columns; on an existing board it would do nothing,
    /// so it is refused rather than ignored.
    #[test]
    fn update_existing_refuses_a_template() {
        let argv = ["project", "create", "B", "--update-existing", "--from-template", "bug-triage"];
        let (result, _, fake) = run(&argv);
        assert!(result.unwrap_err().to_string().contains("--from-template"));
        assert!(writes(&fake).is_empty());
    }

    /// Titles fold beyond ASCII, as lookups do: a rename to `äRGER` clashes with `Ärger`.
    #[test]
    fn a_title_clash_folds_beyond_ascii() {
        use gitea_core::http::transport::Canned;
        let boards =
            r#"[{"id":7,"title":"B","state":"open"},{"id":8,"title":"Ärger","state":"open"}]"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/projects",
            testing::one_page(boards),
        );
        let fake = std::sync::Arc::new(fake.fallback(Canned::json(200, "{}")));
        let argv = ["project", "edit", "B", "--title", "äRGER", "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        assert!(result.unwrap_err().to_string().contains("already called \"Ärger\""));
        assert!(writes(&fake).is_empty());
    }

    /// Bug this prevents: deleting the first board and then stopping on a typo in the second.
    #[test]
    fn delete_checks_every_title_before_deleting_any() {
        let (result, _, fake) = run(&["project", "delete", "B", "Nope", "--yes"]);
        // The one failure's own code: an unknown title is a usage error.
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(writes(&fake).is_empty());

        let (result, out, fake) = run(&["project", "close", "B", "C"]);
        result.unwrap();
        assert_eq!(out, "✓ closed board \"B\"\n✓ closed board \"C\"\n");
        assert_eq!(writes(&fake).len(), 2);
    }

    #[test]
    fn id_with_two_titles_is_a_usage_error() {
        let (result, _, fake) = run(&["project", "close", "B", "C", "--id", "7"]);
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(testing::requests(&fake).iter().all(|r| !r.contains("/projects")));
    }

    /// Bug this prevents: `--json titel` printing `[{},{}]` — a board list with nothing in it —
    /// instead of saying the field does not exist.
    #[test]
    fn an_unknown_json_field_is_a_usage_error() {
        let globals = testing::json_globals("titel");
        for table in [LIST_FIELDS, BOARD_FIELDS] {
            let Err(err) = Emit::prepare(&globals, FieldTable::Local(table)) else {
                panic!("`--json titel` must be refused")
            };
            assert_eq!(err.exit_code(), 2, "{err}");
        }
    }
}
