//! `gea pr checkout` — get the code onto your disk, wherever it came from.
//!
//! # Why `refs/pull/<n>/head` and not the head branch
//!
//! The obvious implementation is "fetch the head branch from the head repository". It is also wrong
//! for the most common case: a pull request from a **fork** lives in a repository you may have no
//! remote for, may not be able to read anonymously, and whose owner can force-push at will.
//!
//! Gitea — like Gitea and GitHub — publishes every pull request's tip inside the *base* repository
//! as `refs/pull/<index>/head`. Fetching that means one remote, one refspec, and identical handling
//! for a same-repository pull request, a fork's, and an **AGit** one, which has no head branch
//! anywhere at all and would be unreachable by any other route.
//!
//! For a same-repository pull request the local branch is additionally wired up
//! (`branch.<name>.remote` and `.merge`) so `git push` afterwards does the right thing. That is
//! deliberately *not* done for a fork's or an AGit pull request: pushing to `refs/pull/<n>/head`
//! would be rejected, and a push configuration that cannot work is worse than none.

use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use gitea_core::Result;
use gitea_core::config::HostKey;
use gitea_core::context::git::refname::{branch_name_problem, is_object_id};
use gitea_core::context::git::{Checkout, FetchSpec, GitCtx};
use gitea_core::error::render::{self, Command};
use gitea_core::types::RepoSlug;
use gitea_model::PullRequest;

use super::common;
use crate::args::{PrSelector, RefName};
use crate::cmd::support;
use crate::cmd::support::usage;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Check out a pull request locally.

Supports forks and AGit pull requests by fetching refs/pull/<number>/head from
the base repository. Use -f to force checkout; --force is a separate global option.

--detach records the commit it checked out as refs/gea/pr/<number>, so moving off it
later is not taken for leaving commits behind; the record goes when another checkout
moves off it, or with `gea pr clean <number>`.

  gea pr checkout 42
  gea pr checkout 42 -b review/42
  gea pr checkout 42 --detach
  gea pr checkout 42 --worktree ../review-42")]
pub struct Args {
    /// Pull request number, URL, or branch
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Local branch name. Defaults to the head branch of a pull request from this repository,
    /// otherwise (a fork's, an AGit one, or a head named like the base) `pr/<number>`
    #[arg(short = 'b', long, value_name = "NAME")]
    pub branch: Option<RefName>,

    /// Check out a detached HEAD instead of creating a branch
    #[arg(long, conflicts_with_all = ["branch", "worktree"])]
    pub detach: bool,

    /// Reset an existing local branch to the pull request's tip, setting aside what only it has
    /// under refs/gea/kept/. `-f` only: `--force` is global
    #[arg(short = 'f')]
    pub force: bool,

    /// Update submodules after checking out
    #[arg(long)]
    pub recurse_submodules: bool,

    /// Check out into a new git worktree at this path instead of switching branches
    #[arg(long, value_name = "PATH")]
    pub worktree: Option<String>,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args) -> Result<()> {
    gitea_core::context::require_git_repo(rt.git())?;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let remote = crate::cmd::repo::remote_for(rt, &found.slug).ok().flatten().ok_or_else(|| {
        usage(format!(
            "no git remote in this checkout points at {}, and that is where \
                 refs/pull/{}/head lives; add one with `{}`",
            found.slug,
            found.index(),
            crate::output::table::defang_line(&common::add_remote(&found.pr))
        ))
    })?;
    checkout(rt, args, &remote, &found.slug, &found.pr)
}

fn checkout(
    rt: &Runtime,
    args: &Args,
    remote: &str,
    slug: &RepoSlug,
    pr: &PullRequest,
) -> Result<()> {
    let git = rt.git();
    let index = pr.number.get();
    let pull_ref = format!("refs/pull/{index}/head");
    // What a refusal advises running again, reaching this pull request from anywhere.
    let again = retry(args, index, rt.host(), slug).to_string();
    // Every way but `--worktree` moves this work tree's HEAD.
    let (left, stood_on) = match &args.worktree {
        Some(_) => (Vec::new(), Vec::new()),
        None => {
            refuse_mid_operation(git, index)?;
            (detached_commits(git)?, detached_records_here(git))
        }
    };

    if args.detach {
        // No local ref at all: fetch the pull request's head and detach onto its commit, named by
        // id rather than through `FETCH_HEAD`, which a dry run's fetch does not write. `--detach`
        // is for reading and testing, and leaving a branch behind after it would be litter.
        let head = fetch_head_commit(git, remote, &pull_ref, pr, &again)?;
        support::in_the_way(git, git.checkout(&Checkout::Detach(head.clone())), "checkout")?;
        if let Err(e) = record_detached(git, index, &head) {
            support::warn(&format!("could not record #{index}'s head under {DETACHED}: {e}"));
        }
        support::note(rt.term(), &format!("checked out #{index} at a detached HEAD"));
        say_left_behind(git, &left);
        prune_detached(git, &stood_on, Some(index));
        return post(rt, git, args);
    }

    let branch = local_branch(args, slug, pr);
    if let Some(path) = &args.worktree {
        let placed = into_worktree(git, remote, pr, &branch, args.force, &again, path)?;
        if placed == Placed::Branch {
            track(rt.term(), git, remote, slug, pr, &branch)?;
        }
        let said = placed_note(index, path, &branch, &placed);
        support::note(rt.term(), &crate::output::table::defang_line(&said));
        return post(rt, rt.git_in(path).as_ref(), args);
    }
    refuse_checked_out_elsewhere(git, &branch, index)?;
    let before = git.ref_id(&format!("refs/heads/{branch}"))?;
    update_branch(git, remote, pr, &branch, args.force, &again)?;
    place(rt.term(), git, (remote, slug, pr), (&branch, before.as_deref()), || {
        say_left_behind(git, &left);
        prune_detached(git, &stood_on, None);
    })?;
    support::note(rt.term(), &format!("checked out #{index} as {branch}"));
    post(rt, git, args)
}

/// Refuse to move this work tree's HEAD while git has an operation stopped half-way in it: a
/// switch under a rebase, a merge, a cherry-pick, a revert or a bisect breaks it without a word.
fn refuse_mid_operation(git: &dyn GitCtx, index: i64) -> Result<()> {
    let elsewhere = format!("check out #{index} into a new worktree with `--worktree PATH`");
    support::refuse_mid_operation(git, &format!("checking out #{index} here"), Some(&elsewhere))
}

/// Where a `--detach` checkout records the head commit it fetched (`refs/gea/pr/<n>`): a commit
/// the server has, which moving off it leaves behind nothing that is lost.
const DETACHED: &str = "refs/gea/pr";

/// Record `head`, pull request `index`'s head commit a `--detach` checkout fetched, under
/// [`DETACHED`]: moving off it later is not leaving commits behind.
fn record_detached(git: &dyn GitCtx, index: i64, head: &str) -> Result<()> {
    git.run(&["update-ref", &format!("{DETACHED}/{index}"), head]).map(|_| ())
}

/// The [`DETACHED`] records this work tree's detached HEAD holds, on them or past them (a commit
/// made on top of a pull request's head), and no other worktree's HEAD does: those a checkout
/// that moves it may forget ([`prune_detached`]). None on a branch.
fn detached_records_here(git: &dyn GitCtx) -> Vec<String> {
    if !matches!(git.current_branch(), Ok(None)) {
        return Vec::new();
    }
    let on = git.stdout_of(&["for-each-ref", "--merged=HEAD", "--format=%(refname)", DETACHED]);
    let Ok(on) = on else { return Vec::new() };
    let Some(heads) = worktree_heads(git) else { return Vec::new() };
    let others: Vec<&str> = heads
        .iter()
        .filter(|(path, _)| !is_this_worktree(git, path))
        .map(|(_, h)| h.as_str())
        .collect();
    on.lines()
        .filter(|r| match git.ref_id(r) {
            Ok(Some(at)) => !others.iter().any(|head| holds(git, head, &at)),
            _ => false,
        })
        .map(str::to_owned)
        .collect()
}

/// Every worktree of this clone with a detached HEAD, the main one included, and the commit it
/// is on (`git worktree list --porcelain`). One on a branch holds its commits by the branch
/// itself, and so holds no record: it would hold every merged pull request's. `None` when git
/// cannot say.
fn worktree_heads(git: &dyn GitCtx) -> Option<Vec<(PathBuf, String)>> {
    let listed = git.stdout_of(&["worktree", "list", "--porcelain"]).ok()?;
    let mut heads = Vec::new();
    // Each worktree a block: `worktree <path>`, `HEAD <id>`, then `branch …` or `detached`.
    for block in listed.split("\n\n") {
        let mut path = None;
        let mut head = None;
        let mut detached = false;
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if let Some(h) = line.strip_prefix("HEAD ") {
                head = Some(h.to_owned());
            } else if line == "detached" {
                detached = true;
            }
        }
        if let (Some(path), Some(head), true) = (path, head, detached) {
            heads.push((path, head));
        }
    }
    Some(heads)
}

/// Whether a worktree's HEAD, `head`, holds the commit `at`: on it or past it. Only
/// `merge-base`'s exit 1 says no; when git cannot tell (a commit it lacks, exit 128), it does: a
/// record kept by mistake only keeps a commit the server has.
fn holds(git: &dyn GitCtx, head: &str, at: &str) -> bool {
    if head == at {
        return true;
    }
    let mut args = vec!["merge-base", "--is-ancestor"];
    args.extend(git.end_of_options());
    args.extend([at, head]);
    !matches!(git.try_run(&args), Ok(out) if out.code == Some(1))
}

/// Forget `stood_on`, the [`DETACHED`] records this work tree's HEAD was on before a checkout moved
/// it ([`detached_records_here`]), but `keep`'s (the pull request just checked out detached) and
/// any another worktree's HEAD is on still. Best-effort: one left over only keeps a commit the
/// server has.
fn prune_detached(git: &dyn GitCtx, stood_on: &[String], keep: Option<i64>) {
    let kept = keep.map(|n| format!("{DETACHED}/{n}"));
    for refname in stood_on.iter().filter(|r| Some(r.as_str()) != kept.as_deref()) {
        forget_unless_stood_on(git, refname);
    }
}

/// Forget pull request `index`'s [`DETACHED`] record (`pr clean`), unless a worktree's HEAD holds
/// it still.
pub(crate) fn forget_detached(git: &dyn GitCtx, index: i64) {
    forget_unless_stood_on(git, &format!("{DETACHED}/{index}"));
}

/// Delete `refname`, a [`DETACHED`] record, unless any worktree's detached HEAD holds its commit,
/// on it or past it ([`worktree_heads`]), and only from where it was read. Best-effort.
fn forget_unless_stood_on(git: &dyn GitCtx, refname: &str) {
    let Ok(Some(at)) = git.ref_id(refname) else { return };
    let Some(heads) = worktree_heads(git) else { return };
    if heads.iter().any(|(_, head)| holds(git, head, &at)) {
        return;
    }
    let _ = git.try_run(&["update-ref", "-d", refname, &at]);
}

