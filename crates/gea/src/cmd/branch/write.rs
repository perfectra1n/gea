//! `gea branch create`, `rename`, `delete`.

use clap::Args as ClapArgs;
use gitea_core::dry_run::shell_word;
use gitea_core::error::{ErrorKind, Resource, Result};
use gitea_model::{Branch, CreateBranchRepoOption, RenameBranchRepoOption};

use super::read::branch_rows;
use crate::args::{RefName, RevArg, YesArg};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, resolve, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a branch on the server, from the default branch or from --source.

  gea branch create feature
  gea branch create hotfix --source v1.2.0
  gea branch create review -s f36d1a7 --json name,commit")]
pub struct CreateArgs {
    /// The new branch's name
    #[arg(value_name = "BRANCH")]
    pub branch: RefName,

    /// Branch, tag or commit to start from (default: the default branch). `-s` is gt's short
    /// spelling; this command has no state to filter
    #[arg(short = 's', long, value_name = "REF")]
    pub source: Option<RevArg>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Rename a branch on the server. Renaming the default branch makes the new name the default.

A checkout keeps the old name until you rename it there too:
  git branch -m OLD NEW && git fetch -p

  gea branch rename feature feature-2")]
pub struct RenameArgs {
    /// The branch to rename
    #[arg(value_name = "BRANCH")]
    pub from: RefName,

    /// Its new name
    #[arg(value_name = "NEW-NAME")]
    pub to: RefName,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete branches on the server. Every branch is checked before any is deleted, and the default
branch is refused.

  gea branch delete old-feature
  gea branch delete old-a old-b --yes")]
pub struct DeleteArgs {
    /// The branches to delete
    #[arg(value_name = "BRANCH", required = true, num_args = 1..)]
    pub branches: Vec<RefName>,

    #[command(flatten)]
    pub yes: YesArg,
}

pub async fn create(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &CreateArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let api = support::api(rt);
    // The server answers a source it cannot find with a 500, so it is looked up first and a
    // missing one named as typed.
    if let Some(source) = &a.source {
        resolve::commit_of(&api, &slug, source).await?;
    }
    let option = CreateBranchRepoOption {
        new_branch_name: a.branch.to_string(),
        // `old_branch_name` is deprecated; `old_ref_name` takes a branch, a tag or a commit.
        old_ref_name: a.source.as_ref().map(ToString::to_string),
        ..Default::default()
    };
    let branch: Branch =
        api.repo().create_branch(&slug.owner, &slug.name, &option).await.map_err(|e| {
            if matches!(e.kind(), ErrorKind::Conflict { .. }) {
                e.with_hint(format!(
                    "{} already exists: `{}`",
                    a.branch,
                    ctx.command(&format!("branch view {}", shell_word(a.branch.as_str())))
                ))
            } else {
                e
            }
        })?;
    let from = a.source.as_ref().map_or_else(|| "the default branch".to_owned(), |s| s.to_string());
    emit.done(&format!("Created branch {} of {slug} from {from}", branch.name));
    emit.detail(support::to_value(&branch)?, branch_rows(&branch))
}

pub async fn rename(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &RenameArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let api = support::api(rt);
    let default = resolve::default_branch(&api, &slug).await?;
    let option = RenameBranchRepoOption { name: a.to.to_string() };
    api.repo()
        .rename_branch(&slug.owner, &slug.name, a.from.as_str(), &option)
        .await
        .map_err(|e| resolve::retarget_missing(e, Resource::Branch, &a.from, &slug))?;
    emit.done(&format!("Renamed branch {} of {slug} to {}", a.from, a.to));
    if a.from.as_str() == default {
        support::note(rt.term(), &format!("{} is now the default branch of {slug}", a.to));
    }
    support::note(
        rt.term(),
        &format!(
            "in a checkout: git branch -m {} {} && git fetch -p",
            shell_word(a.from.as_str()),
            shell_word(a.to.as_str())
        ),
    );
    Ok(())
}

pub async fn delete(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &DeleteArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let api = support::api(rt);
    let default = resolve::default_branch(&api, &slug).await?;
    let plan = Plan::resolve(
        &a.branches,
        async |b: &RefName| {
            if b.as_str() == default {
                return Err(usage(format!(
                    "{b} is the default branch of {slug}; change it with `{}` first",
                    ctx.command("repo edit --default-branch OTHER")
                )));
            }
            api.repo()
                .get_branch(&slug.owner, &slug.name, b.as_str())
                .await
                .map_err(|e| resolve::retarget_missing(e, Resource::Branch, b, &slug))
        },
        |b: &Branch| b.name.clone(),
    )
    .await?;
    plan.confirm(a.yes, |b| format!("delete branch {} of {slug}", b.name))?;
    plan.run(async |b| {
        api.repo().delete_branch(&slug.owner, &slug.name, &b.name).await.map_err(|e| {
            match super::protection_hint(ctx, &b) {
                Some(hint) if matches!(e.kind(), ErrorKind::Forbidden { .. }) => e.with_hint(hint),
                Some(_) | None => e,
            }
        })?;
        emit.done(&format!("Deleted branch {} of {slug}", b.name));
        Ok(())
    })
    .await
}
