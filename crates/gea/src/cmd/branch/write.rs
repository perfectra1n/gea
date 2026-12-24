//! `gea branch create`, `rename`, `delete`.

use clap::Args as ClapArgs;
use gitea_core::context::{GitCtx, RepoSource};
use gitea_core::dry_run::shell_word;
use gitea_core::error::{Error, ErrorKind, Resource, Result};
use gitea_core::types::RepoSlug;
use gitea_model::{Branch, CreateBranchRepoOption, RenameBranchRepoOption};

use super::read::branch_rows;
use crate::args::{RefName, RevArg, YesArg};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, resolve, usage};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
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

A checkout keeps the old name, tracking the old upstream, until you rename it there too:
  git branch -m OLD NEW && git fetch -p && git branch -u origin/NEW NEW
The note printed after a rename names the remote the local branch tracks.

  gea branch rename feature feature-2")]
pub struct RenameArgs {
    /// The branch to rename
    #[arg(value_name = "BRANCH")]
    pub from: RefName,

    /// Its new name
    #[arg(value_name = "NEW-NAME")]
    pub to: RefName,
}

/// `gea branch delete --help`. On the variant in `cmd::branch`: a doc comment there overrides a
/// `long_about` on this struct.
pub const DELETE_LONG_ABOUT: &str = "\
Delete branches on the server. Every branch is checked before any is deleted, and the default
branch is refused, as is one an open pull request is based on or has as its head, in this
repository or across its fork network: Gitea closes those. --force deletes it even though
open pull requests use it, and they will be closed.

  gea branch delete old-feature
  gea branch delete old-a old-b --yes";

#[derive(Debug, ClapArgs)]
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
                    ctx.command_with("branch view", &[a.branch.as_str()])
                ))
            } else {
                e
            }
        })?;
    let from = a.source.as_ref().map_or_else(|| "the default branch".to_owned(), |s| s.to_string());
    emit.done(&format!("Created branch {} of {slug} from {from}", defang_line(&branch.name)));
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
    // Asked before the rename: the checkout's branch config is about the repository only when
    // this is a checkout of it, and a token the server refuses fails before anything changes.
    let here = resolve::checkout_is_of(rt, ctx).await?;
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
    let remote = shell_word(&tracked_remote(rt.git(), &ctx.source, here, a.from.as_str()));
    let (from, to) = (shell_word(a.from.as_str()), shell_word(a.to.as_str()));
    support::note(
        rt.term(),
        &format!(
            "in a checkout: git branch -m {from} {to} && git fetch -p && git branch -u \
             {remote}/{to} {to}"
        ),
    );
    Ok(())
}

/// The remote a checkout's `branch` tracks, for the rename note: `branch.<name>.remote` when the
/// repository is the checkout's (`here`, [`resolve::checkout_is_of`]) and it names a remote (not `.`, a local upstream), else the
/// remote the repository was found through, else `origin`. A renamed branch keeps tracking its
/// old name, which `fetch -p` then prunes, so the note sets the upstream to the new one.
fn tracked_remote(git: &dyn GitCtx, source: &RepoSource, here: bool, branch: &str) -> String {
    let configured = || {
        git.config_get(&format!("branch.{branch}.remote"))
            .ok()
            .flatten()
            .filter(|r| !r.is_empty() && r != ".")
    };
    here.then(configured)
        .flatten()
        .or_else(|| match source {
            RepoSource::Remote { remote, .. } | RepoSource::GitConfig { remote, .. } => {
                Some(remote.clone())
            }
            RepoSource::Flag | RepoSource::Env { .. } | RepoSource::Url => None,
        })
        .unwrap_or_else(|| "origin".to_owned())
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
    // The fork network is walked once for all of them, and what it did not look into said once,
    // after the last.
    let mut network = crate::cmd::pr::cleanup::Network::for_branches(rt.is_debug());
    let plan = Plan::resolve(
        &a.branches,
        async |b: &RefName| {
            if b.as_str() == default {
                return Err(usage(format!(
                    "{b} is the default branch of {slug}; change it with `{}` first",
                    ctx.command("repo edit --default-branch OTHER")
                )));
            }
            let found = api
                .repo()
                .get_branch(&slug.owner, &slug.name, b.as_str())
                .await
                .map_err(|e| resolve::retarget_missing(e, Resource::Branch, b, &slug))?;
            // Gitea closes every open pull request based on a branch it deletes, and the ones
            // whose head it is, wherever their base: `--force` is the only way past them.
            if !globals.force {
                use crate::cmd::pr::cleanup;
                let used = cleanup::used_by(&api, &slug, b.as_str(), None, &mut network).await;
                let used = used.map_err(|u| u.into_error(b.as_str()))?;
                if !used.is_empty() {
                    return Err(in_use(b.as_str(), rt.host(), &slug, &used));
                }
            }
            Ok(found)
        },
        |b: &Branch| b.name.clone(),
    )
    .await;
    network.tell(support::warn);
    let plan = plan?;
    plan.confirm(a.yes, |b| format!("delete branch {} of {slug}", defang_line(&b.name)))?;
    plan.run(async |b| {
        api.repo().delete_branch(&slug.owner, &slug.name, &b.name).await.map_err(|e| {
            match super::protection_hint(ctx, &b) {
                Some(hint) if matches!(e.kind(), ErrorKind::Forbidden { .. }) => e.with_hint(hint),
                Some(_) | None => e,
            }
        })?;
        emit.done(&format!("Deleted branch {} of {slug}", defang_line(&b.name)));
        Ok(())
    })
    .await
}

