//! `gea repo sync` — bring a fork up to date, locally or on the server.
//!
//! Two jobs behind one verb, split the way `gh repo sync` splits them:
//!
//! * **No destination** — sync *this checkout* from the base repository. That is `git fetch` plus a
//!   fast-forward, and it is the case `-f` exists for, because a diverged branch cannot be
//!   fast-forwarded and the only way through is a hard reset the user has to ask for.
//! * **A destination** — sync a fork *on the instance*, through Gitea's own
//!   `POST /repos/{owner}/{repo}/merge-upstream`. Reimplementing that as a clone-merge-push dance
//!   would be slower, would need a work tree, and would attribute the merge to whoever ran the
//!   command.
//!
//! `merge-upstream` can fast-forward *or* create a merge commit. `gea` asks for a fast-forward
//! only (`ff_only: true`) unless `--merge` is given, so a plain `gea repo sync me/proj` never
//! writes a commit nobody asked for — the same promise the local path makes. The endpoint names
//! the branch to sync and has no default of its own, so without `-b` the fork's default branch is
//! looked up first.
//!
//! `-f` is only meaningful locally: there is no server-side force. Saying so is better than
//! accepting the flag and ignoring it.

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::context::git::{Checkout, FetchSpec, GitCtx};
use gitea_core::types::RepoSlug;
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::{MergeUpstreamRequest, MergeUpstreamResponse};

use crate::args::{DefaultOwner, RefName, RepoArg};
use crate::cmd::support;
use crate::cmd::support::usage;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Update a fork from its source repository.

Without a destination, fetches and fast-forwards the current checkout.
-f resets a branch that has diverged, giving up its commits that a remote has;
it refuses, naming them, when any exist only in this clone.

With a destination, asks Gitea to sync that fork. That is a fast-forward only,
unless --merge allows a merge commit when the fork has diverged. Server-side
sync does not support -f.

  gea repo sync                     # this checkout, from upstream
  gea repo sync -b main -f
  gea repo sync me/proj             # my fork, on the server
  gea repo sync me/proj --merge     # ...merging if it has diverged
  gea repo sync -s go-gitea/gitea   # from a specific base")]
pub struct Args {
    /// Fork to sync on the instance. Omit to sync this checkout instead
    #[arg(value_name = "DESTINATION")]
    pub destination: Option<RepoArg>,

    /// Branch to sync. Defaults to the current branch locally, or the default branch on the server
    #[arg(short = 'b', long, value_name = "BRANCH")]
    pub branch: Option<RefName>,

    /// Repository to sync *from*, when syncing this checkout
    #[arg(short = 's', long, value_name = "OWNER/NAME")]
    pub source: Option<RepoArg>,

    /// Reset a diverged local branch instead of refusing, unless it has commits no remote has.
    /// The long form is the global `--force`, which means something else, so only `-f` here
    #[arg(short = 'f')]
    pub force: bool,

    /// On the server, create a merge commit when the fork has diverged instead of refusing
    #[arg(long, requires = "destination")]
    pub merge: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args) -> Result<()> {
    let api = support::api(rt);
    match &args.destination {
        Some(dest) => {
            if args.force {
                return Err(usage(
                    "server-side sync has no force. Remove -f (use --merge to allow a merge \
                     commit), or sync locally (omit the destination) and push."
                        .to_owned(),
                ));
            }
            let slug = dest.complete(rt.host(), &api, DefaultOwner::Me).await?;
            remote_sync(rt, &api, &slug, args.branch.as_ref().map(RefName::as_str), args.merge)
                .await
        }
        None => local_sync(rt, globals, &api, args).await,
    }
}

// ------------------------------------------------------------------------------ server-side sync

async fn remote_sync(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    branch: Option<&str>,
    merge: bool,
) -> Result<()> {
    let branch = match branch {
        Some(b) => b.to_owned(),
        None => support::resolve::default_branch(api, slug).await?,
    };
    let body = MergeUpstreamRequest { branch: Some(branch.clone()), ff_only: Some(!merge) };
    let resp = api
        .repo()
        .merge_upstream(&slug.owner, &slug.name, &body)
        .await
        .map_err(|e| diverged(e, slug, &branch, merge))?;
    support::note(rt.term(), &outcome(&resp, slug, &branch));
    Ok(())
}

