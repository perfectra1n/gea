//! `gea commit list`.

use clap::Args as ClapArgs;
use gitea_core::error::{NotFound, Result};
use gitea_core::http::encode;

use super::target;
use crate::args::RevArg;
use crate::cmd::support::{self, Emit, resolve};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List commits, newest first.

REF is a branch, a tag or a commit SHA. Without one, lists from the branch you are on, or the
default branch outside a checkout.

  gea commit list
  gea commit list v1.2.0 -L 5
  gea commit list main --path src/lib.rs
  gea commit list feature --not main
  gea commit list --json sha,commit --jq '.[].sha'")]
pub struct Args {
    /// Branch, tag or commit to list from. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,

    /// Only commits that changed this file or directory
    #[arg(long, value_name = "PATH")]
    pub path: Option<String>,

    /// Leave out the commits this ref also has
    #[arg(long, value_name = "REF")]
    pub not: Option<RevArg>,

    /// Maximum number of commits (also settable as --limit)
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,

    /// Open the commit history in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, a: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    if a.web && a.not.is_some() {
        return Err(support::usage(
            "the commit history page has no --not; drop -w to list the commits here",
        ));
    }
    let (slug, from) = target::list_from(rt, globals, &api, a.rev.as_ref()).await?;
    // A path is the repository's, from its root: `/src` and `src/` are `src` (git refuses a
    // leading `/` as outside the repository), and an empty one is no filter at all.
    let path = a.path.as_deref().map(|p| p.trim_matches('/')).filter(|p| !p.is_empty());
    if a.web {
        // The history page needs a ref: `/commits` alone is a 404.
        let from = match &from {
            Some(from) => from.clone(),
            None => resolve::default_branch(&api, &slug).await?,
        };
        let mut url = support::WebUrl::root(rt)
            .repo(&slug)?
            .segment("commits")?
            .path(&encode::path_like(&from)?);
        if let Some(path) = path {
            url = url.path(&encode::path_like(path)?);
        }
        return support::Interact::of(rt).open(&url);
    }
    // The server feeds REF and `--not` to `git rev-list` and answers one it lacks with a 500 (or,
    // with `--path`, a 404 that would read as the path's), so both are looked up first and a
    // missing one is named as typed. "Here" was checked by `list_from`.
    for rev in [&a.rev, &a.not].into_iter().flatten() {
        resolve::commit_of(&api, &slug, rev).await?;
    }
    // Stats, files and signatures cost the server work for every commit listed, so they are
    // asked for only when the output will show them. The signature lives in `commit`.
    // Whether a request has reached the repository yet: REF, --not or "here" was looked up.
    let reached = from.is_some() || a.not.is_some();
    let query = gitea_client::query::RepoGetAllCommitsQuery {
        sha: from,
        path: path.map(str::to_owned),
        not: a.not.as_ref().map(ToString::to_string),
        stat: Some(emit.selects("stats")),
        files: Some(emit.selects("files")),
        verification: Some(emit.selects("commit")),
        ..Default::default()
    };
    let ops = api.repo();
    let fetched = support::fetch(
        globals,
        a.limit,
        ops.get_all_commits(&slug.owner, &slug.name, &query),
        |p| ops.get_all_commits_page(&slug.owner, &slug.name, &query, p),
    )
    .await;
    let commits = match fetched {
        Ok(commits) => commits,
        // With `--path`, the server answers "no commit touched it" with a 404. Once a request has
        // reached the repository (REF, --not or "here" were looked up), that is an empty list, in
        // whichever shape the client classified it; before that, it may be the repository that
        // is missing, and only a resource 404 is the path's.
        Err(e) if path.is_some() && no_history(&e, reached) => support::Fetched {
            items: Vec::new(),
            total: None,
            window: support::Window::new(a.limit, globals),
        },
        Err(e) => return Err(e),
    };
    let shown = commits.counted("commits");
    let commits = commits.items;
    emit.list(&commits, shown, |table| super::table(table, &commits))
}

/// Whether a 404 from the history of a path means no commit touched it: a resource 404, or, once
/// the repository is known to exist (`reached`), one the client could not tell from a missing
/// repository ([`gitea_core::Error::answered_not_found`]).
fn no_history(e: &gitea_core::Error, reached: bool) -> bool {
    e.not_found() == Some(NotFound::Object) || (reached && e.answered_not_found())
}
