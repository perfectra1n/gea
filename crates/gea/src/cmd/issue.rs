//! `gea issue` — issues.
//!
//! Every subcommand here earns its place under `docs/porcelain-conventions.md`: the repository
//! is inferred, `@me` is resolved, labels and milestones are named rather than numbered, and
//! `create`/`edit` orchestrate several calls. What layer 2 cannot do is the point — `gea raw
//! issue create-issue` needs a milestone *id* and label *ids*, which nobody has memorised.
//!
//! # What Gitea's API cannot do, and so neither can this
//!
//! `gh issue` has two verbs with no Gitea endpoint behind them: `transfer` and `develop`. They
//! are deliberately absent rather than present-and-failing: a subcommand that exists and always
//! errors is worse than one that was never offered, because it survives into scripts. The
//! group's `--help` says so, so the absence is discoverable without reading this file. (`lock`
//! and `unlock` were once on this list; Gitea has served `PUT`/`DELETE /issues/{index}/lock`
//! for a long time, and both verbs are here.)
//!
//! # What Gitea can do that GitHub cannot
//!
//! Issue **dependencies** and **pinning with a position**, both exposed here:
//!
//! ```text
//! gea issue depends list 42            # what blocks #42, and what #42 blocks
//! gea issue depends add 42 --blocked-by 7
//! gea issue pin 42 --position 1
//! ```
//!
//! The two directions are separate endpoints and they are easy to confuse:
//! `/issues/42/dependencies` is *what blocks 42*, `/issues/42/blocks` is *what 42 blocks*.
//! `--blocked-by` and `--blocks` name the direction the way a human says it out loud.

pub mod attachment;
pub mod comment;
pub mod lock;
pub mod meta;
pub mod ops;
pub mod shared;
pub mod timeline;

use clap::{Args as ClapArgs, Subcommand};
use gitea_core::Result;
use gitea_core::types::ids::IssueIndex;

use crate::cmd::support::BodyOpts;
use crate::global::GlobalOpts;

use crate::args::{EndBound, IssueKind, StateFilter, TimeBound, UserArg, YesArg};

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage issues, including dependencies and pinned issues.

The API does not support moving issues between repositories, or creating
branches from issues.

  gea issue list -s all -l bug
  gea issue create --title 'It broke' -b 'here is how' -a @me -m 1.0
  gea issue view 42 --comments
  gea issue comment 42 --edit-last -b 'fixed the typo'
  gea issue edit 42 --add-label bug --remove-assignee @me
  gea issue edit 42 --deadline 2026-12-31 --add-project Roadmap --add-blocked-by 7
  gea issue close 42 43 44 -c 'duplicate of #41'
  gea issue lock 42 -r resolved
  gea issue timeline 42 --since 7d
  gea issue attachment upload 42 crash.log
  gea issue depends add 42 --blocked-by 7";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Create an issue
    // Boxed with `edit`: see there.
    Create(Box<CreateArgs>),
    /// List issues in a repository
    List(ListArgs),
    /// Show one issue
    View(ViewArgs),
    /// Close one or more issues
    Close(CloseArgs),
    /// Reopen one or more closed issues
    Reopen(TargetsArgs),
    /// Add a comment to an issue, or edit or delete one
    Comment(CommentArgs),
    /// Change an issue's title, body, labels, assignees, milestone, due date, boards or dependencies
    // Boxed, as `create` is: the fields they share with `pr` make these the largest leaves,
    // and clippy's `large_enum_variant` measures the whole command tree by its largest one.
    Edit(Box<EditArgs>),
    /// Delete one or more issues permanently
    Delete(DeleteArgs),
    /// Pin an issue, optionally at a position
    Pin(PinArgs),
    /// Unpin an issue
    Unpin(TargetArgs),
    /// Lock the conversation on one or more issues, so only collaborators can comment
    Lock(LockArgs),
    /// Unlock the conversation on one or more issues
    Unlock(TargetsArgs),
    /// Show what happened on an issue, in order: comments, labels, state changes, references
    Timeline(TimelineArgs),
    /// Files attached to an issue or to one of its comments
    #[command(subcommand)]
    Attachment(attachment::AttachmentCmd<TargetArgs>),
    /// Issue dependencies
    #[command(subcommand)]
    Depends(DependsCmd),
}