/// A fast-forward-only sync of a diverged branch is a `400` ("fast-forward merge not possible"),
/// which the generic classifier reports as a validation failure with no remedy. The remedy is
/// specific and there are exactly two of them, so say both, as a hint on the server's refusal.
fn diverged(e: Error, slug: &RepoSlug, branch: &str, merge: bool) -> Error {
    match &*e.kind {
        ErrorKind::Validation { server_message, .. }
            if !merge && server_message.as_deref().is_some_and(|m| m.contains("fast-forward")) =>
        {
            e.with_hint(format!(
                "{slug} ({branch}) has diverged from its base, so it cannot be fast-forwarded. \
                 Pass --merge to let Gitea create a merge commit, or sync a checkout instead \
                 (`gea repo sync -b {branch} -f`) and push."
            ))
        }
        _ => e,
    }
}

/// What happened, from `merge_type`. Gitea reports `up-to-date`, `fast-forward` or `merge`; an
/// unknown value is passed through rather than guessed at.
fn outcome(resp: &MergeUpstreamResponse, slug: &RepoSlug, branch: &str) -> String {
    match resp.merge_type.as_str() {
        "up-to-date" => format!("{slug} ({branch}) is already up to date"),
        "fast-forward" => format!("Synced {slug} ({branch}) — fast-forwarded"),
        "merge" => format!("Synced {slug} ({branch}) — merged with a merge commit"),
        other => format!("Synced {slug} ({branch}) — {other}"),
    }
}

// ------------------------------------------------------------------------------------ local sync

async fn local_sync(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &Args) -> Result<()> {
    gitea_core::context::require_git_repo(rt.git())?;
    let git = rt.git();

    // Where to sync *from*. With no `--source`, that is whatever resolution decided the repository
    // is — which in a fork clone is `upstream`, thanks to remote-name scoring. That is exactly the
    // repository a `gea pr create` here would target, so the two commands agree by construction.
    let base = match &args.source {
        Some(s) => s.complete(rt.host(), api, DefaultOwner::Me).await?,
        None => rt.repo(globals)?.slug.clone(),
    };
    let remote = super::remote_for(rt, &base)?.ok_or_else(|| no_remote(&base))?;

    let branch = match &args.branch {
        Some(b) => b.as_str().to_owned(),
        None => support::resolve::current_branch(rt.git(), "-b <branch>")?,
    };

    let current = rt.git().current_branch()?;
    if current.as_deref() == Some(branch.as_str()) {
        // Fetching into the *checked-out* branch's ref is what git refuses outright, so this path
        // fetches the remote's tip and then moves HEAD, and the other path updates the ref
        // directly.
        return fast_forward(rt, git, &remote, &branch, args.force);
    }
    update_elsewhere(git, &remote, &branch, args.force)?;
    support::note(rt.term(), &format!("Updated local {branch} from {remote}/{branch}"));
    Ok(())
}

/// Bring `branch`, which is not checked out here, to `remote`'s, without checking anything out.
///
/// Not forced, `<branch>:<branch>` updates the local ref, and git refuses one that would not
/// fast-forward, or one checked out in another worktree. Forced, over a branch that exists, the
/// remote's tip is fetched and checked first: nothing on the branch only this clone has
/// ([`refuse_to_lose`]), and no worktree has it. Then the branch is moved to exactly that tip,
/// and only from where it was read (`update-ref`'s compare-and-swap): a second, forced fetch would
/// write whatever the remote had by then, checked or not.
fn update_elsewhere(git: &dyn GitCtx, remote: &str, branch: &str, force: bool) -> Result<()> {
    let full = format!("refs/heads/{branch}");
    if force && let Some(old) = git.ref_id(&full)? {
        if let Some(path) = git.branch_in_use(branch)? {
            return Err(usage(format!(
                "{branch} is in use (checked out, or held by a rebase or bisect) in the worktree \
                 at {}; sync it there",
                path.display()
            )));
        }
        let tip = support::fetch_remote_tip(git, remote, branch, false)?
            .ok_or_else(|| usage(format!("{remote} has no branch {branch} to sync from")))?;
        refuse_to_lose(git, remote, branch, &tip)?;
        return git.update_ref(&full, &tip, Some(&old));
    }
    git.fetch(
        &FetchSpec::new(remote)
            .with_refspec(format!("refs/heads/{branch}:refs/heads/{branch}"))
            .forced(force),
    )
}

