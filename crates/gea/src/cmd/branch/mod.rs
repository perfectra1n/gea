//! `gea branch` — branches on the server, and the rules that protect them.
//!
//! `gh` has no branch group (branches are a `git` matter there); `tea` has `branches list` and
//! `protect`. Gitea's branch routes are worth a porcelain for three things `gea raw` does not do:
//! a list that marks the default and the protected branches, a delete that checks every branch
//! (and refuses the default one) before deleting any, and protection rules named by the branch
//! or pattern they protect, edited with `--add-X`/`--remove-X` so a change never drops a setting
//! somebody else made. See [`protect`] for the rules and [`crate::cmd::protection`] for how a
//! name becomes a rule.

pub mod protect;
pub mod read;
pub mod write;

#[cfg(test)]
mod tests;

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::fields;
use gitea_core::error::Result;

use crate::cmd::support::{Emit, FieldTable, Prepared, in_runtime};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Branches on the server, and the rules that protect them.

  gea branch list
  gea branch view main
  gea branch create feature --source main
  gea branch rename feature feature-2
  gea branch delete old-a old-b --yes
  gea branch protect main --required-approvals 2 --add-status-check ci/build
  gea branch protect --pattern 'release/*'
  gea branch protection list
  gea branch unprotect 'release/*' --yes")]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List branches
    List(read::ListArgs),
    /// Show a branch: its tip, protection and what you may do on it
    View(read::ViewArgs),
    /// Create a branch on the server
    Create(write::CreateArgs),
    /// Rename a branch on the server
    Rename(write::RenameArgs),
    /// Delete branches on the server
    #[command(long_about = write::DELETE_LONG_ABOUT)]
    Delete(write::DeleteArgs),
    /// Protect branches, or change their protection
    Protect(protect::ProtectArgs),
    /// Remove branch protection rules
    Unprotect(protect::UnprotectArgs),
    /// Branch protection rules
    Protection(read::ProtectionArgs),
}

impl Cmd {
    /// What the verb's `--json` selects from, answered before anything is built.
    fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) | Self::View(_) | Self::Create(_) => {
                FieldTable::Model(fields::FIELDS_BRANCH)
            }
            Self::Protect(_) | Self::Protection(_) => {
                FieldTable::Model(fields::FIELDS_BRANCH_PROTECTION)
            }
            // A confirmation on stderr; the routes answer with nothing.
            Self::Rename(_) | Self::Delete(_) | Self::Unprotect(_) => FieldTable::Ignored,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    match &args.command {
        Cmd::List(a) => {
            in_runtime(globals, emit, async |rt, out| read::list(rt, globals, a, out).await)
        }
        Cmd::View(a) => {
            in_runtime(globals, emit, async |rt, out| read::view(rt, globals, a, out).await)
        }
        Cmd::Create(a) => {
            in_runtime(globals, emit, async |rt, out| write::create(rt, globals, a, out).await)
        }
        Cmd::Rename(a) => {
            in_runtime(globals, emit, async |rt, out| write::rename(rt, globals, a, out).await)
        }
        Cmd::Delete(a) => {
            in_runtime(globals, emit, async |rt, out| write::delete(rt, globals, a, out).await)
        }
        Cmd::Protect(a) => {
            // A contradictory pair of flags costs nothing and changes nothing.
            let change = protect::ProtectionChange::check(a)?;
            in_runtime(globals, emit, async |rt, out| {
                protect::protect(rt, globals, a, &change, out).await
            })
        }
        Cmd::Unprotect(a) => {
            in_runtime(globals, emit, async |rt, out| protect::unprotect(rt, globals, a, out).await)
        }
        Cmd::Protection(p) => match &p.command {
            read::ProtectionCmd::List => in_runtime(globals, emit, async |rt, out| {
                read::protection_list(rt, globals, out).await
            }),
            read::ProtectionCmd::View(a) => in_runtime(globals, emit, async |rt, out| {
                read::protection_view(rt, globals, a, out).await
            }),
        },
    }
}

/// How to unprotect a protected branch of `ctx`'s repository, for an error about it: the
/// branch's own rule by name, or, when a pattern rule covers it, that rule, saying it covers other
/// branches too. `None` when the branch is not protected.
pub(crate) fn protection_hint(
    ctx: &gitea_core::context::RepoContext,
    b: &gitea_model::Branch,
) -> Option<String> {
    let rule = &b.effective_branch_protection_name;
    if !b.protected || rule.is_empty() {
        return None;
    }
    let unprotect = ctx.command_with("branch unprotect", &[rule]);
    let hint = if crate::cmd::protection::RulePattern::is_exactly(rule, &b.name) {
        format!("{} is protected: `{unprotect}`", defang_line(&b.name))
    } else {
        format!(
            "{} is protected by the rule {rule}, which covers every branch it matches, not only \
             this one: `{unprotect}` unprotects them all",
            defang_line(&b.name)
        )
    };
    // The rule name is the server's text: quoted for the shell, then defanged for the terminal.
    Some(crate::output::table::defang_line(&hint))
}