/// Just an issue number, for the verbs that need nothing else.
#[derive(Debug, ClapArgs)]
pub struct TargetArgs {
    /// Issue number, as you would write it: 42 or '#42'
    #[arg(value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub number: IssueIndex,
}

/// One or more issue numbers, for the verbs that act on each. All are checked before any is
/// changed.
#[derive(Debug, ClapArgs)]
pub struct TargetsArgs {
    /// Issue numbers, as you would write them: 42 or '#42'. All are checked before any is changed
    #[arg(
        value_name = "NUMBER",
        required = true,
        num_args = 1..,
        value_parser = crate::args::refusing::<IssueIndex>
    )]
    pub numbers: Vec<IssueIndex>,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Issue title. Prompted for when omitted and both streams are terminals
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Issue body
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// Read the body from a file; '-' reads stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE")]
    pub body_file: Option<String>,

    /// Compose in the editor; the first line is the title
    #[arg(short = 'e', long)]
    pub editor: bool,

    /// Open the browser's new-issue form instead of creating one
    #[arg(short = 'w', long)]
    pub web: bool,

    /// Assign a user; '@me' is you. Repeatable
    #[arg(short = 'a', long, value_name = "USER")]
    pub assignee: Vec<UserArg>,

    /// Add a label by name. Repeatable
    #[arg(short = 'l', long, value_name = "NAME")]
    pub label: Vec<String>,

    /// Milestone, by title
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// Start from a repository issue template, by name or file name
    #[arg(short = 'T', value_name = "NAME")]
    pub template: Option<String>,

    #[command(flatten)]
    pub deadline: meta::DeadlineArg,

    /// The branch or tag the issue refers to
    #[arg(long = "ref", value_name = "REF")]
    pub issue_ref: Option<meta::IssueRef>,

    #[command(flatten)]
    pub projects: meta::ProjectsArg,

    #[command(flatten)]
    pub depends: meta::DependsArg,

    #[command(flatten)]
    pub attach: attachment::AttachArg,

    /// Restore a draft written by an earlier failed run
    #[arg(long, value_name = "FILE")]
    pub recover: Option<std::path::PathBuf>,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Which issues to show
    #[arg(short = 's', long, value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,

    /// Issues, pull requests, or both. Pull requests are listed by the same route
    #[arg(long, value_enum, default_value_t = IssueKind::Issues)]
    pub kind: IssueKind,

    /// Only issues assigned to this user; '@me' is you
    #[arg(short = 'a', long, value_name = "USER")]
    pub assignee: Option<UserArg>,

    /// Only issues nobody is assigned to
    #[arg(long, conflicts_with = "assignee")]
    pub no_assignee: bool,

    /// Only issues opened by this user; '@me' is you
    #[arg(short = 'A', long, value_name = "USER")]
    pub author: Option<UserArg>,

    /// Only issues that mention this user; '@me' is you
    #[arg(long, value_name = "USER")]
    pub mention: Option<UserArg>,

    /// Only issues with this label. Repeatable
    #[arg(short = 'l', long, value_name = "NAME")]
    pub label: Vec<String>,

    /// Only issues in this milestone, by title. Repeatable: in any of them
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Vec<String>,

    /// Only issues updated since: a date, an RFC 3339 instant, or a duration ago (7d)
    #[arg(long, value_name = "WHEN")]
    pub since: Option<TimeBound>,

    /// Only issues last updated up to this point, as --since takes; a date includes that day
    #[arg(long, value_name = "WHEN")]
    pub until: Option<EndBound>,

    /// Maximum number of issues (also settable as --limit)
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,

    /// Search issue titles and bodies
    #[arg(short = 'S', long, value_name = "QUERY")]
    pub search: Option<String>,

    /// Open the issue list in a browser; takes -s, --kind issues|pulls and -S only
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    /// Also show the issue's comments
    #[arg(short = 'c', long)]
    pub comments: bool,

    /// Open the issue in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct CloseArgs {
    #[command(flatten)]
    pub targets: TargetsArgs,

    /// Leave a comment before closing (on each issue)
    #[arg(short = 'c', long, value_name = "TEXT")]
    pub comment: Option<String>,
}