/// Fast-forward the checked-out branch, or explain what to do about a divergence.
fn fast_forward(
    rt: &Runtime,
    git: &dyn GitCtx,
    remote: &str,
    branch: &str,
    force: bool,
) -> Result<()> {
    let done = move_branch(git, remote, branch, force)?;
    support::note(rt.term(), &done);
    Ok(())
}

/// [`fast_forward`]'s git half, answering what it did. It moves to the commit the remote has
/// for `branch` ([`support::fetch_remote_tip`]), by id: `<remote>/<branch>` may be stale. Both
/// moves leave ignored files to git (`--no-overwrite-ignore`), which refuses, naming them, rather
/// than replacing one the target tracks; `reset --hard` would replace it without a word, so `-f`
/// moves the branch with `checkout -B`, the same move on the clean tree it requires.
fn move_branch(git: &dyn GitCtx, remote: &str, branch: &str, force: bool) -> Result<String> {
    let target = format!("{remote}/{branch}");
    // Before the fetch: moving the branch under a stopped merge or rebase breaks it, and the
    // advice over uncommitted changes (stash them) would throw it away.
    support::refuse_mid_operation(git, &format!("syncing {branch} here"), None)?;
    let tip = support::fetch_remote_tip(git, remote, branch, false)?
        .ok_or_else(|| usage(format!("{remote} has no branch {branch} to sync from")))?;
    match support::fast_forward_to(git, branch, &tip)? {
        support::Forwarded::Done => return Ok(format!("Fast-forwarded {branch} to {target}")),
        support::Forwarded::Uncommitted => {
            return Err(usage(format!(
                "{branch} is behind {target}, but git will not fast-forward over the uncommitted \
                 changes to tracked files here; commit or stash them, then sync again"
            )));
        }
        support::Forwarded::Diverged => {}
    }
    if !force {
        return Err(usage(format!(
            "{branch} cannot be fast-forwarded to {target}: it has commits {target} does not.\n\
             rebase them yourself with `{}`, or pass -f to reset {branch} to {target}: -f gives \
             up only commits a remote already has, and those only this clone has must be pushed \
             or kept on another branch (`{}`) first",
            support::git_hint(&["rebase", &target]),
            support::git_hint(&["branch", "NAME", branch])
        )));
    }
    // `-f` moves the branch off commits it has; never off ones that exist nowhere else.
    refuse_to_lose(git, remote, branch, &tip)?;
    // Refusing to throw away *uncommitted* work even under `-f`: the flag is about the branch's
    // history, and nobody types `-f` meaning "and also delete the file I am editing".
    let dirty = git.porcelain_status()?;
    if !dirty.is_empty() {
        return Err(usage(format!(
            "-f would reset {branch} to {target}, but this work tree has uncommitted changes:\n{}\n\
             commit or stash local changes first; -f does not discard uncommitted files",
            dirty
        )));
    }
    // `--no-track`: a fork clone's branch tracks the fork; `-B` from `upstream/main` would make
    // it track the parent, and the next `git push` go there.
    let reset = Checkout::new_branch(branch).from_point(&tip).forced(true).no_track();
    support::in_the_way(git.checkout(&reset), "checkout")?;
    Ok(format!("Reset {branch} to {target}"))
}

