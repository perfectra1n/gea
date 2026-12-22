//! `gea commit` — commits: list, view, diff, compare, CI status, and the pull request that
//! merged one.
//!
//! `gh` has no commit group; `tea` has none either. Every verb takes an optional REF (a branch,
//! a tag or a commit SHA, resolved by the server) and without one acts on the commit `gea ci`
//! would report on: see [`target`]. `commit status` shares `gea pr checks`'s table and exit
//! codes through [`crate::cmd::status_checks`], and `commit diff` shares `gea pr diff`'s
//! escape-sequence defence through [`crate::cmd::diff_view`].

pub mod compare;
pub mod diff;
pub mod list;
pub mod pr;
pub mod status;
pub mod target;
pub mod view;

use crate::output::table::Cell;
use clap::{Args as ClapArgs, Subcommand};
use gitea_client::fields;
use gitea_core::error::Result;

use crate::cmd::support::{Emit, FieldTable, Prepared, in_runtime};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Commits: list, view, diff, compare, CI status.

Without a REF, a verb acts on the commit `gea ci` reports on: the server's tip of the branch
you are on (detached: HEAD), or the default branch outside a checkout.

  gea commit list -L 5
  gea commit view v1.2.0
  gea commit diff f36d1a7
  gea commit compare main...feature
  gea commit status main
  gea commit pr f36d1a7")]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List commits, newest first
    List(list::Args),
    /// Show a commit: author, signature, stats, message and files
    View(view::Args),
    /// Show a commit's diff, or its patch
    Diff(diff::Args),
    /// List the commits one ref has that another has not
    Compare(compare::Args),
    /// Show a commit's CI checks; exits 1 when one failed, 8 while one is pending
    #[command(long_about = status::LONG_ABOUT)]
    Status(status::Args),
    /// Show the pull request that merged a commit
    Pr(pr::Args),
}

impl Cmd {
    /// What the verb's `--json` selects from, answered before anything is built.
    fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) | Self::View(_) => FieldTable::Model(fields::FIELDS_COMMIT),
            Self::Compare(_) => FieldTable::Model(fields::FIELDS_COMPARE),
            Self::Status(_) => FieldTable::Model(fields::FIELDS_COMBINED_STATUS),
            Self::Pr(_) => FieldTable::Model(fields::FIELDS_PULL_REQUEST),
            // The diff itself, as `gea pr diff` prints it: no document to select from.
            Self::Diff(_) => FieldTable::Ignored,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    match &args.command {
        Cmd::List(a) => {
            in_runtime(globals, emit, async |rt, out| list::run(rt, globals, a, out).await)
        }
        Cmd::View(a) => {
            in_runtime(globals, emit, async |rt, out| view::run(rt, globals, a, out).await)
        }
        Cmd::Diff(a) => {
            in_runtime(globals, emit, async |rt, out| diff::run(rt, globals, a, out).await)
        }
        Cmd::Compare(a) => {
            // Malformed BASE...HEAD is a usage error before any credential lookup.
            let spec = compare::CompareSpec::parse(&a.refs)?;
            in_runtime(globals, emit, async |rt, out| {
                compare::run(rt, globals, a, &spec, out).await
            })
        }
        Cmd::Status(a) => {
            in_runtime(globals, emit, async |rt, out| status::run(rt, globals, a, out).await)
        }
        Cmd::Pr(a) => in_runtime(globals, emit, async |rt, out| pr::run(rt, globals, a, out).await),
    }
}

/// The first line of a commit message: what a SUBJECT column shows.
pub(crate) fn subject(message: &str) -> &str {
    message.lines().next().unwrap_or_default()
}

/// Who wrote a commit, as a column shows it: the Gitea login when the author has an account,
/// else the name in the commit.
pub(crate) fn author(commit: &gitea_model::Commit) -> Cell {
    match commit.author.as_ref().map(|u| u.login.as_str()).filter(|l| !l.is_empty()) {
        // A login is a name; a display name, when there is no account, is prose.
        Some(login) => Cell::name(login),
        None => Cell::prose(
            commit
                .commit
                .as_ref()
                .and_then(|c| c.author.as_ref())
                .map(|a| a.name.clone())
                .unwrap_or_default(),
        ),
    }
}

/// The `commit list` table, shared with `commit compare`: `SHA SUBJECT AUTHOR DATE`, every cell
/// defanged (the subject and the author are whatever the committer typed).
pub(crate) fn table(table: &mut crate::output::Table, commits: &[gitea_model::Commit]) {
    use crate::cmd::support::render::{Blank, ago};
    table.headers(["SHA", "SUBJECT", "AUTHOR", "DATE"]);
    for c in commits {
        table.row([
            Cell::name(gitea_core::types::sha::abbreviate(
                &c.sha,
                gitea_core::types::CommitSha::SHORT,
            )),
            Cell::prose(subject(c.commit.as_ref().map_or("", |rc| rc.message.as_str()))),
            author(c),
            Cell::name(ago(c.created.as_ref(), Blank::Empty)),
        ]);
    }
}

#[cfg(test)]
mod tests;