#[derive(Debug, ClapArgs)]
// No title here: the editor buffer is the body whole, so `-e` says so.
#[command(mut_arg("editor", |a| a.help(crate::cmd::support::WHOLE_BUFFER_HELP)))]
pub struct CommentArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    #[command(flatten)]
    pub body: BodyOpts,

    #[command(flatten)]
    pub mode: comment::CommentMode,

    #[command(flatten)]
    pub attach: attachment::AttachArg,

    /// Open the issue in a browser to comment there
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    /// New title
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// New body
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// Read the new body from a file; '-' reads stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE")]
    pub body_file: Option<String>,

    /// Edit title and body in the editor, prefilled with the current ones
    #[arg(short = 'e', long)]
    pub editor: bool,

    /// Add a label. Repeatable
    #[arg(long, value_name = "NAME")]
    pub add_label: Vec<String>,

    /// Remove a label. Repeatable
    #[arg(long, value_name = "NAME")]
    pub remove_label: Vec<String>,

    /// Add an assignee; '@me' is you. Repeatable
    #[arg(long, value_name = "USER")]
    pub add_assignee: Vec<UserArg>,

    /// Remove an assignee; '@me' is you. Repeatable
    #[arg(long, value_name = "USER")]
    pub remove_assignee: Vec<UserArg>,

    /// Set the milestone, by title
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// Clear the milestone
    #[arg(long, conflicts_with = "milestone")]
    pub remove_milestone: bool,

    #[command(flatten)]
    pub deadline: meta::DeadlineEdit,

    #[command(flatten)]
    pub issue_ref: meta::RefEdit,

    #[command(flatten)]
    pub projects: meta::ProjectsEdit,

    #[command(flatten)]
    pub depends: meta::DependsEdit,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[command(flatten)]
    pub targets: TargetsArgs,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct LockArgs {
    #[command(flatten)]
    pub targets: TargetsArgs,

    #[command(flatten)]
    pub reason: lock::ReasonArg,
}

#[derive(Debug, ClapArgs)]
pub struct TimelineArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    #[command(flatten)]
    pub opts: timeline::TimelineOpts,
}

#[derive(Debug, ClapArgs)]
pub struct PinArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    /// Move the pin to this position, 1 being first. Gitea-only
    #[arg(long, value_name = "N")]
    pub position: Option<i64>,
}

#[derive(Debug, Subcommand)]
pub enum DependsCmd {
    /// List what blocks an issue and what it blocks
    List(TargetArgs),
    /// Record a dependency
    Add(DependsArgs),
    /// Remove a dependency
    Remove(DependsArgs),
}

#[derive(Debug, ClapArgs)]
#[command(group(clap::ArgGroup::new("direction").required(true).args(["blocked_by", "blocks"])))]
pub struct DependsArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    /// The other issue must be finished first
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub blocked_by: Option<IssueIndex>,

    /// This issue must be finished before the other one
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub blocks: Option<IssueIndex>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    ops::run(globals, args)
}

#[cfg(test)]
mod editor_help {
    use clap::CommandFactory;

    use crate::cli::Cli;

    fn editor_help(leaf: &str) -> String {
        let root = Cli::command();
        let issue = root.find_subcommand("issue").expect("issue");
        let cmd = issue.find_subcommand(leaf).unwrap_or_else(|| panic!("issue {leaf}"));
        let arg = cmd.get_arguments().find(|a| a.get_id() == "editor").expect("-e");
        arg.get_help().map(ToString::to_string).unwrap_or_default()
    }

    /// Bug this prevents: `issue comment -e` saying the editor's first line becomes a title a
    /// comment does not have; the whole buffer is its body.
    #[test]
    fn e_says_what_the_buffer_becomes() {
        assert_eq!(editor_help("comment"), crate::cmd::support::WHOLE_BUFFER_HELP);
        for leaf in ["create", "edit"] {
            assert_ne!(editor_help(leaf), crate::cmd::support::WHOLE_BUFFER_HELP, "issue {leaf}");
        }
    }
}