/// On a detached HEAD, the commits it has that no branch, tag or remote-tracking branch holds,
/// newest first: what a checkout that moves HEAD would leave behind.
fn detached_commits(git: &dyn GitCtx) -> Result<Vec<(String, String)>> {
    if git.current_branch()?.is_some() {
        return Ok(Vec::new());
    }
    git.commits_only_in("HEAD", &support::HELD_ELSEWHERE)
}

/// Name the commits [`detached_commits`] found that the checkout really left behind (HEAD may
/// now be on them), and how to keep them: git's own warning about them is never shown, since
/// gea captures what git says.
///
/// Best-effort: the checkout is done by then, so a failure to look is a warning naming the
/// commits as they were before, never the command's failure.
fn say_left_behind(git: &dyn GitCtx, before: &[(String, String)]) {
    let Some((tip, _)) = before.first() else { return };
    let mut held = vec!["HEAD"];
    held.extend(support::HELD_ELSEWHERE);
    let left = match git.commits_only_in(tip, &held) {
        Ok(left) => left,
        Err(e) => {
            support::warn(&crate::output::table::defang_prose_line(&format!(
                "could not tell whether the commits on the detached HEAD this checkout left are \
                 held elsewhere ({e}); {}",
                left_behind(before).unwrap_or_default()
            )));
            return;
        }
    };
    if let Some(warning) = left_behind(&left) {
        support::warn(&crate::output::table::defang_prose_line(&warning));
    }
}

/// The warning for commits a checkout left behind on the detached HEAD it moved from, newest
/// first, naming each and the command that keeps them; `None` when there are none.
fn left_behind(left: &[(String, String)]) -> Option<String> {
    let (tip, _) = left.first()?;
    Some(format!(
        "the detached HEAD this checkout left had {} commit(s) that no branch holds: {}; keep \
         them with `{}`",
        left.len(),
        support::name_commits(left),
        support::git_hint(&["branch", "NAME", tip])
    ))
}

/// Check out `branch` ([`switch_to`]), then give it its upstream and record ([`track`]): only
/// once it is checked out, so a refused switch leaves the branch as it was configured, with
/// only its move to undo. `switched` runs as soon as the switch is done, before anything that
/// may fail after it: what the move left behind is said whatever follows.
fn place(
    term: &crate::output::Term,
    git: &dyn GitCtx,
    (remote, slug, pr): (&str, &RepoSlug, &PullRequest),
    (branch, before): (&str, Option<&str>),
    switched: impl FnOnce(),
) -> Result<()> {
    switch_to(git, branch, before)?;
    switched();
    track(term, git, remote, slug, pr, branch)
}

/// Check out `branch`, which [`update_branch`] has just moved from `before` (`None`: made new).
/// git can still refuse the switch (an untracked or ignored file in the way); the branch has
/// moved by then, so the refusal says so, and how to put it back.
fn switch_to(git: &dyn GitCtx, branch: &str, before: Option<&str>) -> Result<()> {
    support::in_the_way(git, git.checkout(&Checkout::Rev(branch.to_owned())), "checkout")
        .map_err(|e| moved_before(e, branch, before, "the switch was refused"))
}

/// `e`, a failure after [`update_branch`] moved `branch` from `before` (`None`: made new), with
/// a hint saying so and how to put it back. A dry run's withheld write is returned as it is.
fn moved_before(
    e: gitea_core::Error,
    branch: &str,
    before: Option<&str>,
    what: &str,
) -> gitea_core::Error {
    if gitea_core::dry_run::withheld(&e) {
        return e;
    }
    let restore = match before {
        Some(old) => support::git_hint(&["update-ref", &format!("refs/heads/{branch}"), old]),
        None => support::git_hint(&["branch", "-D", branch]),
    };
    e.with_hint(crate::output::table::defang_line(&format!(
        "{branch} was already moved to the pull request's head before {what}; `{restore}` puts \
         it back"
    )))
}

/// Make `branch` track the pull request's head branch, for a pull request whose head branch is in
/// the base repository (see the module docs); for another, say why `git push` is not set up.
fn track(
    term: &crate::output::Term,
    git: &dyn GitCtx,
    remote: &str,
    slug: &RepoSlug,
    pr: &PullRequest,
    branch: &str,
) -> Result<()> {
    let index = pr.number.get();
    // Found again by `pr clean`, `pr merge -d` and `pr list --local` whatever it is named and
    // tracks (`pr/N` tracking a `develop` that is the default branch).
    super::cleanup::record_checkout(git, branch, slug, pr.number)?;
    if common::head_is_base(slug, pr) {
        let head = pr.head.as_ref().map(|h| h.r#ref.clone()).unwrap_or_default();
        if !head.is_empty() {
            git.config_set_local(&format!("branch.{branch}.remote"), remote)?;
            git.config_set_local(&format!("branch.{branch}.merge"), &format!("refs/heads/{head}"))?;
        }
    } else {
        support::note(
            term,
            &format!(
                "#{index} comes from {}; `git push` is not configured, because refs/pull/{index}/head \
                 is read-only",
                origin_of(pr)
            ),
        );
    }

    Ok(())
}

/// Where [`into_worktree`] put the worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Placed {
    /// On `branch` (not detached), its ref brought to the pull request's head.
    Branch,
    /// At the pull request's head commit, detached: `branch` is in use in the worktree at this
    /// path (this one or another), checked out or held by a rebase or bisect, and moving it
    /// would move that work tree under it.
    Detached(std::path::PathBuf),
    /// Detached the same, `branch` held by a rebase or bisect stopped in the worktree this ran
    /// in.
    HeldHere,
}

/// The note for the worktree [`into_worktree`] placed at `path` for #`index`.
fn placed_note(index: impl std::fmt::Display, path: &str, branch: &str, placed: &Placed) -> String {
    match placed {
        Placed::Branch => format!("worktree for #{index} at {path}"),
        Placed::Detached(at) => format!(
            "worktree for #{index} at {path}, detached at the pull request's head, because \
             {branch} is in use in the worktree at {} (checked out, or held by a rebase or \
             bisect)",
            at.display()
        ),
        Placed::HeldHere => format!(
            "worktree for #{index} at {path}, detached at the pull request's head, because \
             {branch} is held by a rebase or bisect stopped in this worktree; finish or abort it \
             here to move {branch} itself"
        ),
    }
}

/// `--worktree`: a worktree at `path` for the pull request, leaving this checkout as it is.
///
/// Its branch's ref is brought to the head ([`update_branch`]) and the worktree made *from* it,
/// so it works for a fork and for AGit as well; `git worktree add` refuses a branch already
/// checked out elsewhere, which is why the worktree gets a detached copy of its tip. When the
/// branch is checked out in any worktree (this one included), its ref is not touched at all:
/// bringing it up would fast-forward (or with `-f`, reset) that work tree, and refuse over its
/// edits. The worktree is made at the fetched head commit instead.
fn into_worktree(
    git: &dyn GitCtx,
    remote: &str,
    pr: &PullRequest,
    branch: &str,
    force: bool,
    again: &str,
    path: &str,
) -> Result<Placed> {
    // A path already there and not an empty directory is one `git worktree add` refuses: said
    // before anything moves, rather than after the branch was brought to the head.
    let at = crate::session::checkout_path(Some(Path::new(path)));
    if let Some(at) = at.as_ref().map(crate::session::ResolvedPath::as_path)
        && (at.is_file() || std::fs::read_dir(at).is_ok_and(|mut d| d.next().is_some()))
    {
        return Err(usage(crate::output::table::defang_line(&format!(
            "{path} is already there and not an empty directory; choose another --worktree path"
        ))));
    }
    if let Some(at) = git.branch_in_use(branch)? {
        let here = held_here(git, branch, &at);
        let pull_ref = format!("refs/pull/{}/head", pr.number.get());
        let head = fetch_head_commit(git, remote, &pull_ref, pr, again)?;
        git.worktree_add(Path::new(path), &head, true)?;
        return Ok(if here { Placed::HeldHere } else { Placed::Detached(at) });
    }
    let before = git.ref_id(&format!("refs/heads/{branch}"))?;
    update_branch(git, remote, pr, branch, force, again)?;
    // On the branch itself, which no worktree has: what `track` then configures is the branch
    // the new worktree is on. Refused anyway, the branch has moved: said, with how to undo it.
    git.worktree_add(Path::new(path), branch, false)
        .map_err(|e| moved_before(e, branch, before.as_deref(), "the worktree was made"))?;
    Ok(Placed::Branch)
}

/// `gea pr checkout <n>` with the `-b`, `--detach`, `-f`, `--worktree` and
/// `--recurse-submodules` this run was typed with, and the `--host` and `-R` that reach the pull
/// request from anywhere: what a refusal worth retrying names.
fn retry(args: &Args, index: i64, host: &HostKey, slug: &RepoSlug) -> Command {
    let cmd = render::command_with(
        &format!("pr checkout {index}"),
        &[],
        Some(&host.to_string()),
        Some(slug),
    );
    let cmd = match &args.branch {
        Some(name) => cmd.flag_value("-b", name.as_str()),
        None => cmd,
    };
    let cmd = if args.detach { cmd.flag("--detach") } else { cmd };
    let cmd = if args.force { cmd.flag("-f") } else { cmd };
    let cmd = match &args.worktree {
        Some(path) => cmd.flag_value("--worktree", path),
        None => cmd,
    };
    if args.recurse_submodules { cmd.flag("--recurse-submodules") } else { cmd }
}