/// The refusal to delete `branch`, which the open pull requests `used` use: deleting it would
/// close them. Names each, and what frees the branch.
fn in_use(
    branch: &str,
    host: &gitea_core::config::HostKey,
    slug: &RepoSlug,
    used: &[crate::cmd::pr::cleanup::UsedBy],
) -> Error {
    // What frees it, as `pr clean` says it: the retarget command reaching this repository.
    let said = crate::cmd::pr::cleanup::in_use(branch, host, slug, used, false);
    usage(defang_line(&format!("{said}; or pass --force to delete it anyway")))
}

#[cfg(test)]
mod tests {
    use gitea_core::context::git::FakeGit;

    use super::*;

    /// `branch delete --help` is wrapped as the help around it is: no line past the width of
    /// its first.
    #[test]
    fn the_delete_help_is_wrapped_to_the_width_of_the_rest() {
        let width = DELETE_LONG_ABOUT.lines().next().map_or(0, str::len);
        for line in DELETE_LONG_ABOUT.lines() {
            assert!(line.len() <= width, "{} columns: {line}", line.len());
        }
    }

    fn found_through(remote: &str) -> RepoSource {
        RepoSource::Remote { remote: remote.to_owned(), score: 3 }
    }

    /// Bug this prevents: the rename note's `git branch -m OLD NEW && git fetch -p` leaving NEW
    /// tracking `origin/OLD`, which the prune deletes, so the next `git pull` fails. The note
    /// sets the upstream on the remote the branch really tracks.
    #[test]
    fn the_rename_note_uses_the_remote_the_branch_tracks() {
        let git = FakeGit::repo()
            .with_remote("origin", "https://forge.test/me/r.git")
            .with_remote("upstream", "https://forge.test/o/r.git")
            .with_config("branch.feature.remote", "upstream");
        assert_eq!(tracked_remote(&git, &found_through("origin"), true, "feature"), "upstream");
        // Not tracked (or tracking a local branch): the remote the repository was found through.
        assert_eq!(tracked_remote(&git, &found_through("origin"), true, "other"), "origin");
        let local = FakeGit::repo().with_config("branch.feature.remote", ".");
        assert_eq!(tracked_remote(&local, &found_through("fork"), true, "feature"), "fork");
        // A repository the checkout is not one of: its config says nothing about it.
        assert_eq!(tracked_remote(&git, &RepoSource::Flag, false, "feature"), "origin");
        // Bug this prevents: `-R o/r` naming the very repository this is a checkout of taken for
        // another, so the note sent the branch to `origin`. The checkout's own verdict decides.
        assert_eq!(tracked_remote(&git, &RepoSource::Flag, true, "feature"), "upstream");
    }
}
