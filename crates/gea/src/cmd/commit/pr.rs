//! `gea commit pr`.

use clap::Args as ClapArgs;
use gitea_core::error::{Resource, Result};
use gitea_core::types::AbbrevSha;

use crate::cmd::pr::common;
use crate::cmd::support::resolve;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show the pull request that merged a commit, as `gea pr view` shows it.

A short SHA is expanded first: locally when the repository is the checkout's, else by the server.

  gea commit pr f36d1a7
  gea commit pr f36d1a7 --json number,title")]
pub struct Args {
    /// The commit: a full or abbreviated SHA
    #[arg(value_parser = crate::args::refusing::<AbbrevSha>, value_name = "SHA")]
    pub sha: AbbrevSha,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, a: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    // The checkout's objects only say anything about the checkout's repository.
    let local = resolve::git_for_a_revision(rt, ctx, a.sha.as_str()).await?;
    let sha = resolve::expand_sha(local, &api, &slug, &a.sha).await?;
    let pr =
        api.repo().get_commit_pull_request(&slug.owner, &slug.name, sha.as_str()).await.map_err(
            |e| {
                if e.answered_not_found() {
                    resolve::retarget_missing(e, Resource::PullRequest, &a.sha, &slug).with_hint(
                        format!(
                            "no pull request merged this commit; `{}` shows it",
                            ctx.command_with("commit view", &[&a.sha.to_string()])
                        ),
                    )
                } else {
                    e
                }
            },
        )?;
    emit.one_text(&pr, |term| common::detail(&pr, term, true))
}
