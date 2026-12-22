//! `gea pr update-branch` — bring a pull request's head up to date with its base, on the server.
//!
//! `POST /repos/{owner}/{repo}/pulls/{index}/update` merges the base branch into the head branch
//! (`style=merge`, the default) or rebases the head onto it (`style=rebase`), as the web UI's
//! "Update branch" button does. Nothing local changes: when the head branch is the one checked
//! out, a note says how to bring it level.
//!
//! Refused before the request:
//!
//! * an **AGit** pull request, whose head is `refs/pull/N/head` with no branch for the server to
//!   update; the user rebases locally and pushes the topic again;
//! * a **merged or closed** pull request, which has nothing left to update.

use clap::Args as ClapArgs;
use gitea_core::context::remote_url::RemoteTarget;
use gitea_core::types::RepoSlug;
use gitea_core::{Error, ErrorKind, Result};

use super::common;
use crate::args::{PrSelector, PrState};
use crate::cmd::support::{self, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Bring a pull request's head branch up to date with its base, on the server.

By default the base is merged into the head. --rebase rebases the head onto the base
instead, which rewrites the head branch. Your checkout is not touched; when the head
branch is checked out, gea says how to bring it level.

  gea pr update-branch
  gea pr update-branch 42 --rebase")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Rebase the head onto the base instead of merging the base in
    #[arg(long)]
    pub rebase: bool,
}

/// How the server brings the head up to date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStyle {
    /// Merge the base branch into the head.
    Merge,
    /// Rebase the head onto the base branch.
    Rebase,
}

impl UpdateStyle {
    /// The `style` query value.
    pub fn as_query(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
        }
    }

    /// What brings a local copy of the head level afterwards.
    fn pull(self) -> &'static str {
        match self {
            Self::Merge => "git pull --ff-only",
            Self::Rebase => "git pull --rebase",
        }
    }
}