/// Bring the local `branch` to the pull request's head: create it, fast-forward it, or with
/// `force` reset it. A branch that has commits the pull request does not is refused without `-f`.
///
/// This is what `gt pr checkout --update` does, and gea does it on every run. The branch that is
/// checked out needs another route: `git fetch` will not write the current branch, forced or not,
/// so its head is fetched into no ref and the branch moved by `merge --ff-only` (or, with `-f`,
/// `checkout -B` onto it, only on a working tree with no changes and no untracked files). Both
/// leave an ignored file the head tracks alone (`--no-overwrite-ignore`) and refuse, naming it,
/// where `reset --hard` would replace it. A refusal that is worth retrying names `again`, the
/// command that does.
fn update_branch(
    git: &dyn GitCtx,
    remote: &str,
    pr: &PullRequest,
    branch: &str,
    force: bool,
    again: &str,
) -> Result<()> {
    let index = pr.number.get();
    let pull_ref = format!("refs/pull/{index}/head");
    // Named fully wherever git reads it as a revision: a tag of the same name would otherwise
    // answer for it.
    let full = format!("refs/heads/{branch}");
    if git.current_branch()?.as_deref() == Some(branch) {
        let head = fetch_head_commit(git, remote, &pull_ref, pr, again)?;
        if git.is_ancestor(&head, &full)? && git.is_ancestor(&full, &head)? {
            // Already the pull request's head: nothing to do, whatever the working tree holds.
            return Ok(());
        }
        // A branch that only lags the head fast-forwards, `-f` or not: `-f` is for history.
        let lags = git.is_ancestor(&full, &head)?;
        if force && !lags {
            // `-f` is about the branch's history, not the files being edited: a change or an
            // untracked file stops it. An ignored file the head tracks is git's to refuse.
            if !git.is_clean()? {
                return Err(usage(format!(
                    "{branch} is checked out and has uncommitted changes or untracked files, \
                     which -f could discard; commit or stash them (`git stash -u`) first"
                )));
            }
            // Read once: what is set aside, and the only tip the reset is done from.
            let old = git.ref_id(&full)?.ok_or_else(|| usage(format!("no branch {branch}")))?;
            // What only this branch has (an old pull request, rebased since) is kept aside.
            let kept = support::set_aside(git, branch, &old, &head)?;
            // `reset --hard` would replace an ignored file the head tracks without a word;
            // `checkout -B` onto the head is the same move on a clean tree, and refuses it.
            let reset = Checkout::new_branch(branch).from_point(&head).forced(true);
            let done = support::reset_checked_out(git, branch, &old, &reset);
            return kept.settle_checked_out(git, branch, &old, &head, done);
        }
        // Asked before merging, so each refusal says which of the two it is.
        if !lags {
            return Err(diverged(branch, index));
        }
        return match support::fast_forward_to(git, branch, &head)? {
            support::Forwarded::Done => Ok(()),
            support::Forwarded::Uncommitted => Err(usage(format!(
                "{branch} is checked out and git will not fast-forward over its uncommitted \
                 changes; commit or stash them, then run `{again}` again to fast-forward it"
            ))),
            support::Forwarded::Diverged => Err(diverged(branch, index)),
        };
    }
    // The head checked against the branch is the one written, by `update-ref` and only from
    // where the branch was read (or only if it does not exist yet): a fetch by name would write
    // whatever the ref had moved to by then, and over a branch moved meanwhile.
    let head = fetch_head_commit(git, remote, &pull_ref, pr, again)?;
    let old = git.ref_id(&full)?;
    if old.is_some() && !force {
        guard_existing_branch(git, branch, &head, index)?;
    }
    if let (Some(old), true) = (old.as_deref(), force) {
        let kept = support::set_aside(git, branch, old, &head)?;
        return kept.settle(git, git.update_ref(&full, &head, Some(old)));
    }
    git.update_ref(&full, &head, old.as_deref())
}

/// Fetch the pull request's head into no ref, and name its commit, as `<id>^{commit}`.
///
/// The commit is whatever `refs/pull/N/head` points at on the remote — `git ls-remote`, asked
/// before the fetch — not the API's `head.sha`, which can lag a push by a moment and, for a
/// fork, name a commit the fetch does not bring. Named by id rather than through `FETCH_HEAD`,
/// which a dry run's fetch does not write.
///
/// The advertised commit must be present after the fetch. If it is not, the ref moved between
/// the two (a force-push raced the fetch): it is asked once more and fetched again, and if it
/// still cannot be had the command says so — never a divergence claim about a commit it does not
/// have. A server that advertises no such ref (AGit, an odd proxy) falls back to the API's id,
/// never fetching the ref it does not have: used when it is here already, or once the head
/// branch (for a head in the repository `remote` points at) has brought it.
fn fetch_head_commit(
    git: &dyn GitCtx,
    remote: &str,
    pull_ref: &str,
    pr: &PullRequest,
    again: &str,
) -> Result<String> {
    // Only a head that kept moving is called force-pushed; any other failure is git's own.
    match support::fetch_ref_commit(git, remote, pull_ref, false)? {
        support::RemoteCommit::At(id) => return Ok(format!("{id}^{{commit}}")),
        support::RemoteCommit::NoRef => {}
        support::RemoteCommit::Moving => {
            return Err(usage(format!(
                "could not resolve the pull request's head commit (it may have just been \
                 force-pushed); retry `{again}`"
            )));
        }
    }
    // Not advertised, so not fetched by that name: the API's commit, if it is here already or
    // the head branch, in the repository `remote` points at, brings it.
    let head = pr.head.as_ref();
    let from_api = head.map(|h| h.sha.as_str()).filter(|sha| is_object_id(sha));
    if let Some(sha) = from_api {
        let commit = format!("{sha}^{{commit}}");
        if git.rev_exists(&commit)? {
            return Ok(commit);
        }
        let name = |side: Option<&gitea_model::PrBranchInfo>| {
            side.and_then(|b| b.repo.as_ref()).map(|r| r.full_name.to_lowercase())
        };
        let in_base = name(head).is_some() && name(head) == name(pr.base.as_ref());
        // A name git would take as a branch: anything else (`a:refs/heads/main`) is a refspec
        // that writes a local ref, or an option.
        let named = |b: &&str| in_base && branch_name_problem(b).is_none();
        if let Some(branch) = head.map(|h| h.r#ref.as_str()).filter(named) {
            let refname = format!("refs/heads/{branch}");
            // A fallback: a failure falls through to the explanation below, except a dry run's
            // withheld fetch, which is what the preview stops at.
            match git.fetch(&FetchSpec::new(remote).with_refspec(refname)) {
                Ok(()) if git.rev_exists(&commit)? => return Ok(commit),
                Err(e) if gitea_core::dry_run::withheld(&e) => return Err(e),
                Ok(()) | Err(_) => {}
            }
        }
    }
    Err(usage(format!(
        "could not resolve the pull request's head commit: {remote} advertises no {pull_ref}, and \
         the commit the server reports for #{} is not in this checkout and could not be fetched",
        pr.number.get()
    )))
}

/// git checks a branch out in one worktree at a time, and fetching into one checked out in
/// another would move that worktree under it. So a `branch` checked out in another worktree (not
/// this one, whose branch is brought up in place) is refused before anything is fetched, naming
/// that worktree and the ways round it.
fn refuse_checked_out_elsewhere(git: &dyn GitCtx, branch: &str, index: i64) -> Result<()> {
    if git.current_branch()?.as_deref() == Some(branch) {
        return Ok(());
    }
    // In use as git reckons it: checked out, or held by a rebase or bisect stopped there.
    let Some(path) = git.branch_in_use(branch)? else { return Ok(()) };
    if is_this_worktree(git, &path) {
        // Not `--detach` or `-b`: either would move this worktree's HEAD from under the
        // rebase or bisect it is in the middle of.
        return Err(usage(crate::output::table::defang_line(&format!(
            "{branch} is held by a rebase or bisect stopped in this worktree; finish or abort it \
             here first (`git rebase --continue` or `git rebase --abort`, `git bisect reset`), \
             or check out #{index} into a new worktree with `--worktree PATH`"
        ))));
    }
    Err(usage(crate::output::table::defang_line(&format!(
        "{branch} is in use (checked out, or held by a rebase or bisect) in the worktree at {}; \
         check out #{index} there, or here with `--detach`, under another name with `-b NAME`, \
         or into a new worktree with `--worktree PATH`",
        path.display()
    ))))
}

/// Whether `branch`, in use in the worktree at `at`, is held there by a rebase or bisect in the
/// worktree `git` works in: `at` is this one, and `branch` is not what it has checked out.
/// Only the note's wording hangs on it: when the branch checked out here cannot be read, it is
/// not held here, and the command never fails over it.
fn held_here(git: &dyn GitCtx, branch: &str, at: &Path) -> bool {
    is_this_worktree(git, at) && git.current_branch().is_ok_and(|on| on.as_deref() != Some(branch))
}

/// Whether `path`, a worktree `git worktree list` named, is the one `git` works in.
fn is_this_worktree(git: &dyn GitCtx, path: &Path) -> bool {
    let Ok(here) = git.try_run(&["rev-parse", "--show-toplevel"]) else { return false };
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    here.ok && canonical(Path::new(here.stdout.trim_end())) == canonical(path)
}

/// Fetching over an existing branch that has diverged loses commits. So the head is fetched
/// first (objects only, into no ref) and the branch compared with it by commit id; refusing and
/// naming the two ways out beats either silently discarding work or silently doing nothing.
fn guard_existing_branch(git: &dyn GitCtx, branch: &str, head: &str, index: i64) -> Result<()> {
    if git.is_ancestor(&format!("refs/heads/{branch}"), head)? {
        return Ok(());
    }
    Err(diverged(branch, index))
}

fn diverged(branch: &str, index: i64) -> gitea_core::Error {
    usage(format!(
        "local branch {branch} already exists and has commits #{index} does not; pass -f to reset \
         it to the pull request's tip, or `-b NAME` to check out under another name"
    ))
}

fn post(rt: &Runtime, git: &dyn GitCtx, args: &Args) -> Result<()> {
    if args.recurse_submodules {
        git.update_submodules()?;
        support::note(rt.term(), "submodules updated");
    }
    Ok(())
}