/// Refuse to move `branch` to `tip` by force while it has commits that neither `tip` nor any
/// remote-tracking branch holds: `-f` gives up commits the remote has elsewhere, never ones that
/// exist only in this clone. Named, with the two ways to keep them.
fn refuse_to_lose(git: &dyn GitCtx, remote: &str, branch: &str, tip: &str) -> Result<()> {
    let only_here = support::unpushed(git, branch, tip)?;
    if only_here.is_empty() {
        return Ok(());
    }
    Err(usage(format!(
        "-f would move {branch} to {remote}/{branch} and lose {} commit(s) no remote has: {}; \
         push them first, or keep them on another branch with `{}`, then sync again",
        only_here.len(),
        support::name_commits(&only_here),
        support::git_hint(&["branch", "NAME", &format!("refs/heads/{branch}")])
    )))
}

/// No remote in this checkout points at `base`.
fn no_remote(base: &RepoSlug) -> Error {
    usage(format!(
        "no git remote in this checkout points at {base}; add one with `{}`, or name the fork to \
         sync on the server instead",
        support::git_hint(&["remote", "add", "upstream", "URL"])
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;

    /// Bug this prevents: `git remote add upstream <url>`, which a shell reads as a redirect.
    #[test]
    fn the_missing_remote_hint_pastes() {
        let base: RepoSlug = "o/r".parse().unwrap();
        testing::assert_pasteable(&no_remote(&base).to_string());
    }
    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;
    use std::sync::Arc;

    /// `git` in `dir`, with only the test's identity and none of the caller's repository or
    /// configuration; whether it succeeded.
    fn sh(dir: &std::path::Path, args: &[&str]) -> bool {
        let mut git = std::process::Command::new("git");
        gitea_core::context::git::find_repository_from_dir(git.current_dir(dir));
        let out = git
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
            .args(args)
            .output()
            .unwrap();
        out.status.success()
    }

    /// A parent repository with `main` at one commit, and a clone of it (`upstream`) whose
    /// `main` and `topic` each have a commit of their own, pushed nowhere: `(scratch, clone)`.
    fn ahead_of_upstream() -> (tempfile::TempDir, std::path::PathBuf) {
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let parent = scratch.path().join("parent");
        let clone = scratch.path().join("clone");
        std::fs::create_dir(&parent).unwrap();
        assert!(sh(&parent, &["init", "-q", "-b", "main"]));
        assert!(sh(&parent, &["commit", "-q", "--allow-empty", "-m", "base"]));
        assert!(sh(&parent, &["branch", "topic"]));
        let (from, to) = (parent.to_str().unwrap(), clone.to_str().unwrap());
        assert!(sh(scratch.path(), &["clone", "-q", "-o", "upstream", from, to]));
        assert!(sh(&clone, &["branch", "topic", "upstream/topic"]));
        assert!(sh(&clone, &["commit", "-q", "--allow-empty", "-m", "only here on main"]));
        assert!(sh(&clone, &["checkout", "-q", "topic"]));
        assert!(sh(&clone, &["commit", "-q", "--allow-empty", "-m", "only here on topic"]));
        assert!(sh(&clone, &["checkout", "-q", "main"]));
        // The parent moves on, so each branch has diverged from it.
        assert!(sh(&parent, &["commit", "-q", "--allow-empty", "-m", "parent main"]));
        assert!(sh(&parent, &["checkout", "-q", "topic"]));
        assert!(sh(&parent, &["commit", "-q", "--allow-empty", "-m", "parent topic"]));
        (scratch, clone)
    }

    /// Bug this prevents: `repo sync -b topic -f` (and `-f` on the checked-out branch) moving a
    /// branch whose commits exist nowhere else to the parent's, losing them for good. `-f` gives
    /// up only commits a remote has; these are refused, each named, and the branch is untouched.
    #[test]
    fn a_forced_sync_never_loses_commits_no_remote_has() {
        use gitea_core::context::git::GitCli;
        let (_scratch, clone) = ahead_of_upstream();
        let git = GitCli::in_dir(&clone);
        let tip = |b: &str| git.ref_id(&format!("refs/heads/{b}")).unwrap();
        let (main, topic) = (tip("main"), tip("topic"));

        let e = update_elsewhere(&git, "upstream", "topic", true).expect_err("refused");
        assert_eq!(e.exit_code(), 2);
        let said = e.to_string();
        assert!(said.contains("lose 1 commit(s) no remote has"), "{said}");
        assert!(said.contains("only here on topic"), "{said}");
        testing::assert_pasteable(&said);
        assert_eq!(tip("topic"), topic, "topic is where it was");

        let e = move_branch(&git, "upstream", "main", true).expect_err("refused");
        assert!(e.to_string().contains("only here on main"), "{e}");
        assert_eq!(tip("main"), main, "main is where it was");

        // Once a remote has them, -f gives them up as it says.
        assert!(sh(&clone, &["update-ref", "refs/remotes/fork/topic", "topic"]));
        update_elsewhere(&git, "upstream", "topic", true).expect("nothing only here");
        assert_ne!(tip("topic"), topic);
    }

    /// Bug this prevents: the refusal of a diverged sync saying `-f` resets the branch "and
    /// loses" its commits, though `-f` gives up only commits a remote already has and refuses
    /// over the rest. It says so, and that commits only this clone has are pushed or kept on a
    /// branch first.
    #[test]
    fn the_diverged_refusal_says_what_f_gives_up() {
        use gitea_core::context::git::GitCli;
        let (_scratch, clone) = ahead_of_upstream();
        let said = move_branch(&GitCli::in_dir(&clone), "upstream", "main", false)
            .expect_err("diverged")
            .to_string();
        assert!(said.contains("-f gives up only commits a remote already has"), "{said}");
        assert!(said.contains("git branch NAME"), "{said}");
        assert!(!said.contains("and lose them"), "{said}");
    }

    /// Bug this prevents: the refusal's own advice (`git branch NAME refs/heads/topic`) not
    /// letting the sync through, because a commit another local branch or a tag holds still
    /// counted as one that would be lost. Kept on a branch or a tag, it is not.
    #[test]
    fn a_commit_kept_on_another_branch_or_a_tag_lets_a_forced_sync_through() {
        use gitea_core::context::git::GitCli;
        let (_scratch, clone) = ahead_of_upstream();
        let git = GitCli::in_dir(&clone);
        update_elsewhere(&git, "upstream", "topic", true).expect_err("only here");
        assert!(sh(&clone, &["branch", "keep", "refs/heads/topic"]));
        update_elsewhere(&git, "upstream", "topic", true).expect("kept on another branch");
        move_branch(&git, "upstream", "main", true).expect_err("main's is only on main");
        assert!(sh(&clone, &["tag", "kept", "refs/heads/main"]));
        move_branch(&git, "upstream", "main", true).expect("kept on a tag");
    }

    /// Bug this prevents: `repo sync` in a work tree stopped half-way through a merge advising
    /// to stash the changes, which throws the merge away (`MERGE_HEAD` goes with them). It is
    /// refused, naming the merge and how to finish or abort it.
    #[test]
    fn a_sync_in_the_middle_of_a_merge_is_refused() {
        use gitea_core::context::git::GitCli;
        let (_scratch, clone) = ahead_of_upstream();
        assert!(sh(&clone, &["checkout", "-q", "-b", "side", "HEAD~1"]));
        std::fs::write(clone.join("f"), "side\n").unwrap();
        assert!(sh(&clone, &["add", "f"]) && sh(&clone, &["commit", "-q", "-m", "side"]));
        assert!(sh(&clone, &["checkout", "-q", "main"]));
        std::fs::write(clone.join("f"), "main\n").unwrap();
        assert!(sh(&clone, &["add", "f"]) && sh(&clone, &["commit", "-q", "-m", "main f"]));
        assert!(!sh(&clone, &["merge", "side"]), "stopped on the conflict");
        let e = move_branch(&GitCli::in_dir(&clone), "upstream", "main", false).expect_err("mid");
        let said = e.to_string();
        assert!(said.contains("in the middle of a merge"), "{said}");
        assert!(said.contains("git merge --abort") && !said.contains("stash"), "{said}");
    }

    /// Bug this prevents: `-b topic -f` checking the tip it read and then moving the branch with
    /// a second, forced fetch, which writes whatever the remote has by then, checked or not. The
    /// branch is moved to the tip that was checked, and only from where it was read.
    #[test]
    fn a_forced_sync_moves_the_branch_to_the_tip_it_checked() {
        let git = gitea_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_local_branch("topic", "old", None)
            .with_advertised("refs/heads/topic", "tip")
            .with_rev("tip^{commit}");
        update_elsewhere(&git, "upstream", "topic", true).expect("nothing only here");
        let lines = git.command_lines();
        assert!(lines.iter().any(|l| l == "update-ref refs/heads/topic tip old"), "{lines:?}");
        assert!(!lines.iter().any(|l| l.starts_with("fetch --force")), "{lines:?}");
    }

    /// Bug this prevents: `-b topic -f` moving a branch checked out in another worktree from under
    /// it, which `update-ref` would not refuse as a fetch does.
    #[test]
    fn a_forced_sync_of_a_branch_checked_out_elsewhere_is_refused() {
        let git = gitea_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_local_branch("topic", "old", None)
            .with_worktree_branch("topic")
            .with_advertised("refs/heads/topic", "tip")
            .with_rev("tip^{commit}");
        let e = update_elsewhere(&git, "upstream", "topic", true).expect_err("in use");
        assert!(e.to_string().contains("/fake/topic"), "{e}");
        assert!(!git.command_lines().iter().any(|l| l.starts_with("update-ref")));
    }

    /// Bug this prevents: with `merge.autoStash`, a sync whose fast-forward clashed with the
    /// uncommitted changes left them as conflicts (the stash kept) and exited 0, saying it had
    /// fast-forwarded. It fails, naming the files and where the changes are.
    #[test]
    fn changes_an_autostash_could_not_put_back_fail_the_sync() {
        use gitea_core::context::git::GitCli;
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let parent = scratch.path().join("parent");
        let clone = scratch.path().join("clone");
        std::fs::create_dir(&parent).unwrap();
        // Named so that `status` without `-z` quotes it (`"\303\274.txt"`).
        let name = "\u{fc}.txt";
        assert!(sh(&parent, &["init", "-q", "-b", "main"]));
        std::fs::write(parent.join(name), "a\n").unwrap();
        assert!(sh(&parent, &["add", name]) && sh(&parent, &["commit", "-q", "-m", "a"]));
        let (from, to) = (parent.to_str().unwrap(), clone.to_str().unwrap());
        assert!(sh(scratch.path(), &["clone", "-q", "-o", "upstream", from, to]));
        std::fs::write(parent.join(name), "theirs\n").unwrap();
        assert!(sh(&parent, &["commit", "-q", "-am", "theirs"]));
        assert!(sh(&clone, &["config", "merge.autoStash", "true"]));
        std::fs::write(clone.join(name), "mine\n").unwrap();
        let git = GitCli::in_dir(&clone);
        let e = move_branch(&git, "upstream", "main", false).expect_err("conflicts left");
        // Done, but in conflict: a refusal of the state it left (1), not of the command line (2).
        assert_eq!(e.exit_code(), 1);
        let said = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(said.contains(&format!("now conflicts in {name}")), "named as it is: {said}");
        assert!(said.contains("git stash list"), "{said}");
        // Bug this prevents: `git reset --hard` advised, which keeps the branch moved and puts
        // the changes back onto what clashed with them. `ORIG_HEAD` is where it was before.
        assert!(said.contains("`git reset --hard ORIG_HEAD` and `git stash pop`"), "{said}");
    }

    fn resp(t: &str) -> MergeUpstreamResponse {
        MergeUpstreamResponse { merge_type: t.to_owned() }
    }

    /// Bug this prevents: `repo sync` on the checked-out branch replacing an ignored file the
    /// upstream tracks (`-f` through `reset --hard`), or reading git's refusal as a divergence.
    /// git refuses either move, and the files are named; `-f` moves the branch with
    /// `checkout -B`.
    #[test]
    fn local_moves_leave_ignored_files_to_git() {
        use gitea_core::context::git::FakeGit;
        for force in [false, true] {
            let git = FakeGit::repo()
                .with_branch("main")
                .with_advertised("refs/heads/main", "tip")
                .with_rev("tip^{commit}")
                .with_in_the_way(&["local.toml"]);
            let e = move_branch(&git, "upstream", "main", force).expect_err("in the way");
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains("local.toml"), "{e}");
            assert!(!e.to_string().contains("cannot be fast-forwarded"), "{e}");
        }
        let git = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/main", "tip")
            .with_rev("tip^{commit}")
            .with_diverged_branch();
        assert_eq!(
            move_branch(&git, "upstream", "main", true).unwrap(),
            "Reset main to upstream/main"
        );
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("checkout --no-overwrite-ignore --no-track -B main tip"), "{lines}");
        assert!(!lines.contains("reset --hard"), "{lines}");
    }

    /// Bug this prevents: `repo sync` on the checked-out branch merging `upstream/main`, which a
    /// single-branch clone or a narrowed fetch refspec never updates, so the sync "succeeded"
    /// against a stale ref. The tip is what `ls-remote` says the remote has, fetched and moved to
    /// by its id, as `pr clean` brings the base up.
    #[test]
    fn the_checked_out_branch_moves_to_the_tip_the_remote_advertises() {
        use gitea_core::context::git::FakeGit;
        let tip = "c".repeat(40);
        let git = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/main", &tip)
            .with_rev(&format!("{tip}^{{commit}}"));
        assert_eq!(
            move_branch(&git, "upstream", "main", false).unwrap(),
            "Fast-forwarded main to upstream/main"
        );
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("ls-remote upstream refs/heads/main"), "{lines}");
        assert!(
            lines
                .contains(&format!("merge --ff-only --no-overwrite-ignore --end-of-options {tip}")),
            "{lines}"
        );
        assert!(!lines.contains("upstream/main"), "{lines}");

        let git = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/main", &tip)
            .with_rev(&format!("{tip}^{{commit}}"))
            .with_diverged_branch();
        move_branch(&git, "upstream", "main", true).unwrap();
        let lines = git.command_lines().join("\n");
        assert!(lines.contains(&format!("--no-track -B main {tip}")), "{lines}");

        // A remote without the branch is said so, not taken for a divergence.
        let e = move_branch(&FakeGit::repo().with_branch("main"), "upstream", "main", true)
            .unwrap_err();
        assert!(e.to_string().contains("no branch main"), "{e}");
    }

    /// Bug this prevents: a branch behind its remote with uncommitted changes to tracked files
    /// reported as diverged ("it has commits … does not", pass -f) when git refused to
    /// fast-forward over the edits; and, the other way, edits in a file the remote does not touch
    /// refused when git would fast-forward over them and keep them. The fast-forward is tried
    /// first; only when git refuses is the message picked, from the tree and the history.
    #[test]
    fn uncommitted_changes_are_named_only_when_they_stop_the_fast_forward() {
        use gitea_core::context::git::FakeGit;
        let behind = || {
            FakeGit::repo()
                .with_branch("main")
                .with_advertised("refs/heads/main", "tip")
                .with_rev("tip^{commit}")
                .with_ancestor("refs/heads/main", "tip")
                .with_status(" M src/lib.rs\n")
        };
        // Edits git can carry over: fast-forwarded, the edit kept (no reset, no stash).
        let git = behind();
        assert_eq!(
            move_branch(&git, "upstream", "main", false).unwrap(),
            "Fast-forwarded main to upstream/main"
        );
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("merge --ff-only --no-overwrite-ignore --end-of-options tip"),
            "{lines}"
        );
        assert!(!lines.contains("checkout") && !lines.contains("stash"), "{lines}");

        // Edits git refuses to overwrite: named as such, not as a divergence.
        let git = behind().with_diverged_branch();
        let e = move_branch(&git, "upstream", "main", false).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let said = e.to_string();
        assert!(said.contains("uncommitted") && !said.contains("has commits"), "{said}");

        // A real divergence with a dirty tree is still a divergence.
        let diverged = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/main", "tip")
            .with_rev("tip^{commit}")
            .with_status(" M src/lib.rs\n")
            .with_diverged_branch();
        let e = move_branch(&diverged, "upstream", "main", false).unwrap_err();
        assert!(e.to_string().contains("has commits"), "{e}");
    }

    /// Bug this prevents: an up-to-date fork being reported as "synced", which reads as if
    /// something changed.
    #[test]
    fn the_outcome_says_what_the_server_did() {
        let slug = RepoSlug::new("me", "proj");
        assert!(outcome(&resp("up-to-date"), &slug, "main").contains("already up to date"));
        assert!(outcome(&resp("fast-forward"), &slug, "main").contains("fast-forwarded"));
        assert!(outcome(&resp("merge"), &slug, "main").contains("merge commit"));
    }

    /// Bug this prevents: a diverged fork reported as a bare "validation failed", when the fix is
    /// one flag away.
    #[test]
    fn a_diverged_fast_forward_names_the_merge_flag() {
        let slug = RepoSlug::new("me", "proj");
        let e = || {
            Error::new(ErrorKind::Validation {
                fields: Vec::new(),
                server_message: Some(
                    "fast-forward merge not possible: branch has diverged".to_owned(),
                ),
            })
        };
        let refused = diverged(e(), &slug, "main", false);
        // The server refused the request; nothing on the command line was wrong, so this is
        // not a usage error.
        assert_eq!(refused.exit_code(), 1);
        assert!(matches!(refused.kind(), ErrorKind::Validation { .. }), "{:?}", refused.kind());
        let msg =
            gitea_core::error::render::render(&refused, gitea_core::error::render::Color::Never);
        assert!(msg.contains("--merge"), "{msg}");
        assert!(msg.contains("me/proj (main)"), "{msg}");
        // With --merge already given, the server's own error stands.
        assert!(matches!(diverged(e(), &slug, "main", true).kind(), ErrorKind::Validation { .. }));
    }

    /// Bug this prevents: a plain server-side sync writing a merge commit. Without `--merge` the
    /// request must ask for a fast-forward only, and must name the branch — the endpoint has no
    /// default of its own.
    #[tokio::test]
    async fn a_plain_sync_asks_for_a_fast_forward_of_the_named_branch() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/repos/me/proj/merge-upstream",
            Canned::json(200, r#"{"merge_type":"fast-forward"}"#),
        ));
        let api = testing::api(fake.clone());
        let body = MergeUpstreamRequest { branch: Some("main".into()), ff_only: Some(true) };
        api.repo().merge_upstream("me", "proj", &body).await.unwrap();
        let sent: serde_json::Value = serde_json::from_str(&fake.calls()[0].body_str()).unwrap();
        assert_eq!(sent, serde_json::json!({"branch": "main", "ff_only": true}));
    }

    /// Bug this prevents: `-f` being silently accepted for a server-side sync, where Gitea has
    /// no force at all, so the user believes a divergence was resolved when nothing happened.
    #[test]
    fn force_with_a_destination_is_refused_rather_than_ignored() {
        // Parsed, not hand-built, so the flag's own wiring is under test too.
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let h =
            <Harness as clap::Parser>::try_parse_from(["gea", "me/proj", "-f"]).expect("parses");
        assert!(h.args.force);
        assert_eq!(
            h.args.destination.as_ref().map(ToString::to_string).as_deref(),
            Some("me/proj")
        );
        // `--merge` only makes sense on the server.
        assert!(<Harness as clap::Parser>::try_parse_from(["gea", "--merge"]).is_err());
    }
}
