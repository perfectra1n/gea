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
use gitea_core::context::git::GitCtx;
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
    let commit = api
        .repo()
        .get_single_commit(&slug.owner, &slug.name, rev.as_str(), &q)
        .await
        .map_err(|e| resolve::retarget_missing(e, Resource::Commit, rev, slug))?;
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

/// The commit any revision names — a whole id, a short one, `HEAD~2`, a branch or a tag — as
/// a whole id, for a command that filters or compares by commit (`run list --commit`,
/// `run watch --expect-head`).
///
/// * A whole id (40 or 64 hex digits) is used as typed: no request.
/// * Anything else is looked up: `git rev-parse --verify <rev>^{commit}` in the checkout when
///   `git` is given (so `HEAD` means the commit on screen), else — or when the checkout does not
///   know it — the server's commit lookup, which takes branch and tag names too.
/// * A value of 4 to 39 hex digits (`f36d`, `1234567`) is taken for a short commit id, and the
///   answer, from either source, must **start with what was typed**: both lookups also resolve
///   ref names, and a branch called `cafe` answering with its tip would otherwise pass for
///   commit `cafe…`. Such a branch is reached as `refs/heads/cafe`.
///
/// Pass `git` only when the repository is the checkout's ([`resolve::from_checkout`]).
pub async fn revision(
    git: Option<&dyn GitCtx>,
    api: &Api,
    slug: &RepoSlug,
    rev: &RevArg,
) -> Result<CommitSha> {
    let typed = rev.as_str();
    if let Ok(full) = typed.parse::<CommitSha>() {
        return Ok(full);
    }
    let short = short_sha(typed);
    let accept = |full: CommitSha| match &short {
        Some(prefix) => full.as_str().starts_with(prefix.as_str()).then_some(full),
        None => Some(full),
    };
    if let Some(git) = git
        && git.git_dir()?.is_some()
    {
        let out = git.try_run(&["rev-parse", "--verify", &format!("{typed}^{{commit}}")])?;
        if out.ok
            && let Some(full) = out.stdout.parse::<CommitSha>().ok().and_then(accept)
        {
            return Ok(full);
        }
    }
    let found = commit_of(api, slug, rev).await?;
    accept(found).ok_or_else(|| not_found(Resource::Commit, rev, slug))
}

/// `typed`, lowercased, when it could be a short commit id: 4 to 39 hex digits.
fn short_sha(typed: &str) -> Option<String> {
    ((4..=39).contains(&typed.len()) && typed.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| typed.to_ascii_lowercase())
}

/// The commit's web page, which is where `-w` goes for a single commit.
pub fn web_page(rt: &Runtime, rev: &Rev) -> support::WebUrl {
    support::WebUrl::root(rt).repo(&rev.slug).segment("commit").segment(rev.sha.as_str())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::context::git::{FakeGit, GitOutput};
    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing::{self, on};

    const SHA: &str = "f36d1a7c2b9e4d8a1f0e3c5b7a9d2e4f6a8c0b1d";

    fn rev(s: &str) -> RevArg {
        s.parse().unwrap()
    }

    /// `run list --commit HEAD` in a checkout: the commit on screen, asked of git, no request.
    #[tokio::test]
    async fn a_revision_is_resolved_by_git_in_a_checkout() {
        let git =
            FakeGit::repo().with_response(GitOutput::success().with_stdout(format!("{SHA}\n")));
        let fake = Arc::new(testing::transport());
        let sha = revision(
            Some(&git),
            &testing::api(fake.clone()),
            &RepoSlug::new("o", "r"),
            &rev("HEAD"),
        )
        .await
        .unwrap();
        assert_eq!(sha.as_str(), SHA);
        assert_eq!(git.command_lines(), ["rev-parse --verify HEAD^{commit}"]);
        assert_eq!(fake.call_count(), 0);
    }

    /// Outside a checkout (or `-R` naming another repository) a branch name is the server's.
    #[tokio::test]
    async fn a_revision_outside_a_checkout_asks_the_server() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/git/commits/main",
            Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#)),
        ));
        let sha =
            revision(None, &testing::api(fake.clone()), &RepoSlug::new("o", "r"), &rev("main"))
                .await
                .unwrap();
        assert_eq!(sha.as_str(), SHA);
        let q = &fake.calls()[0].query;
        assert!(q.contains("files=false") && q.contains("stat=false"), "{q}");
    }

    /// The reported bug: `run list --commit f36d1a7` sent the seven digits as `head_sha`, which
    /// Gitea compares whole, so it matched nothing. A short id is expanded first.
    #[tokio::test]
    async fn a_short_sha_is_expanded_and_must_start_with_what_was_typed() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/git/commits/f36d1a7",
            Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#)),
        ));
        let sha = revision(None, &testing::api(fake), &RepoSlug::new("o", "r"), &rev("f36d1a7"))
            .await
            .unwrap();
        assert_eq!(sha.as_str(), SHA);

        // A branch named like a commit answers with its tip, which is not this commit.
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/git/commits/deadbee",
            Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#)),
        ));
        let err = revision(None, &testing::api(fake), &RepoSlug::new("o", "r"), &rev("deadbee"))
            .await
            .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
    }

    #[tokio::test]
    async fn a_full_sha_needs_no_lookup() {
        let git = FakeGit::repo();
        let fake = Arc::new(testing::transport());
        let sha =
            revision(Some(&git), &testing::api(fake.clone()), &RepoSlug::new("o", "r"), &rev(SHA))
                .await
                .unwrap();
        assert_eq!(sha.as_str(), SHA);
        assert!(git.command_lines().is_empty());
        assert_eq!(fake.call_count(), 0);
    }

    /// An all-digit or very short hex value is a candidate short id too, and the server's answer
    /// must start with it — `1234` naming a branch whose tip is another commit is not a match.
    #[tokio::test]
    async fn every_short_hex_value_is_prefix_checked() {
        let answer = |typed: &str| {
            Arc::new(on(
                testing::transport(),
                "GET",
                &format!("/api/v1/repos/o/r/git/commits/{typed}"),
                Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#)),
            ))
        };
        for (typed, ok) in [("f36d", true), ("F36D1A7", true), ("1234", false), ("1234567", false)]
        {
            let got =
                revision(None, &testing::api(answer(typed)), &RepoSlug::new("o", "r"), &rev(typed))
                    .await;
            assert_eq!(got.is_ok(), ok, "{typed}: {got:?}");
            if let Err(e) = got {
                assert_eq!(e.exit_code(), 5, "{typed}");
            }
        }
        // In a checkout too: a local answer that does not start with it is not this commit.
        let git =
            FakeGit::repo().with_response(GitOutput::success().with_stdout(format!("{SHA}\n")));
        let got = revision(
            Some(&git),
            &testing::api(answer("1234")),
            &RepoSlug::new("o", "r"),
            &rev("1234"),
        )
        .await;
        assert_eq!(got.unwrap_err().exit_code(), 5);
    }

    /// A revision nothing has is "commit X not found" (exit 5), not a bare 404.
    #[tokio::test]
    async fn an_unknown_revision_is_not_found() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/git/commits/nope",
            Canned::json(404, r#"{"message":"not found"}"#),
        ));
        let err = revision(None, &testing::api(fake), &RepoSlug::new("o", "r"), &rev("nope"))
            .await
            .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
    }
}