/// The local branch name: `-b`, the pull request's own head branch, or `pr/<number>`.
///
/// `pr/<number>` is the fallback for a fork's or an AGit pull request, where the head branch name is
/// either somebody else's or does not exist. It is also collision-proof, which a contributor's
/// `patch-1` very much is not: a fork's `main` taken for the local `main` would move it onto the
/// fork's unmerged commits. A head in this repository named like the base or the default branch
/// ([`super::cleanup::protected_name`]) is `pr/<number>` too; only `-b` names one of those. So
/// is a head branch git would not take as a branch name: the server's name is somebody else's
/// text, and one starting with `-` would reach git as an option.
pub(crate) fn local_branch(args: &Args, slug: &RepoSlug, pr: &PullRequest) -> String {
    if let Some(name) = &args.branch {
        return name.as_str().to_owned();
    }
    let index = pr.number.get();
    match pr.head.as_ref() {
        Some(head)
            if common::head_is_base(slug, pr)
                && !head.r#ref.is_empty()
                && !head.r#ref.contains('/')
                && branch_name_problem(&head.r#ref).is_none()
                && !super::cleanup::protected_name(&head.r#ref, pr) =>
        {
            head.r#ref.clone()
        }
        _ => format!("pr/{index}"),
    }
}

fn origin_of(pr: &PullRequest) -> String {
    if common::is_agit(pr) {
        return "an AGit push (no branch)".to_owned();
    }
    pr.head
        .as_ref()
        .and_then(|h| h.repo.as_ref())
        .map(|r| r.full_name.clone())
        .unwrap_or_else(|| "a repository that no longer exists".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitea_core::types::ids::IssueIndex;
    use gitea_model::{PrBranchInfo, Repository};

    /// What a refusal worth retrying names, as `checkout` builds it.
    const AGAIN: &str = "gea pr checkout 5 --host h -R o/r";

    fn args(words: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        <Harness as clap::Parser>::try_parse_from(words)
            .unwrap_or_else(|e| panic!("{words:?}: {e}"))
            .args
    }

    /// `agit` is `1` for an AGit pull request, shaped the way Gitea reports one: a blank label and
    /// a `refs/pull/<n>/head` ref.
    fn pr(head_ref: &str, head_repo: Option<&str>, agit: i64) -> PullRequest {
        let (r#ref, label) = if agit == 1 {
            ("refs/pull/42/head".to_owned(), String::new())
        } else {
            (head_ref.to_owned(), head_ref.to_owned())
        };
        PullRequest {
            number: IssueIndex::new(42),
            head: Some(PrBranchInfo {
                r#ref,
                label,
                repo: head_repo
                    .map(|full| Repository { full_name: full.to_owned(), ..Repository::default() }),
                ..PrBranchInfo::default()
            }),
            ..PullRequest::default()
        }
    }

    /// Bug this prevents: a pull request from the repository itself, reached under its old name
    /// (a renamed or redirected repository, as typed or as a remote has it), taken for a fork: no
    /// branch named after its head, no `git push` configured. The head and base repositories the
    /// pull request reports are compared, by id.
    #[test]
    fn a_renamed_repository_is_not_taken_for_a_fork() {
        let repo = Repository {
            full_name: "them/proj".to_owned(),
            id: gitea_core::types::ids::RepoId::new(5),
            ..Repository::default()
        };
        let mut renamed = pr("tabs", Some("them/proj"), 0);
        if let Some(head) = renamed.head.as_mut() {
            head.repo = Some(repo.clone());
            head.repo_id = 5;
        }
        renamed.base =
            Some(PrBranchInfo { repo_id: 5, repo: Some(repo), ..PrBranchInfo::default() });
        let old_name = RepoSlug::new("them", "old-proj");
        assert_eq!(local_branch(&args(&["gea"]), &old_name, &renamed), "tabs");
    }

    /// The repository the pull requests above are into.
    fn base() -> RepoSlug {
        RepoSlug::new("them", "proj")
    }

    #[test]
    fn the_local_branch_is_the_head_branch_when_there_is_one() {
        let at = |words: &[&str], p: &PullRequest| local_branch(&args(words), &base(), p);
        assert_eq!(at(&["gea"], &pr("tabs", Some("them/proj"), 0)), "tabs");
        assert_eq!(at(&["gea", "-b", "mine"], &pr("tabs", None, 0)), "mine");
    }

    /// Bug this prevents: a fork's pull request from its own `main` checked out as the local
    /// `main`, which the checkout then fast-forwarded onto the fork's unmerged commits. A fork's
    /// head branch name is somebody else's: it is `pr/<number>`. So is a head named like the base
    /// or the default branch, even in this repository; only `-b` names one of those.
    #[test]
    fn a_forks_head_or_a_protected_name_is_never_the_local_branch() {
        let at = |words: &[&str], p: &PullRequest| local_branch(&args(words), &base(), p);
        assert_eq!(at(&["gea"], &pr("main", Some("alice/proj"), 0)), "pr/42");
        assert_eq!(at(&["gea"], &pr("patch-1", Some("alice/proj"), 0)), "pr/42");
        assert_eq!(at(&["gea"], &pr("tabs", None, 0)), "pr/42", "a deleted fork");
        let mut into_main = pr("main", Some("them/proj"), 0);
        into_main.base = Some(PrBranchInfo { r#ref: "main".to_owned(), ..PrBranchInfo::default() });
        assert_eq!(at(&["gea"], &into_main), "pr/42", "named like the base");
        let mut default = pr("trunk", Some("them/proj"), 0);
        default.base = Some(PrBranchInfo {
            r#ref: "release".to_owned(),
            repo: Some(Repository { default_branch: "trunk".to_owned(), ..Repository::default() }),
            ..PrBranchInfo::default()
        });
        assert_eq!(at(&["gea"], &default), "pr/42", "named like the default branch");
        assert_eq!(at(&["gea", "-b", "main"], &into_main), "main", "-b is what was asked for");
    }

    /// Bug this prevents: a pull request from this repository whose head branch is called `-f`
    /// checked out as the local branch `-f`, so the switch ran `git checkout -f --` and threw
    /// away the staged and unstaged work in the checkout. A head branch git would not take as a
    /// branch name is `pr/<number>`, and `-b` takes only a name git would.
    #[test]
    fn a_head_branch_git_would_not_take_as_a_name_is_never_the_local_branch() {
        for head in ["-f", "--force", "a..b", "x.lock", "a b", "HEAD", "@"] {
            let at = local_branch(&args(&["gea"]), &base(), &pr(head, Some("them/proj"), 0));
            assert_eq!(at, "pr/42", "{head:?}");
        }
        for bad in ["-f", "a..b"] {
            #[derive(clap::Parser, Debug)]
            struct Harness {
                #[command(flatten)]
                args: Args,
            }
            let parsed = <Harness as clap::Parser>::try_parse_from(["gea", &format!("-b={bad}")]);
            assert!(parsed.is_err(), "-b {bad:?} was taken");
        }
    }

    /// Bug this prevents, with real git: a branch called `-f` (from the server, or there already)
    /// switched to as `git checkout -f --`, discarding the work tree's changes. Refused, the work
    /// as it was.
    #[test]
    fn switching_to_a_branch_named_like_an_option_keeps_the_work() {
        use gitea_core::context::git::GitCli;
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        let sh = |args: &[&str]| {
            let mut git = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(git.current_dir(root));
            let out = git
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        sh(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("f"), "committed\n").unwrap();
        sh(&["add", "f"]);
        sh(&["commit", "-q", "-m", "a"]);
        sh(&["update-ref", "refs/heads/-f", "HEAD"]);
        std::fs::write(root.join("f"), "my edit\n").unwrap();
        let git = GitCli::in_dir(root);
        let e = switch_to(&git, "-f", None).expect_err("refused");
        assert_eq!(e.exit_code(), 2, "{e}");
        assert_eq!(std::fs::read_to_string(root.join("f")).unwrap(), "my edit\n");
        assert_eq!(git.current_branch().unwrap().as_deref(), Some("main"));
    }

    /// Bug this prevents: `pr checkout` in a work tree stopped half-way through a merge (or a
    /// rebase, cherry-pick, revert or bisect) switching branches under it, which breaks it
    /// without a word. Refused, naming it, how to finish it, and `--worktree`.
    #[test]
    fn a_checkout_in_the_middle_of_a_merge_is_refused() {
        use gitea_core::context::git::GitCli;
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        let sh = |args: &[&str]| {
            let mut git = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(git.current_dir(root));
            git.env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        };
        assert!(sh(&["init", "-q", "-b", "main"]));
        std::fs::write(root.join("f"), "a\n").unwrap();
        assert!(sh(&["add", "f"]) && sh(&["commit", "-q", "-m", "a"]));
        assert!(sh(&["checkout", "-q", "-b", "other"]));
        std::fs::write(root.join("f"), "other\n").unwrap();
        assert!(sh(&["commit", "-q", "-am", "other"]));
        assert!(sh(&["checkout", "-q", "main"]));
        std::fs::write(root.join("f"), "main\n").unwrap();
        assert!(sh(&["commit", "-q", "-am", "main"]));
        let git = GitCli::in_dir(root);
        refuse_mid_operation(&git, 42).expect("nothing stopped yet");
        assert!(!sh(&["merge", "other"]), "stopped on the conflict");
        let e = refuse_mid_operation(&git, 42).expect_err("in the middle of a merge");
        assert_eq!(e.exit_code(), 2);
        let said = e.to_string();
        assert!(said.contains("in the middle of a merge"), "{said}");
        assert!(said.contains("git merge --abort") && said.contains("--worktree PATH"), "{said}");
        crate::cmd::support::testing::assert_pasteable(&said);
    }

    /// Bug this prevents, with real git: `pr checkout 5 --detach` then `pr checkout 6` warning
    /// that #5's head commit, which nothing local held, was left behind, though the server has it.
    /// A detached checkout records the commit it fetched under `refs/gea/pr/<n>`, and what is
    /// held there is never left behind.
    #[test]
    fn a_detached_pull_requests_head_is_never_left_behind() {
        use gitea_core::context::git::GitCli;
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        let sh = |args: &[&str]| {
            let mut git = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(git.current_dir(root));
            let out = git
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        sh(&["init", "-q", "-b", "main"]);
        sh(&["commit", "-q", "--allow-empty", "-m", "base"]);
        sh(&["commit", "-q", "--allow-empty", "-m", "the pull request's"]);
        let head = sh(&["rev-parse", "HEAD"]);
        sh(&["reset", "-q", "--hard", "HEAD~1"]);
        let git = GitCli::in_dir(root);
        git.checkout(&Checkout::Detach(head.clone())).unwrap();
        record_detached(&git, 5, &head).unwrap();
        assert!(detached_commits(&git).unwrap().is_empty(), "the server's, recorded");
        sh(&["commit", "-q", "--allow-empty", "-m", "mine"]);
        let left = detached_commits(&git).unwrap();
        assert_eq!(left.iter().map(|(_, s)| s.as_str()).collect::<Vec<_>>(), ["mine"]);
        // Bug this prevents: a record HEAD had moved on from (a commit made on top of the pull
        // request's head) never forgotten, since HEAD was no longer on it. One HEAD holds, on
        // it or behind it, is one a checkout moves off.
        assert_eq!(detached_records_here(&git), ["refs/gea/pr/5"]);
        let mine = sh(&["rev-parse", "HEAD"]);
        // Bug this prevents: every `--detach` leaving a `refs/gea/pr/<n>` behind for good, or
        // the other way, moving off one record dropping another worktree's. A checkout drops
        // only the records this worktree stood on and moved off, and never one another
        // worktree's HEAD is on.
        let records = || sh(&["for-each-ref", "--format=%(refname)", "refs/gea/"]);
        sh(&["checkout", "-q", "--detach", &head]);
        record_detached(&git, 6, &mine).unwrap(); // a record this worktree does not hold
        let stood_on = detached_records_here(&git);
        assert_eq!(stood_on, ["refs/gea/pr/5"]);
        let other = repo.path().join("other");
        sh(&["worktree", "add", "-q", "--detach", other.to_str().unwrap(), &head]);
        assert!(detached_records_here(&git).is_empty(), "the other worktree's as well");
        sh(&["checkout", "-q", "main"]);
        prune_detached(&git, &stood_on, None);
        assert_eq!(records(), "refs/gea/pr/5\nrefs/gea/pr/6", "the other worktree is on 5");
        sh(&["worktree", "remove", "--force", other.to_str().unwrap()]);
        prune_detached(&git, &stood_on, None);
        assert_eq!(records(), "refs/gea/pr/6", "moved off 5; 6 was never stood on here");
        // Bug this prevents: `pr clean 6` dropping the record a worktree's HEAD is on. Forgetting
        // one by its number keeps it while any worktree stands on it.
        sh(&["checkout", "-q", "--detach", "refs/gea/pr/6"]);
        forget_detached(&git, 6);
        assert_eq!(records(), "refs/gea/pr/6", "this worktree is on it");
        sh(&["checkout", "-q", "--detach", &head]);
        forget_detached(&git, 6);
        assert_eq!(records(), "", "no worktree is on it");
    }

    /// Bug this prevents: a record forgotten while another worktree had committed on top of it,
    /// since only a worktree HEAD exactly on it counted. Any worktree HEAD that contains it keeps
    /// it, and a record another worktree's HEAD contains is not this one's to forget.
    #[test]
    fn a_record_another_worktree_built_on_is_kept() {
        use gitea_core::context::git::GitCli;
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path().join("main");
        let other = repo.path().join("other");
        let sh = |dir: &Path, args: &[&str]| {
            let mut git = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(git.current_dir(dir));
            let out = git
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        std::fs::create_dir(&root).unwrap();
        sh(&root, &["init", "-q", "-b", "main"]);
        sh(&root, &["commit", "-q", "--allow-empty", "-m", "base"]);
        sh(&root, &["commit", "-q", "--allow-empty", "-m", "the pull request's"]);
        let head = sh(&root, &["rev-parse", "HEAD"]);
        sh(&root, &["reset", "-q", "--hard", "HEAD~1"]);
        let git = GitCli::in_dir(&root);
        record_detached(&git, 7, &head).unwrap();
        sh(&root, &["worktree", "add", "-q", "--detach", other.to_str().unwrap(), &head]);
        sh(&other, &["commit", "-q", "--allow-empty", "-m", "theirs on top"]);
        let records = || sh(&root, &["for-each-ref", "--format=%(refname)", "refs/gea/"]);
        forget_detached(&git, 7);
        assert_eq!(records(), "refs/gea/pr/7", "the other worktree built on it");
        // This worktree, detached past it too: the other worktree still holds it.
        sh(&root, &["checkout", "-q", "--detach", &head]);
        sh(&root, &["commit", "-q", "--allow-empty", "-m", "mine on top"]);
        assert!(detached_records_here(&git).is_empty(), "the other worktree's as well");
        assert_eq!(detached_records_here(&GitCli::in_dir(&other)), Vec::<String>::new());
        sh(&other, &["checkout", "-q", "--detach", "HEAD~2"]);
        assert_eq!(detached_records_here(&git), ["refs/gea/pr/7"], "this one's alone now");
        sh(&root, &["checkout", "-q", "main"]);
        forget_detached(&git, 7);
        assert_eq!(records(), "", "no worktree holds it");
    }

    /// Bug this prevents: commits a tip `-f` set aside holds named as left behind by a detached
    /// checkout, though `-f` itself counts them kept. What holds a commit is one list for both.
    #[test]
    fn a_kept_tip_holds_a_detached_heads_commits() {
        use gitea_core::context::git::GitCli;
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        let sh = |args: &[&str]| {
            let mut git = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(git.current_dir(root));
            let out = git
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        sh(&["init", "-q", "-b", "main"]);
        sh(&["commit", "-q", "--allow-empty", "-m", "base"]);
        sh(&["checkout", "-q", "--detach"]);
        sh(&["commit", "-q", "--allow-empty", "-m", "set aside"]);
        let git = GitCli::in_dir(root);
        assert_eq!(detached_commits(&git).unwrap().len(), 1);
        sh(&["update-ref", "refs/gea/kept/topic", "HEAD"]);
        assert!(detached_commits(&git).unwrap().is_empty());
    }

    /// Bug this prevents: a worktree on a branch (main, once the pull request was merged with a
    /// merge commit) taken to hold every merged pull request's record, so none was ever
    /// forgotten. A branch holds its commits itself: only a detached HEAD counts.
    #[test]
    fn a_record_a_branch_holds_is_forgotten() {
        use gitea_core::context::git::GitCli;
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        let sh = |args: &[&str]| {
            let mut git = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(git.current_dir(root));
            let out = git
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        sh(&["init", "-q", "-b", "main"]);
        sh(&["commit", "-q", "--allow-empty", "-m", "base"]);
        sh(&["checkout", "-q", "--detach"]);
        sh(&["commit", "-q", "--allow-empty", "-m", "the pull request's"]);
        let head = sh(&["rev-parse", "HEAD"]);
        let git = GitCli::in_dir(root);
        record_detached(&git, 5, &head).unwrap();
        sh(&["checkout", "-q", "main"]);
        sh(&["merge", "-q", "--no-ff", "-m", "merge #5", &head]);
        forget_detached(&git, 5);
        let records = sh(&["for-each-ref", "--format=%(refname)", "refs/gea/"]);
        assert_eq!(records, "", "main holds #5's commit by itself");
        // Bug this prevents: git failing to tell (a commit it lacks, exit 128) read as "not an
        // ancestor", and the record forgotten. Only exit 1 says no.
        let missing = "0123456789abcdef0123456789abcdef01234567";
        assert!(holds(&git, missing, &head), "git could not tell");
        assert!(!holds(&git, &sh(&["rev-parse", "HEAD~1"]), &head), "not an ancestor");
    }

    /// Bug this prevents, with real git: `pr checkout -f` over a local branch with commits held
    /// by no ref losing them for good, or (the other way) refusing the reset `-f` is for: a
    /// pull request its author rebased and force-pushed, whose old commits only the local branch
    /// still holds. `-f` resets, and sets the old tip aside under `refs/gea/kept/`.
    #[test]
    fn a_forced_checkout_never_loses_commits_only_the_branch_has() {
        use gitea_core::context::git::GitCli;
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let server = scratch.path().join("server");
        let clone = scratch.path().join("clone");
        let sh = |dir: &Path, args: &[&str]| -> String {
            let mut git = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(git.current_dir(dir));
            let out = git
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        std::fs::create_dir(&server).unwrap();
        sh(&server, &["init", "-q", "-b", "main"]);
        sh(&server, &["commit", "-q", "--allow-empty", "-m", "base"]);
        sh(&server, &["checkout", "-q", "-b", "feature"]);
        sh(&server, &["commit", "-q", "--allow-empty", "-m", "the pull request's"]);
        sh(&server, &["update-ref", "refs/pull/42/head", "feature"]);
        sh(&server, &["checkout", "-q", "main"]);
        // A fork's pull request: only `refs/pull/42/head` holds it here.
        sh(&server, &["branch", "-q", "-D", "feature"]);
        let (from, to) = (server.to_str().unwrap(), clone.to_str().unwrap());
        sh(scratch.path(), &["clone", "-q", from, to]);
        // The pull request as first checked out, then rebased and force-pushed by its author.
        sh(&clone, &["fetch", "-q", "origin", "refs/pull/42/head"]);
        sh(&clone, &["checkout", "-q", "-b", "feature", "FETCH_HEAD"]);
        let old = sh(&clone, &["rev-parse", "HEAD"]);
        sh(&server, &["checkout", "-q", "main"]);
        sh(&server, &["commit", "-q", "--allow-empty", "-m", "main moved"]);
        sh(&server, &["checkout", "-q", "-b", "rebased"]);
        sh(&server, &["commit", "-q", "--allow-empty", "-m", "the pull request's, rebased"]);
        sh(&server, &["update-ref", "refs/pull/42/head", "rebased"]);
        let git = GitCli::in_dir(&clone);
        let pr = pr("feature", Some("them/proj"), 0);
        let kept = |n: &str| sh(&clone, &["rev-parse", &format!("refs/gea/kept/{n}")]);
        // Checked out: `checkout -B`.
        update_branch(&git, "origin", &pr, "feature", true, AGAIN).expect("-f resets");
        assert_ne!(sh(&clone, &["rev-parse", "refs/heads/feature"]), old, "reset");
        assert_eq!(kept("feature"), old, "the old tip is kept");
        // Not checked out: `update-ref`; a second set-aside does not overwrite the first.
        sh(&clone, &["checkout", "-q", "-B", "feature", &old]);
        sh(&clone, &["commit", "-q", "--allow-empty", "-m", "mine on top"]);
        let mine = sh(&clone, &["rev-parse", "HEAD"]);
        sh(&clone, &["checkout", "-q", "main"]);
        update_branch(&git, "origin", &pr, "feature", true, AGAIN).expect("-f resets");
        assert_eq!(kept("feature"), old, "the first set-aside stays");
        assert_eq!(kept("feature@2"), mine, "the second beside it");
        // Bug this prevents: a tip said to be set aside, and kept, by a reset that then failed
        // (an ignored file the head tracks in the way), so the branch had moved nowhere. The
        // kept ref goes with the failure, and nothing is said of it.
        let all_kept = || sh(&clone, &["for-each-ref", "--format=%(refname)", "refs/gea/kept/"]);
        let before = all_kept();
        sh(&server, &["checkout", "-q", "rebased"]);
        std::fs::write(server.join("local.toml"), "theirs\n").unwrap();
        sh(&server, &["add", "local.toml"]);
        sh(&server, &["commit", "-q", "-m", "tracks local.toml"]);
        sh(&server, &["update-ref", "refs/pull/42/head", "rebased"]);
        sh(&server, &["checkout", "-q", "main"]);
        sh(&clone, &["checkout", "-q", "feature"]);
        sh(&clone, &["commit", "-q", "--allow-empty", "-m", "mine again"]);
        std::fs::write(clone.join(".git/info/exclude"), "local.toml\n").unwrap();
        std::fs::write(clone.join("local.toml"), "mine\n").unwrap();
        update_branch(&git, "origin", &pr, "feature", true, AGAIN).expect_err("in the way");
        assert_eq!(all_kept(), before, "nothing kept for a reset that did not happen");
    }

    /// Bug this prevents: checking out a pull request from a detached HEAD with commits of its
    /// own, which no branch holds, leaving them behind without a word (gea captures git's
    /// warning). Each is named, and how to keep them; commits a branch still holds are not.
    #[test]
    fn commits_a_detached_head_leaves_behind_are_named() {
        use gitea_core::context::git::FakeGit;
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let lines = [format!("{a} second"), format!("{b} first")];
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let git = FakeGit::repo().with_commits_only_in("HEAD", &lines);
        let before = detached_commits(&git).unwrap();
        assert_eq!(before.len(), 2);
        assert!(detached_commits(&git.with_branch("main")).unwrap().is_empty(), "on a branch");
        let said = left_behind(&before).expect("two left");
        assert!(said.contains("2 commit(s) that no branch holds"), "{said}");
        assert!(said.contains("aaaaaaaaaaaa second; bbbbbbbbbbbb first"), "{said}");
        assert!(said.contains(&format!("git branch NAME {a}")), "{said}");
        crate::cmd::support::testing::assert_pasteable(&said);
        assert_eq!(left_behind(&[]), None);
        // Bug this prevents: a checkout that was done reported as failed (and `post` never
        // run) because looking again at what it left behind failed. That is a warning.
        let unreadable = [("-not-an-id".to_owned(), "s".to_owned())];
        let () = say_left_behind(&FakeGit::repo(), &unreadable);
    }

    /// Bug this prevents: naming a local branch after an AGit pull request's internal ref, which is
    /// not a branch name and would make `git checkout` fail with a confusing message.
    #[test]
    fn an_agit_pull_request_gets_a_pr_number_branch() {
        assert_eq!(local_branch(&args(&["gea"]), &base(), &pr("", None, 1)), "pr/42");
        // A head "ref" with a slash in it is not a branch we should reuse either.
        let named_like_a_ref = pr("refs/pull/42/head", Some("them/proj"), 0);
        assert_eq!(local_branch(&args(&["gea"]), &base(), &named_like_a_ref), "pr/42");
    }

    /// Bug this prevents: configuring `git push` for a branch fetched from `refs/pull/<n>/head`,
    /// which is read-only — so the user's next `git push` fails and blames them.
    #[test]
    fn push_configuration_is_only_written_for_a_same_repository_pull_request() {
        let slug = RepoSlug::new("them", "proj");
        assert!(common::head_is_base(&slug, &pr("tabs", Some("them/proj"), 0)));
        assert!(!common::head_is_base(&slug, &pr("tabs", Some("alice/proj"), 0)), "a fork");
        assert!(!common::head_is_base(&slug, &pr("tabs", None, 0)), "a deleted fork");
        assert!(!common::head_is_base(&slug, &pr("", None, 1)), "AGit");
    }

    /// Bug this prevents: a pull request from the repository itself being taken for a fork
    /// when `-R` (or the remote) spells the owner in another case — so no push is configured,
    /// and the checkout says the branch came from somewhere else. Gitea's names are
    /// case-insensitive.
    #[test]
    fn the_head_repository_is_compared_ignoring_case() {
        let slug = RepoSlug::new("Them", "Proj");
        assert!(common::head_is_base(&slug, &pr("tabs", Some("them/proj"), 0)));
        assert!(!common::head_is_base(&slug, &pr("tabs", Some("them/proj2"), 0)));
    }

    #[test]
    fn the_note_says_where_a_foreign_pull_request_came_from() {
        assert_eq!(origin_of(&pr("", None, 1)), "an AGit push (no branch)");
        assert_eq!(origin_of(&pr("tabs", Some("alice/proj"), 0)), "alice/proj");
        assert!(origin_of(&pr("tabs", None, 0)).contains("no longer exists"));
    }

    /// `--detach` creates no branch, so `-b` and `--worktree` have nothing to name.
    fn with_sha(sha: &str) -> PullRequest {
        let mut p = pr("feature", None, 0);
        if let Some(h) = p.head.as_mut() {
            h.sha = sha.to_owned();
        }
        p
    }

    /// Bug this prevents: trusting the API's `head.sha`, which lags a push and, for a fork, may
    /// name a commit the fetch never brings — so the existing-branch check compared with the
    /// wrong commit and reported divergence that was not there. The ref the fetch takes is what
    /// names the commit; nothing names `FETCH_HEAD`.
    #[test]
    fn the_head_commit_is_the_one_the_pull_ref_advertises() {
        use gitea_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let git = FakeGit::repo()
            .with_advertised(pull, "fresh")
            .with_rev("fresh^{commit}")
            .with_ancestor("refs/heads/feature", "fresh^{commit}");
        let head = fetch_head_commit(&git, "origin", pull, &with_sha("stale"), AGAIN).unwrap();
        assert_eq!(head, "fresh^{commit}", "the advertised commit, not the API's");
        guard_existing_branch(&git, "feature", &head, 5).expect("behind the real head: fine");
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("ls-remote origin refs/pull/5/head"), "{lines}");
        assert!(!lines.contains("FETCH_HEAD") && !lines.contains("stale"), "{lines}");

        let diverged = FakeGit::repo().with_advertised(pull, "fresh");
        let e = guard_existing_branch(&diverged, "feature", "fresh^{commit}", 5).unwrap_err();
        assert!(e.to_string().contains("`-b NAME`"), "{e}");
        crate::cmd::support::testing::assert_pasteable(&e.to_string());
    }

    /// Bug this prevents: a force-push between `ls-remote` and the fetch leaving gea holding an
    /// id it never fetched, and reporting the existing branch as diverged from a commit it does
    /// not have. The ref is asked once more and fetched again; failing that, a clear refusal.
    #[test]
    fn a_head_that_moves_under_the_fetch_is_asked_for_once_more() {
        use gitea_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let raced = FakeGit::repo()
            .with_advertised(pull, "gone")
            .with_advertised(pull, "new")
            .with_rev("new^{commit}");
        let head = fetch_head_commit(&raced, "origin", pull, &with_sha("api"), AGAIN).unwrap();
        assert_eq!(head, "new^{commit}");
        let lines = raced.command_lines();
        assert_eq!(lines.iter().filter(|l| l.starts_with("ls-remote")).count(), 2, "{lines:?}");

        let lost = FakeGit::repo().with_advertised(pull, "gone").with_advertised(pull, "also-gone");
        let e = fetch_head_commit(&lost, "origin", pull, &with_sha("api"), AGAIN).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("may have just been force-pushed"), "{e}");
        assert!(
            !e.to_string().contains("diverged") && !e.to_string().contains("has commits"),
            "{e}"
        );
    }

    /// Bug this prevents: every failure of the head's fetch (a refused login, a network error, a
    /// remote gone) reported as "it may have just been force-pushed", with exit 2. Only a ref
    /// that kept moving says that; any other failure is git's own, with its exit code.
    #[test]
    fn only_a_moving_head_is_called_force_pushed() {
        use gitea_core::context::git::{FakeGit, GitOutput};
        let pull = "refs/pull/5/head";
        let refused =
            FakeGit::repo().with_advertised(pull, "fresh").with_response(GitOutput::failure(
                128,
                "fatal: Authentication failed for 'https://forge.test/o/r.git/'",
            ));
        let e = fetch_head_commit(&refused, "origin", pull, &with_sha("api"), AGAIN).unwrap_err();
        assert!(
            e.to_string().contains("Authentication failed")
                || format!("{e:?}").contains("Authentication failed"),
            "{e:?}"
        );
        assert!(!e.to_string().contains("force-pushed"), "{e}");
        assert_ne!(e.exit_code(), 2, "git's own failure, not a usage error");
    }

    /// Bug this prevents: the fallback fetch of the head branch failing (the branch deleted
    /// since, say) and its bare git error ending the checkout, where the explanation of what
    /// could not be resolved is the useful answer. Only a dry run's withheld fetch passes.
    #[test]
    fn a_failed_fallback_fetch_is_explained() {
        use gitea_core::context::git::{FakeGit, GitOutput};
        let pull = "refs/pull/5/head";
        let mut same_repo = with_sha("a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5");
        let repo = |full: &str| {
            Some(gitea_model::Repository { full_name: full.to_owned(), ..Default::default() })
        };
        same_repo.head.as_mut().unwrap().repo = repo("o/r");
        same_repo.base = Some(PrBranchInfo {
            r#ref: "main".to_owned(),
            repo: repo("o/r"),
            ..Default::default()
        });
        let git = FakeGit::repo().with_response(GitOutput::failure(
            128,
            "fatal: couldn't find remote ref refs/heads/feature",
        ));
        let e = fetch_head_commit(&git, "origin", pull, &same_repo, AGAIN).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e:?}");
        assert!(e.to_string().contains("could not resolve the pull request's head commit"), "{e}");
    }

    /// No advertised ref (AGit): the API's commit, but only if the fetch made it present; if not,
    /// a clear refusal rather than a divergence claim based on a commit that is not there.
    #[test]
    fn an_unadvertised_head_falls_back_to_the_api_commit_only_when_present() {
        use gitea_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let present = FakeGit::repo().with_rev("a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5^{commit}");
        let head = fetch_head_commit(
            &present,
            "origin",
            pull,
            &with_sha("a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5"),
            AGAIN,
        )
        .unwrap();
        assert_eq!(head, "a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5^{commit}");

        for p in [with_sha("a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5"), with_sha("")] {
            let e = fetch_head_commit(&FakeGit::repo(), "origin", pull, &p, AGAIN).unwrap_err();
            assert_eq!(e.exit_code(), 2);
            assert!(
                e.to_string().contains("could not resolve the pull request's head commit"),
                "{e}"
            );
        }
    }

    /// Bug this prevents: a remote that advertises no `refs/pull/N/head` fetched by that name
    /// anyway, a fetch that can only fail and stopped the checkout with git's "couldn't find
    /// remote ref". The API's commit is used: present already, or fetched through the head
    /// branch when the head is in this repository; otherwise a clear refusal.
    #[test]
    fn an_unadvertised_head_is_never_fetched_by_its_pull_ref() {
        use gitea_core::context::git::FakeGit;
        let pull = "refs/pull/5/head";
        let mut same_repo = with_sha("a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5");
        let repo = |full: &str| {
            Some(gitea_model::Repository { full_name: full.to_owned(), ..Default::default() })
        };
        same_repo.head.as_mut().unwrap().repo = repo("o/r");
        same_repo.base = Some(PrBranchInfo {
            r#ref: "main".to_owned(),
            repo: repo("o/r"),
            ..Default::default()
        });
        let git = FakeGit::repo();
        let e = fetch_head_commit(&git, "origin", pull, &same_repo, AGAIN).unwrap_err();
        assert!(e.to_string().contains("could not resolve"), "{e}");
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("fetch origin refs/heads/feature"), "{lines}");
        assert!(!lines.contains(&format!("fetch origin {pull}")), "{lines}");

        let present = FakeGit::repo().with_rev("a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5^{commit}");
        fetch_head_commit(
            &present,
            "origin",
            pull,
            &with_sha("a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5"),
            AGAIN,
        )
        .unwrap();
        assert!(!present.command_lines().iter().any(|l| l.starts_with("fetch")), "already here");
    }

    #[test]
    fn detach_excludes_the_flags_that_need_a_branch() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        assert!(<Harness as clap::Parser>::try_parse_from(["gea", "--detach", "-b", "x"]).is_err());
        assert!(
            <Harness as clap::Parser>::try_parse_from(["gea", "--detach", "--worktree", "p"])
                .is_err()
        );
    }

    /// On `feature`, whose pull request's head `fresh` is ahead of it.
    fn current_feature() -> gitea_core::context::git::FakeGit {
        diverged_feature().with_ancestor("refs/heads/feature", "fresh^{commit}")
    }

    /// Bug this prevents: plain `pr checkout 42` with `feature` checked out in another worktree
    /// failing on git's own refusal mid-way. It is a usage error before anything is fetched,
    /// naming that worktree and the three ways round it. The branch checked out here is not
    /// "elsewhere": that one is fast-forwarded in place.
    #[test]
    fn a_branch_checked_out_in_another_worktree_is_refused_naming_it() {
        let git = gitea_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_worktree_branch("feature");
        let e = refuse_checked_out_elsewhere(&git, "feature", 42).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let said = e.to_string();
        crate::cmd::support::testing::assert_pasteable(&said);
        for part in ["/fake/feature", "--detach", "-b NAME", "--worktree PATH"] {
            assert!(said.contains(part), "{part}: {said}");
        }
        assert!(git.command_lines().iter().all(|l| !l.starts_with("fetch")));
        refuse_checked_out_elsewhere(&git, "main", 42).expect("checked out here");
        refuse_checked_out_elsewhere(&git, "other", 42).expect("checked out nowhere");
    }

    /// Bug this prevents: a tag named like the branch (`feature`) answering for it in the
    /// ancestry checks, so the branch was judged by the tag's commit. The branch is named as
    /// `refs/heads/feature`, here and in the refspec that writes it.
    #[test]
    fn the_branch_is_named_fully_where_a_tag_could_shadow_it() {
        let git = gitea_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_local_branch("feature", "old", None)
            .with_rev("refs/heads/feature")
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}")
            .with_ancestor("refs/heads/feature", "fresh^{commit}");
        update_branch(&git, "origin", &pr("feature", None, 0), "feature", false, AGAIN).unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains(
                "merge-base --is-ancestor --end-of-options refs/heads/feature fresh^{commit}"
            ),
            "{lines}"
        );
        assert!(lines.contains("update-ref refs/heads/feature fresh^{commit} old"), "{lines}");
    }

    /// Bug this prevents: the branch force-fetched by name to whatever the ref was at by then,
    /// not to the head gea had checked it against, and over a branch moved meanwhile. The
    /// checked head is written with `update-ref`, only from where the branch was read (or only
    /// if it does not exist yet), and no fetch writes `refs/heads/feature`.
    #[test]
    fn the_checked_head_is_written_with_a_compare_and_swap() {
        let fresh = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_advertised("refs/pull/42/head", "fresh")
                .with_rev("fresh^{commit}")
        };
        let new = fresh();
        update_branch(&new, "origin", &pr("feature", None, 0), "feature", false, AGAIN).unwrap();
        let lines = new.command_lines().join("\n");
        assert!(
            lines.contains("update-ref refs/heads/feature fresh^{commit} \n")
                || lines.ends_with("update-ref refs/heads/feature fresh^{commit} "),
            "{lines}"
        );
        assert!(!lines.contains(":refs/heads/feature"), "{lines}");
        // -f over a diverged branch: still from where it was.
        let forced =
            fresh().with_local_branch("feature", "mine", None).with_rev("refs/heads/feature");
        update_branch(&forced, "origin", &pr("feature", None, 0), "feature", true, AGAIN).unwrap();
        let lines = forced.command_lines().join("\n");
        assert!(lines.contains("update-ref refs/heads/feature fresh^{commit} mine"), "{lines}");
    }

    /// Bug this prevents: the branch moved to the pull request's head, then the switch to it
    /// refused (an untracked file in the way), and the error not saying the branch had already
    /// moved. It says so, and how to put it back: where it was, or deleting it if it is new.
    #[test]
    fn a_switch_refused_after_the_branch_moved_says_how_to_restore_it() {
        let render = |e: &gitea_core::Error| {
            gitea_core::error::render::render(e, gitea_core::error::render::Color::Never)
        };
        let git = gitea_core::context::git::FakeGit::repo().with_in_the_way(&["local.toml"]);
        let e = switch_to(&git, "feature", Some("0ld")).unwrap_err();
        let said = render(&e);
        assert!(said.contains("local.toml"), "{said}");
        assert!(said.contains("git update-ref refs/heads/feature 0ld"), "{said}");
        let e = switch_to(&git, "feature", None).unwrap_err();
        assert!(render(&e).contains("git branch -D feature"), "{}", render(&e));
        assert!(render(&e).contains("switch was refused"), "{}", render(&e));
        let fine = gitea_core::context::git::FakeGit::repo();
        switch_to(&fine, "feature", Some("0ld")).unwrap();
    }

    /// Bug this prevents: the branch's upstream rewritten for the pull request before a switch
    /// to it that git then refused, leaving it reconfigured with nothing checked out. The switch
    /// comes first; only a branch now checked out gets its upstream and record.
    #[test]
    fn a_refused_switch_leaves_the_branch_configuration_alone() {
        let git = gitea_core::context::git::FakeGit::repo().with_in_the_way(&["local.toml"]);
        let slug = RepoSlug::new("them", "proj");
        let pr = pr("tabs", Some("them/proj"), 0);
        let e = place(&testing_term(), &git, ("origin", &slug, &pr), ("tabs", Some("0ld")), || {})
            .expect_err("refused");
        assert!(e.to_string().contains("local.toml"), "{e}");
        assert!(git.config_snapshot().is_empty(), "{:?}", git.config_snapshot());
        let fine = gitea_core::context::git::FakeGit::repo();
        place(&testing_term(), &fine, ("origin", &slug, &pr), ("tabs", Some("0ld")), || {})
            .unwrap();
        assert_eq!(
            fine.config_snapshot().get("branch.tabs.merge").map(String::as_str),
            Some("refs/heads/tabs")
        );
    }

    /// Bug this prevents: a switch that went through, whose upstream or record then failed to be
    /// written, never saying what it left behind on the detached HEAD it moved off (nor forgetting
    /// the record it stood on). Once the switch is done, that is said first, whatever follows.
    #[test]
    fn what_a_done_switch_left_behind_is_said_though_tracking_fails() {
        let git = gitea_core::context::git::FakeGit::repo().with_refused_config("gea-pr");
        let slug = RepoSlug::new("them", "proj");
        let pr = pr("tabs", Some("them/proj"), 0);
        let said = std::cell::Cell::new(false);
        let e = place(&testing_term(), &git, ("origin", &slug, &pr), ("tabs", None), || {
            said.set(true);
        })
        .expect_err("the record could not be written");
        assert!(e.to_string().contains("could not lock config file"), "{e}");
        assert!(said.get(), "the switch was done: what it left is said");
        // A refused switch says nothing of the kind: nothing moved.
        let refused = gitea_core::context::git::FakeGit::repo().with_in_the_way(&["x"]);
        let said = std::cell::Cell::new(false);
        place(&testing_term(), &refused, ("origin", &slug, &pr), ("tabs", None), || said.set(true))
            .expect_err("refused");
        assert!(!said.get());
    }

    fn testing_term() -> crate::output::Term {
        crate::cmd::support::testing::term()
    }

    /// Bug this prevents, with real git: `pr checkout` moving a branch a rebase is stopped on in
    /// another worktree (its `HEAD` detached there, so not "checked out"), which `update-ref`
    /// does not refuse as `git branch -f` would. It is refused, naming that worktree.
    #[test]
    fn a_branch_a_rebase_holds_in_another_worktree_is_refused() {
        use gitea_core::context::git::GitCli;
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path().join("main");
        std::fs::create_dir(&root).unwrap();
        // Real git, kept from the machine's configuration and environment (a runner's global
        // config, a `GIT_DIR` from a hook) and from background maintenance, which could hold a
        // lock the next step needs. A failure prints git's stderr, so it explains itself.
        let sh = |dir: &Path, args: &[&str]| {
            let out = gea_testenv::git()
                .current_dir(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_COMMON_DIR")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
                .args(args)
                .output()
                .unwrap();
            if !out.status.success() {
                eprintln!(
                    "git {} in {} failed ({}):\n{}",
                    args.join(" "),
                    dir.display(),
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            out.status.success()
        };
        assert!(sh(&root, &["init", "-q", "-b", "main"]));
        std::fs::write(root.join("a"), "a\n").unwrap();
        assert!(sh(&root, &["add", "a"]) && sh(&root, &["commit", "-q", "-m", "a"]));
        assert!(sh(&root, &["branch", "feature"]));
        std::fs::write(root.join("a"), "main\n").unwrap();
        assert!(sh(&root, &["commit", "-q", "-am", "main"]));
        let other = repo.path().join("other");
        assert!(sh(&root, &["worktree", "add", "-q", other.to_str().unwrap(), "feature"]));
        std::fs::write(other.join("a"), "feature\n").unwrap();
        assert!(sh(&other, &["commit", "-q", "-am", "feature"]));
        assert!(!sh(&other, &["rebase", "main"]), "stopped on the conflict");
        let git = GitCli::in_dir(&root);
        let e = refuse_checked_out_elsewhere(&git, "feature", 42).expect_err("in use");
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("other"), "{e}");
        // Bug this prevents: the rebase in the worktree the command runs in named as "the
        // worktree at <here>", as if it were another one. It is this one: finish it here.
        let here = GitCli::in_dir(&other);
        let e = refuse_checked_out_elsewhere(&here, "feature", 42).expect_err("in use");
        let said = e.to_string();
        assert!(said.contains("stopped in this worktree; finish or abort it"), "{said}");
        // Bug this prevents: `--detach` or `-b` offered here, which would move this worktree's
        // HEAD from under the rebase. Only finishing it, or another worktree, is offered.
        assert!(said.contains("`--worktree PATH`"), "{said}");
        assert!(!said.contains("--detach") && !said.contains("-b "), "{said}");
        crate::cmd::support::testing::assert_pasteable(&said);
        // Bug this prevents: `--worktree` from here, made detached, saying the branch is in use
        // "in the worktree at <here>", as if it were another one. Held here: finish it here.
        let at = here.branch_in_use("feature").unwrap().expect("in use");
        assert!(held_here(&here, "feature", &at), "the rebase is here");
        assert!(!held_here(&git, "feature", &at), "elsewhere from main");
        let said = placed_note(42, "../review", "feature", &Placed::HeldHere);
        assert!(said.contains("stopped in this worktree; finish or abort it here"), "{said}");
        assert!(!said.contains("in the worktree at"), "{said}");
    }

    /// [`FakeGit`] whose current branch cannot be read.
    struct NoBranch(gitea_core::context::git::FakeGit);

    impl GitCtx for NoBranch {
        fn exec(
            &self,
            argv: &[std::ffi::OsString],
            io: gitea_core::context::git::GitIo,
        ) -> gitea_core::Result<gitea_core::context::git::GitOutput> {
            self.0.exec(argv, io)
        }
        fn git_dir(&self) -> gitea_core::Result<Option<std::path::PathBuf>> {
            self.0.git_dir()
        }
        fn remotes(&self) -> gitea_core::Result<Vec<gitea_core::context::git::Remote>> {
            self.0.remotes()
        }
        fn config_get(&self, key: &str) -> gitea_core::Result<Option<String>> {
            self.0.config_get(key)
        }
        fn config_get_regexp(&self, pattern: &str) -> gitea_core::Result<Vec<(String, String)>> {
            self.0.config_get_regexp(pattern)
        }
        fn config_set_local(&self, key: &str, value: &str) -> gitea_core::Result<()> {
            self.0.config_set_local(key, value)
        }
        fn config_unset_local(&self, key: &str) -> gitea_core::Result<()> {
            self.0.config_unset_local(key)
        }
        fn current_branch(&self) -> gitea_core::Result<Option<String>> {
            Err(gitea_core::Error::new(gitea_core::ErrorKind::GitFailed {
                command: "git symbolic-ref HEAD".into(),
                stderr: "fatal: unable to read HEAD".into(),
                status: Some(128),
            }))
        }
        fn remote_head(&self, remote: &str) -> gitea_core::Result<Option<String>> {
            self.0.remote_head(remote)
        }
    }

    /// Bug this prevents: `--worktree` failing over the wording of its note, when the branch of
    /// the worktree it ran in could not be read. Not held here, then; the worktree is made.
    #[test]
    fn an_unreadable_current_branch_is_not_held_here() {
        let git = NoBranch(gitea_core::context::git::FakeGit::repo());
        assert!(!held_here(&git, "feature", Path::new("/fake/repo")));
    }

    /// On `feature`, which has commits its pull request's head `fresh` does not.
    fn diverged_feature() -> gitea_core::context::git::FakeGit {
        gitea_core::context::git::FakeGit::repo()
            .with_branch("feature")
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}")
    }

    /// Bug this prevents: re-running `gea pr checkout 42` on the branch it checked out, after the
    /// author pushed again, failing because `git fetch` refuses to write the current branch. It
    /// fast-forwards instead, and never fetches into `refs/heads/feature`.
    #[test]
    fn rechecking_out_the_current_branch_fast_forwards_it() {
        let git = current_feature();
        update_branch(&git, "origin", &pr("feature", None, 0), "feature", false, AGAIN).unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("merge --ff-only --no-overwrite-ignore --end-of-options fresh^{commit}"),
            "{lines}"
        );
        assert!(!lines.contains(":feature"), "no refspec into the checked-out branch: {lines}");
    }

    #[test]
    fn a_diverged_current_branch_is_refused() {
        let git = diverged_feature();
        let e = update_branch(&git, "origin", &pr("feature", None, 0), "feature", false, AGAIN)
            .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("pass -f"), "{e}");
        assert!(
            !git.command_lines().join("\n").contains("merge --ff-only"),
            "refused before merging"
        );
        // With -f, a clean checkout is moved onto the pull request's tip.
        let git = diverged_feature();
        update_branch(&git, "origin", &pr("feature", None, 0), "feature", true, AGAIN).unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("checkout --no-overwrite-ignore -B feature fresh^{commit}"),
            "{lines}"
        );
    }

    /// Edits git can carry across the fast-forward (in files the head does not touch) are
    /// kept and the branch moved; only edits git refuses to overwrite stop it, and then as their
    /// own refusal, not a "diverged" one, as `repo sync` reads them.
    #[test]
    fn a_dirty_current_branch_fast_forwards_unless_git_refuses_over_the_edits() {
        let git = current_feature().with_status(" M f.txt\n");
        update_branch(&git, "origin", &pr("feature", None, 0), "feature", false, AGAIN).unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("merge --ff-only --no-overwrite-ignore --end-of-options fresh^{commit}"),
            "{lines}"
        );

        let refused = current_feature().with_status(" M f.txt\n").with_diverged_branch();
        let e = update_branch(&refused, "origin", &pr("feature", None, 0), "feature", false, AGAIN)
            .unwrap_err();
        assert!(e.to_string().contains("uncommitted changes"), "{e}");
        assert!(!e.to_string().contains("has commits"), "{e}");
        assert!(e.to_string().contains(AGAIN), "the retry reaches the pull request: {e}");
    }

    /// Bug this prevents (round 1 regression): re-running `pr checkout` on a branch already at
    /// the pull request's head refused because of a dirty tree. Nothing to do is success.
    #[test]
    fn a_branch_already_at_the_head_is_up_to_date_whatever_the_tree() {
        let git = current_feature()
            .with_ancestor("fresh^{commit}", "refs/heads/feature")
            .with_status(" M f.txt\n");
        update_branch(&git, "origin", &pr("feature", None, 0), "feature", false, AGAIN).unwrap();
        assert!(!git.command_lines().join("\n").contains("merge --ff-only"));
    }

    /// Bug this prevents: `-f` (and a fast-forward, which treats ignored files as expendable too)
    /// silently replacing an ignored local file, say a `config/local.toml` the pull request
    /// starts tracking. Both moves leave it to git (`--no-overwrite-ignore`), and git's refusal
    /// is a usage error naming the file; nothing is reset with `reset --hard`.
    #[test]
    fn an_ignored_file_the_head_tracks_blocks_a_reset_and_a_fast_forward() {
        for (git, force) in [(diverged_feature(), true), (current_feature(), false)] {
            let git = git.with_in_the_way(&["config/local.toml"]);
            let e = update_branch(&git, "origin", &pr("feature", None, 0), "feature", force, AGAIN)
                .unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains("config/local.toml"), "{e}");
            let lines = git.command_lines().join("\n");
            assert!(!lines.contains("reset --hard"), "{lines}");
        }
        // With nothing in the way, `-f` moves the branch onto the head.
        let git = diverged_feature();
        update_branch(&git, "origin", &pr("feature", None, 0), "feature", true, AGAIN).unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("checkout --no-overwrite-ignore -B feature fresh^{commit}"),
            "{lines}"
        );
    }

    /// Untracked files do not block a fast-forward, which refuses to overwrite one itself. They
    /// do block `-f`, which is about the branch's history and leaves the files being worked on
    /// to the user.
    #[test]
    fn untracked_files_block_a_reset_but_not_a_fast_forward() {
        let git = current_feature().with_status("?? scratch.txt\n");
        update_branch(&git, "origin", &pr("feature", None, 0), "feature", false, AGAIN).unwrap();
        assert!(
            git.command_lines()
                .join("\n")
                .contains("merge --ff-only --no-overwrite-ignore --end-of-options fresh^{commit}")
        );
        let git = diverged_feature().with_status("?? scratch.txt\n");
        let e = update_branch(&git, "origin", &pr("feature", None, 0), "feature", true, AGAIN)
            .unwrap_err();
        assert!(e.to_string().contains("untracked files"), "{e}");
        assert!(!git.command_lines().join("\n").contains("-B feature"), "nothing reset");
    }

    /// Bug this prevents: `-f` refusing an untracked file, or moving the branch with
    /// `checkout -B`, when the branch only lags the pull request's head: that is a fast-forward,
    /// which leaves untracked files alone, `-f` or not.
    #[test]
    fn force_fast_forwards_a_branch_that_only_lags() {
        let git = current_feature().with_status("?? scratch.txt\n");
        update_branch(&git, "origin", &pr("feature", None, 0), "feature", true, AGAIN).unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("merge --ff-only --no-overwrite-ignore --end-of-options fresh^{commit}"),
            "{lines}"
        );
        assert!(!lines.contains("-B feature"), "{lines}");
    }

    /// Bug this prevents: a refusal's "run it again" dropping the `-b`, `--detach` or `-f` the
    /// command was typed with, so the retry checked out another branch, or refused again.
    #[test]
    fn the_retry_carries_the_flags_typed() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let parse = |argv: &[&str]| <Harness as clap::Parser>::try_parse_from(argv).unwrap().args;
        let host = gitea_core::config::HostKey::parse("h").unwrap();
        let slug = RepoSlug::new("o", "r");
        let said = |argv: &[&str]| retry(&parse(argv), 5, &host, &slug).to_string();
        assert_eq!(said(&["x", "5"]), "gea pr checkout 5 --host h -R o/r");
        assert_eq!(
            said(&["x", "5", "-b", "my$work", "-f"]),
            "gea pr checkout 5 --host h -R o/r -b 'my$work' -f"
        );
        assert_eq!(said(&["x", "5", "--detach"]), "gea pr checkout 5 --host h -R o/r --detach");
    }

    /// Bug this prevents: `pr checkout 42 --worktree ../review` switching this checkout to the
    /// pull request's branch first, then adding the worktree: the point of `--worktree` is to
    /// leave this checkout as it is. The branch's ref is updated and the worktree made from it;
    /// nothing here is checked out.
    #[test]
    fn a_worktree_checkout_leaves_this_checkout_alone() {
        let git = gitea_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}");
        let placed = into_worktree(
            &git,
            "origin",
            &pr("feature", None, 0),
            "feature",
            false,
            AGAIN,
            "../review",
        )
        .unwrap();
        assert_eq!(placed, Placed::Branch);
        let lines = git.command_lines();
        // On the branch, not detached at its tip: the branch is free, and the push configuration
        // `track` writes is for the branch the worktree is on.
        assert!(
            lines.iter().any(|l| l == "worktree add --end-of-options ../review feature"),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l.starts_with("checkout")), "{lines:?}");
    }

    /// Bug this prevents: `--worktree` at a path already taken moving the branch to the pull
    /// request's head and only then failing in `git worktree add`. A path that is there and not
    /// an empty directory is refused before anything moves; a `worktree add` that fails anyway
    /// says the branch moved, and how to put it back.
    #[test]
    fn a_worktree_path_already_taken_moves_nothing() {
        let taken = tempfile::tempdir().unwrap();
        std::fs::write(taken.path().join("file"), "x").unwrap();
        let path = taken.path().to_str().unwrap();
        let git = gitea_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}");
        let e =
            into_worktree(&git, "origin", &pr("feature", None, 0), "feature", false, AGAIN, path)
                .expect_err("taken");
        assert!(e.to_string().contains("already"), "{e}");
        assert!(
            !git.command_lines()
                .iter()
                .any(|l| l.starts_with("update-ref") || l.starts_with("fetch")),
            "{:?}",
            git.command_lines()
        );

        let refused = gitea_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_local_branch("feature", "0ld", None)
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}")
            .with_ancestor("refs/heads/feature", "fresh^{commit}")
            .with_response(gitea_core::context::git::GitOutput::success()) // fetch
            .with_response(gitea_core::context::git::GitOutput::success()) // update-ref
            .with_response(gitea_core::context::git::GitOutput::failure(
                128,
                "fatal: could not create",
            ));
        let e = into_worktree(
            &refused,
            "origin",
            &pr("feature", None, 0),
            "feature",
            false,
            AGAIN,
            "../new",
        )
        .expect_err("worktree add failed");
        let said = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(said.contains("git update-ref refs/heads/feature 0ld"), "{said}");
    }

    /// The same when the branch is checked out in another worktree of this clone: git would
    /// refuse a second checkout of it, and moving its ref would move that worktree.
    #[test]
    fn a_worktree_of_a_branch_checked_out_elsewhere_is_detached_at_the_head() {
        let git = gitea_core::context::git::FakeGit::repo()
            .with_branch("main")
            .with_worktree_branch("feature")
            .with_advertised("refs/pull/42/head", "fresh")
            .with_rev("fresh^{commit}");
        let placed = into_worktree(
            &git,
            "origin",
            &pr("feature", None, 0),
            "feature",
            false,
            AGAIN,
            "../review",
        )
        .unwrap();
        assert_eq!(placed, Placed::Detached("/fake/feature".into()));
        let lines = git.command_lines();
        assert!(
            lines
                .iter()
                .any(|l| l == "worktree add --detach --end-of-options ../review fresh^{commit}"),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|l| l.starts_with("fetch") && l.contains(":feature")),
            "{lines:?}"
        );
    }

    /// Bug this prevents: "because feature is checked out in a work tree already", when a
    /// rebase or bisect in some worktree was what held it, and with no word of which worktree.
    /// The note covers all three and names the worktree.
    #[test]
    fn a_detached_worktree_says_where_the_branch_is_in_use() {
        let said = placed_note(42, "../review", "feature", &Placed::Detached("/w/one".into()));
        assert!(said.contains("detached at the pull request's head"), "{said}");
        assert!(said.contains("feature is in use in the worktree at /w/one"), "{said}");
        assert!(said.contains("checked out, or held by a rebase or bisect"), "{said}");
        assert_eq!(
            placed_note(42, "../review", "feature", &Placed::Branch),
            "worktree for #42 at ../review"
        );
    }

    /// Bug this prevents: `pr checkout 42 --worktree ../review` on the pull request's own branch
    /// fast-forwarding (or with `-f`, resetting) this checkout, or refusing over the edits in it.
    /// This checkout is left alone, edits and all: the worktree is made at the pull request's
    /// head, detached, because the branch is checked out here.
    #[test]
    fn a_worktree_of_the_branch_checked_out_here_is_detached_at_the_head() {
        for force in [false, true] {
            let git = current_feature().with_status(" M f.txt\n");
            let placed = into_worktree(
                &git,
                "origin",
                &pr("feature", None, 0),
                "feature",
                force,
                AGAIN,
                "../review",
            )
            .unwrap();
            assert!(matches!(placed, Placed::Detached(_)), "{placed:?}");
            let lines = git.command_lines();
            assert!(
                lines.iter().any(|l| l == "worktree add --detach --end-of-options ../review fresh^{commit}"),
                "{lines:?}"
            );
            assert!(
                !lines.iter().any(|l| l.starts_with("checkout") || l.starts_with("merge")),
                "this checkout is not moved: {lines:?}"
            );
        }
    }
}
