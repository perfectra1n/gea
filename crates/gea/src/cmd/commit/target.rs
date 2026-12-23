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

use crate::args::{LocalRev, RevArg};
use crate::cmd::support::resolve::{self, Here};
use crate::cmd::support::{self, not_found, usage};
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
    /// or the full id for "here" (a short one may match a second commit by the time it is pasted).
    pub fn named(&self) -> String {
        match &self.given {
            Some(rev) => rev.to_string(),
            None => self.sha.to_string(),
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
        Some(rev) => resolve::commit_of(api, &slug, rev).await?,
        None => match here(rt, ctx).await? {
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
/// server's default branch) outside a checkout. "Here" is resolved as [`resolve()`] resolves it:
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
        None => match here(rt, ctx).await? {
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
/// when `-R`/`$GEA_REPO` named a repository the checkout's branch says nothing about. Whether
/// the checkout matters is decided first, so git that cannot find a repository here fails only
/// a command that would read it.
async fn here(rt: &Runtime, ctx: &gitea_core::context::RepoContext) -> Result<Option<Here>> {
    if !resolve::checkout_is_of(rt, ctx).await? || rt.git().git_dir()?.is_none() {
        return Ok(None);
    }
    resolve::here(rt.git(), INSTEAD).map(Some)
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
        Err(e) if e.answered_not_found() => Err(not_found(Resource::Commit, sha.short(), slug)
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
/// * A value of 4 to 39 hex digits (`f36d`, `cafe`, `1234567`) may be a short commit id *or* a
///   branch or tag name, so it is resolved both ways: as a ref (the checkout's
///   `refs/heads/`/`refs/tags/` when `git` is given, else the server's branch and tag), and as a
///   commit prefix (an answer that starts with what was typed). One answer is used as it is; two
///   that differ are refused as ambiguous, naming both forms, where git only warns — a watch
///   guarding the wrong commit is worse than a question; neither is not found.
///
/// The commit lookup itself prefers ref names (on the server as in git), so a prefix shadowed by
/// a ref of the same name is not seen as a separate commit: that case resolves to the ref.
///
/// Pass `git` only when the repository is the checkout's ([`resolve::checkout_is_of`]).
pub async fn revision(
    git: Option<&dyn GitCtx>,
    api: &Api,
    slug: &RepoSlug,
    local: &LocalRev,
) -> Result<CommitSha> {
    let typed = local.as_str();
    if let Ok(full) = typed.parse::<CommitSha>() {
        return Ok(full);
    }
    let git = match git {
        Some(g) if g.git_dir()?.is_some() => Some(g),
        Some(_) | None => None,
    };
    if let Some(prefix) = short_sha(typed) {
        let rev = &local.on_server()?;
        let as_commit = commit_prefix(git, api, slug, rev, &prefix).await?;
        // The ref lookup only guards against an ambiguity: when it fails (a token that may not
        // read branches, a proxy error) and the value is a commit, the commit stands, said aloud.
        let as_ref = match (ref_tip(git, api, slug, typed).await, &as_commit) {
            (Ok(found), _) => found,
            (Err(e), Some(commit)) if !e.answered_not_found() => {
                support::warn(&format!(
                    "warning: could not check whether {typed} is also a branch or tag ({e}); \
                     using it as the commit {}",
                    commit.short()
                ));
                None
            }
            (Err(e), _) => return Err(e),
        };
        return match (as_ref, as_commit) {
            (Some((kind, tip)), Some(commit)) if tip != commit => Err(usage(format!(
                "{typed} is both a {kind} (at {}) and a commit prefix ({}); pass refs/{}/{typed} \
                 or the full SHA",
                tip.short(),
                commit.short(),
                if kind == "tag" { "tags" } else { "heads" }
            ))),
            (Some((_, tip)), _) => Ok(tip),
            (None, Some(commit)) => Ok(commit),
            (None, None) => Err(not_found(Resource::Commit, rev, slug)),
        };
    }
    if let Some(git) = git
        && let Some(full) = local_commit(git, typed)?
    {
        return Ok(full);
    }
    resolve::commit_of(api, slug, &local.on_server()?).await
}

/// `git rev-parse --verify <rev>^{commit}`, when the checkout has it.
fn local_commit(git: &dyn GitCtx, rev: &str) -> Result<Option<CommitSha>> {
    let out = git.try_run(&["rev-parse", "--verify", &format!("{rev}^{{commit}}")])?;
    Ok(if out.ok { out.stdout.parse::<CommitSha>().ok() } else { None })
}

/// The commit `name` names as a branch or a tag: the checkout's when it has one, else the
/// server's. `("branch" | "tag", tip)`.
async fn ref_tip(
    git: Option<&dyn GitCtx>,
    api: &Api,
    slug: &RepoSlug,
    name: &str,
) -> Result<Option<(&'static str, CommitSha)>> {
    if let Some(git) = git {
        for (kind, space) in [("branch", "refs/heads"), ("tag", "refs/tags")] {
            if let Some(tip) = local_commit(git, &format!("{space}/{name}"))? {
                return Ok(Some((kind, tip)));
            }
        }
    }
    match resolve::branch_tip(api, slug, name).await {
        Ok(tip) => return Ok(Some(("branch", tip))),
        Err(e) if e.answered_not_found() => {}
        Err(e) => return Err(e),
    }
    match api.repo().get_tag(&slug.owner, &slug.name, name).await {
        Ok(tag) => Ok(tag.commit.and_then(|c| c.sha.parse().ok()).map(|tip| ("tag", tip))),
        Err(e) if e.answered_not_found() => Ok(None),
        Err(e) => Err(e),
    }
}

/// The commit whose id starts with `prefix`: the checkout's answer, else the server's, either
/// accepted only when it does start with it.
async fn commit_prefix(
    git: Option<&dyn GitCtx>,
    api: &Api,
    slug: &RepoSlug,
    rev: &RevArg,
    prefix: &str,
) -> Result<Option<CommitSha>> {
    let starts = |full: &CommitSha| full.as_str().starts_with(prefix);
    if let Some(git) = git
        && let Some(full) = local_commit(git, prefix)?.filter(starts)
    {
        return Ok(Some(full));
    }
    match resolve::commit_of(api, slug, rev).await {
        Ok(full) => Ok(Some(full).filter(starts)),
        Err(e) if e.answered_not_found() => Ok(None),
        Err(e) => Err(e),
    }
}

/// `typed`, lowercased, when it could be a short commit id: 4 to 39 hex digits.
fn short_sha(typed: &str) -> Option<String> {
    ((4..=39).contains(&typed.len()) && typed.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| typed.to_ascii_lowercase())
}

/// The commit's web page, which is where `-w` goes for a single commit.
pub fn web_page(rt: &Runtime, rev: &Rev) -> Result<support::WebUrl> {
    support::WebUrl::root(rt).repo(&rev.slug)?.segment("commit")?.segment(rev.sha.as_str())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::context::git::{FakeGit, GitOutput};
    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing::{self, on};

    const SHA: &str = "f36d1a7c2b9e4d8a1f0e3c5b7a9d2e4f6a8c0b1d";

    fn rev(s: &str) -> LocalRev {
        s.parse().unwrap()
    }

    /// Bug this prevents: `commit list --host H -R o/r` failing where git cannot even find the
    /// repository here (a directory git refuses as another user's), though the checkout was
    /// never going to be read for a repository named with `-R`. Whether the checkout matters is
    /// decided first; git is asked only then.
    #[test]
    fn a_named_repository_needs_no_git_here() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/commits",
            Canned::json(200, "[]"),
        ));
        let (result, _) = testing::run_captured(
            &["commit", "list", "--host", "forge.test", "-R", "o/r", "--json", "sha"],
            Arc::clone(&fake),
            || FakeGit::repo().with_failing_git_dir(),
        );
        result.expect("listed without asking git");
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

    const OTHER: &str = "1234567aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// A server where `typed` is (or is not) a branch at `branch`, and where the commit lookup
    /// of `typed` answers `commit` (or 404). No tag of that name.
    fn server(
        typed: &str,
        branch: Option<&str>,
        commit: Option<&str>,
    ) -> Arc<gitea_core::http::FakeTransport> {
        let missing = || {
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            )
        };
        let fake = on(
            testing::transport(),
            "GET",
            &format!("/api/v1/repos/o/r/branches/{typed}"),
            match branch {
                Some(tip) => {
                    Canned::json(200, format!(r#"{{"name":"{typed}","commit":{{"id":"{tip}"}}}}"#))
                }
                None => missing(),
            },
        );
        let fake = on(fake, "GET", &format!("/api/v1/repos/o/r/tags/{typed}"), missing());
        Arc::new(on(
            fake,
            "GET",
            &format!("/api/v1/repos/o/r/git/commits/{typed}"),
            match commit {
                Some(sha) => Canned::json(200, format!(r#"{{"sha":"{sha}"}}"#)),
                None => missing(),
            },
        ))
    }

    async fn resolved(
        fake: Arc<gitea_core::http::FakeTransport>,
        typed: &str,
    ) -> Result<CommitSha> {
        revision(None, &testing::api(fake), &RepoSlug::new("o", "r"), &rev(typed)).await
    }

    /// The reported bug: `run list --commit f36d1a7` sent the seven digits as `head_sha`, which
    /// Gitea compares whole, so it matched nothing. A short id is expanded first.
    #[tokio::test]
    async fn a_plain_short_sha_is_expanded() {
        let got = resolved(server("f36d1a7", None, Some(SHA)), "f36d1a7").await.unwrap();
        assert_eq!(got.as_str(), SHA);
        let got = resolved(server("F36D", None, Some(SHA)), "F36D").await.unwrap();
        assert_eq!(got.as_str(), SHA, "case does not matter for an id");
    }

    /// A branch named `cafe` keeps working: its tip does not start with `cafe`, so the commit
    /// lookup (which the server answers with the branch) is no second candidate.
    #[tokio::test]
    async fn a_hex_named_branch_is_that_branch() {
        let got = resolved(server("cafe", Some(SHA), Some(SHA)), "cafe").await.unwrap();
        assert_eq!(got.as_str(), SHA);
    }

    /// A branch `1234567` and a different commit starting `1234567`: refused, naming both.
    #[tokio::test]
    async fn a_branch_and_a_different_commit_prefix_are_ambiguous() {
        let err = resolved(server("1234567", Some(SHA), Some(OTHER)), "1234567").await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        let msg = err.to_string();
        assert!(msg.contains("both a branch") && msg.contains("refs/heads/1234567"), "{msg}");
        // The same commit both ways is no ambiguity.
        let got = resolved(server("1234567", Some(OTHER), Some(OTHER)), "1234567").await.unwrap();
        assert_eq!(got.as_str(), OTHER);
    }

    /// Bug this prevents: a token that may not read branches (or a proxy error on the branch
    /// lookup) refusing a short id the commit lookup resolves. The ref check only guards an
    /// ambiguity; without a commit answer its error still stands.
    #[tokio::test]
    async fn a_failed_ref_lookup_does_not_override_a_resolved_commit() {
        let refused = || Canned::json(403, r#"{"message":"forbidden"}"#);
        let fake = |commit: Canned| {
            let f =
                on(testing::transport(), "GET", "/api/v1/repos/o/r/branches/f36d1a7", refused());
            let f = on(f, "GET", "/api/v1/repos/o/r/tags/f36d1a7", refused());
            Arc::new(on(f, "GET", "/api/v1/repos/o/r/git/commits/f36d1a7", commit))
        };
        let got = resolved(fake(Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#))), "f36d1a7");
        assert_eq!(got.await.unwrap().as_str(), SHA);
        let missing = Canned::json(
            404,
            r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
        );
        let err = resolved(fake(missing), "f36d1a7").await.unwrap_err();
        assert_ne!(err.exit_code(), 0, "{err}");
        assert_ne!(err.exit_code(), 5, "the refusal, not a not-found: {err}");
    }

    /// Neither a ref nor a commit prefix: not found. A commit answer that does not start with
    /// what was typed is not a prefix match.
    #[tokio::test]
    async fn a_hex_value_that_is_neither_is_not_found() {
        assert_eq!(resolved(server("beef", None, None), "beef").await.unwrap_err().exit_code(), 5);
        assert_eq!(
            resolved(server("1234", None, Some(SHA)), "1234").await.unwrap_err().exit_code(),
            5
        );
    }

    /// Bug this prevents: `HEAD~1` outside a checkout sent to the server, which reads `HEAD` as
    /// its default branch. Refused before any request.
    #[tokio::test]
    async fn checkout_syntax_outside_a_checkout_is_refused_unsent() {
        let fake = Arc::new(testing::transport());
        for typed in ["HEAD", "HEAD~1", "main^"] {
            let err =
                revision(None, &testing::api(fake.clone()), &RepoSlug::new("o", "r"), &rev(typed))
                    .await
                    .unwrap_err();
            assert_eq!(err.exit_code(), 2, "{typed}: {err}");
        }
        assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
    }

    /// A revision nothing has is "commit X not found" (exit 5), not a bare 404.
    #[tokio::test]
    async fn an_unknown_revision_is_not_found() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/git/commits/nope",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        ));
        let err = revision(None, &testing::api(fake), &RepoSlug::new("o", "r"), &rev("nope"))
            .await
            .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
    }
}
