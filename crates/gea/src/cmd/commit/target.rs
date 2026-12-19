//! Which commit a `gea commit` verb is about.
//!
//! # No REF means "here", as `gea ci` reads it
//!
//! Every verb takes an optional REF. When it is missing, the commit is the one `gea ci` would
//! report on, so the two groups answer "what about where I am?" the same way:
//!
//! | where | the commit is |
//! | --- | --- |
//! | a checkout on a branch | the server's tip of that branch, with a note when local `HEAD` differs |
//! | a checkout with a detached HEAD | that commit |
//! | outside a checkout, or `-R`/`$GEA_REPO` naming another repository | the tip of the default branch |
//!
//! The server's tip rather than the working tree's, because that is the commit CI ran on and
//! other people see; the note keeps "the checks are green" from being read as being about
//! unpushed work. `gea commit list` checks the branch the same way, then lists it by name.

use gitea_client::Api;
use gitea_core::error::{Resource, Result};
use gitea_core::types::{CommitSha, RepoSlug};

use crate::args::RevArg;
use crate::cmd::support::resolve::{self, Here};
use crate::cmd::support::{self, not_found};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// What to pass when a detached HEAD names no commit: completes `pass …`.
const INSTEAD: &str = "a REF: a branch, a tag or a commit SHA";

/// A revision resolved to one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rev {
    /// The repository the commit lives in.
    pub slug: RepoSlug,
    /// The whole commit id.
    pub sha: CommitSha,
    /// The REF as typed, or `None` for "here".
    pub given: Option<RevArg>,
}

impl Rev {
    /// How a hint or an error names this commit so that it can be typed back: the REF as typed,
    /// or the short id for "here".
    pub fn named(&self) -> String {
        match &self.given {
            Some(rev) => rev.to_string(),
            None => self.sha.short().to_owned(),
        }
    }
}

/// The commit `rev` names in the repository the command is about.
///
/// Given, the server resolves it (`GET /git/commits/{rev}`, the cheap form); a revision nothing
/// has is `ResourceNotFound` naming it. Not given, it is "here" (see the module docs).
pub async fn resolve(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    rev: Option<&RevArg>,
) -> Result<Rev> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let sha = match rev {
        Some(rev) => commit_of(api, &slug, rev).await?,
        None => match here(rt, &ctx.source)? {
            Some(Here::Detached(sha)) => on_server(api, &slug, sha).await?,
            Some(Here::Branch(branch)) => {
                let tip = resolve::branch_tip(api, &slug, &branch).await?;
                resolve::note_if_local_differs(rt.git(), &branch, &tip);
                tip
            }
            None => {
                let branch = resolve::default_branch(api, &slug).await?;
                resolve::branch_tip(api, &slug, &branch).await?
            }
        },
    };
    Ok(Rev { slug, sha, given: rev.cloned() })
}

/// The `sha=` a list route takes for `rev`: the REF as typed (no extra request), or `None` (the
/// server's default branch) outside a checkout. "Here" is resolved as [`resolve`] resolves it:
/// a branch must exist on the server (an unpushed one is "branch X not found", not an empty
/// list), with the same note when local `HEAD` differs; it is listed by name, which is its tip.
pub async fn list_from(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    rev: Option<&RevArg>,
) -> Result<(RepoSlug, Option<String>)> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let from = match rev {
        Some(rev) => Some(rev.to_string()),
        None => match here(rt, &ctx.source)? {
            Some(Here::Branch(branch)) => {
                let tip = resolve::branch_tip(api, &slug, &branch).await?;
                resolve::note_if_local_differs(rt.git(), &branch, &tip);
                Some(branch)
            }
            Some(Here::Detached(sha)) => Some(on_server(api, &slug, sha).await?.to_string()),
            None => None,
        },
    };
    Ok((slug, from))
}

/// Where the checkout is, when it is the repository's checkout at all; `None` outside one, or
/// when `-R`/`$GEA_REPO` named a repository the checkout's branch says nothing about.
fn here(rt: &Runtime, source: &gitea_core::context::RepoSource) -> Result<Option<Here>> {
    if !resolve::from_checkout(source) || rt.git().git_dir()?.is_none() {
        return Ok(None);
    }
    resolve::here(rt.git(), INSTEAD).map(Some)
}

/// The commit `rev` names, asked of the server in the cheap form (no files, stats or signature).
pub async fn commit_of(api: &Api, slug: &RepoSlug, rev: &RevArg) -> Result<CommitSha> {
    let q = gitea_client::query::RepoGetSingleCommitQuery {
        files: Some(false),
        stat: Some(false),
        verification: Some(false),
    };
    let commit =
        api.repo().get_single_commit(&slug.owner, &slug.name, rev.as_str(), &q).await.map_err(
            |e| resolve::retarget_missing(e, resolve::ref_kind(rev.as_str()), rev, slug),
        )?;
    commit.sha.parse().map_err(|_| not_found(Resource::Commit, rev, slug))
}

/// `sha`, once the server is known to have it: a detached HEAD may be a commit nobody pushed,
/// and the status route answers an unknown commit with "no checks", which would make `commit
/// status` exit 0 for work CI never saw. A commit the server lacks is `ResourceNotFound`.
async fn on_server(api: &Api, slug: &RepoSlug, sha: CommitSha) -> Result<CommitSha> {
    let q = gitea_client::query::RepoGetSingleCommitQuery {
        files: Some(false),
        stat: Some(false),
        verification: Some(false),
    };
    match api.repo().get_single_commit(&slug.owner, &slug.name, sha.as_str(), &q).await {
        Ok(_) => Ok(sha),
        Err(e) if resolve::is_missing(&e) => Err(not_found(Resource::Commit, sha.short(), slug)
            .with_hint(format!(
                "HEAD is detached at {}, which {slug} does not have; push it, or pass a REF",
                sha.short()
            ))),
        Err(e) => Err(e),
    }
}

/// The commit's web page, which is where `-w` goes for a single commit.
pub fn web_page(rt: &Runtime, rev: &Rev) -> Result<support::WebUrl> {
    support::WebUrl::root(rt).repo(&rev.slug)?.segment("commit")?.segment(rev.sha.as_str())
}