impl Args {
    fn style(&self) -> UpdateStyle {
        if self.rebase { UpdateStyle::Rebase } else { UpdateStyle::Merge }
    }
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let pr = &found.pr;
    let n = pr.number;
    if common::is_agit(pr) {
        return Err(usage(format!(
            "#{n} is an AGit pull request, and has no head branch the server can update"
        ))
        .with_hint(format!(
            "rebase locally and push with `{}`",
            found
                .command(rt.host(), "pr create --agit")
                .flag_value("-B", pr.base.as_ref().map(|b| b.r#ref.as_str()).unwrap_or_default())
                .flag("--topic TOPIC --force-push")
        )));
    }
    let state = PrState::from(pr);
    if matches!(state, PrState::Merged | PrState::Closed) {
        let state = state.as_str();
        return Err(Error::new(ErrorKind::StateConflict {
            resource: Some(format!("pull request #{n}")),
            state: Some(state.to_owned()),
            server_message: format!("#{n} is {state}; only an open pull request can be updated"),
        }));
    }

    let style = args.style();
    let query =
        gitea_client::query::RepoUpdatePullRequestQuery::default().with_style(style.as_query());
    api.repo()
        .update_pull_request(&found.slug.owner, &found.slug.name, found.index(), &query)
        .await?;

    let base = pr.base.as_ref().map(|b| b.r#ref.as_str()).unwrap_or_default();
    support::note(rt.term(), &format!("Updated #{n} with {base} ({})", style.as_query()));
    if checkout_is_the_head(rt.git(), rt.remote_target(), &found) {
        support::note(rt.term(), &format!("your checkout is behind; run `{}`", style.pull()));
    }
    Ok(())
}

/// Whether the branch checked out here is the pull request's head, in a checkout with a remote
/// for the head's repository: its namesake when the head is in the base repository, or a branch
/// tracking the head branch on that remote (a fork's head checked out under another name). A
/// local `patch-1` of your own is not a fork's `patch-1`, a `main` tracking `origin/main` is
/// not a fork's `main`, and a clone of another repository is not this pull request's at all.
fn checkout_is_the_head(
    git: &dyn gitea_core::context::git::GitCtx,
    host: RemoteTarget<'_>,
    found: &common::Found,
) -> bool {
    let Some(head) = found.pr.head.as_ref() else { return false };
    let Some(current) = git.current_branch().ok().flatten() else { return false };
    let Some(head_repo) = head.repo.as_ref().and_then(|r| r.full_name.parse::<RepoSlug>().ok())
    else {
        return false;
    };
    let Ok(Some(head_remote)) =
        crate::cmd::repo::remote_in(git, host, &head_repo, crate::cmd::repo::RemoteUse::Fetch)
    else {
        return false;
    };
    if common::head_in_repo(&found.slug, &found.pr) && current == head.r#ref {
        return true;
    }
    git.local_branches().unwrap_or_default().iter().any(|b| {
        b.name == current
            && b.remote.as_deref() == Some(head_remote.as_str())
            && b.upstream.as_deref() == Some(head.r#ref.as_str())
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const UPDATE: &str = "/api/v1/repos/o/r/pulls/7/update";

    fn forge(pr: &str) -> Arc<FakeTransport> {
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls/7", Canned::json(200, pr));
        Arc::new(t::on(fake, "POST", UPDATE, t::empty()))
    }

    const OPEN: &str = r#"{"number":7,"state":"open","head":{"ref":"feature","label":"feature"},"base":{"ref":"main"}}"#;

    #[test]
    fn merge_is_the_default_and_rebase_sends_style_rebase() {
        for (extra, style) in [(None, "merge"), (Some("--rebase"), "rebase")] {
            let fake = forge(OPEN);
            let mut argv = vec!["pr", "update-branch", "7", "-R", "o/r"];
            argv.extend(extra);
            t::run_argv(&argv, fake.clone(), t::checkout).unwrap();
            let calls = t::calls(&fake, "POST", UPDATE);
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].query_param("style"), Some(style));
        }
    }

    #[test]
    fn agit_is_refused_with_a_hint_and_nothing_sent() {
        let agit = r#"{"number":7,"state":"open","head":{"ref":"refs/pull/7/head","label":""},"base":{"ref":"main"}}"#;
        let fake = forge(agit);
        let err =
            t::run_argv(&["pr", "update-branch", "7", "-R", "o/r"], fake.clone(), t::checkout)
                .expect_err("AGit has no head branch");
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("AGit"), "{err}");
        let said = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(said.contains("--topic TOPIC --force-push"), "{said}");
        t::assert_pasteable(&said);
        assert!(t::calls(&fake, "POST", UPDATE).is_empty());
    }

    #[test]
    fn closed_pr_is_refused() {
        for pr in [
            r#"{"number":7,"state":"closed","merged":true,"head":{"ref":"f","label":"f"}}"#,
            r#"{"number":7,"state":"closed","head":{"ref":"f","label":"f"}}"#,
        ] {
            let fake = forge(pr);
            let err =
                t::run_argv(&["pr", "update-branch", "7", "-R", "o/r"], fake.clone(), t::checkout)
                    .expect_err("nothing to update");
            assert!(
                matches!(err.kind(), gitea_core::ErrorKind::StateConflict { .. }),
                "{:?}",
                err.kind()
            );
            assert!(t::calls(&fake, "POST", UPDATE).is_empty());
        }
    }

    /// "Your checkout is behind" only for the head itself: its namesake in this repository, or
    /// a branch tracking the head; a same-named branch of a fork's pull request is not it.
    #[test]
    fn behind_is_said_only_for_the_head_branch() {
        use gitea_core::context::git::FakeGit;
        use gitea_core::types::RepoSlug;
        use gitea_model::{PrBranchInfo, PullRequest, Repository};

        let found = |head_repo: &str| super::common::Found {
            slug: RepoSlug::new("o", "r"),
            pr: PullRequest {
                head: Some(PrBranchInfo {
                    r#ref: "patch-1".to_owned(),
                    repo: Some(Repository {
                        full_name: head_repo.to_owned(),
                        ..Repository::default()
                    }),
                    ..PrBranchInfo::default()
                }),
                ..PullRequest::default()
            },
        };
        let host = gitea_core::config::HostKey::parse("git.example.com").unwrap();
        let is_head = |git: &FakeGit, head_repo: &str| {
            super::checkout_is_the_head(
                git,
                super::RemoteTarget { key: &host, ssh_host: None },
                &found(head_repo),
            )
        };
        let remotes = || {
            FakeGit::repo()
                .with_remote("origin", "https://git.example.com/o/r.git")
                .with_remote("alice", "https://git.example.com/alice/r.git")
        };
        let on_patch = remotes().with_branch("patch-1");
        assert!(is_head(&on_patch, "o/r"));
        assert!(!is_head(&on_patch, "alice/r"), "a fork's namesake");
        let tracking =
            remotes().with_branch("review").with_tracking_branch("review", "1", "alice", "patch-1");
        assert!(is_head(&tracking, "alice/r"));
        // Tracking `origin/patch-1` is tracking this repository's branch, not alice's.
        let ours = remotes()
            .with_branch("review")
            .with_tracking_branch("review", "1", "origin", "patch-1");
        assert!(!is_head(&ours, "alice/r"), "the same branch name on another remote");
        // A clone of another repository, on a branch of the same name, is not the head.
        let elsewhere = FakeGit::repo()
            .with_remote("origin", "https://git.example.com/my/app.git")
            .with_branch("patch-1");
        assert!(!is_head(&elsewhere, "o/r"));
    }
}
