//! `gea pr backport` — cherry-pick a merged pull request onto other branches and open a pull
//! request for each.
//!
//! What gets picked is what the merge left on the base branch ([`landed_commits`], a port of
//! `gt`'s): the commits a merge commit merged; for a squash, the one commit; for a rebase or
//! fast-forward merge, the run of the pull request's commits that landed, matched by author,
//! author date and subject, which a rebase keeps.
//!
//! For each `--to`: the target is fetched, a branch (`backport-<N>-<target>`, or `--branch`) is
//! started from it, the commits are cherry-picked with `-x`, the branch is pushed to the base
//! repository's remote, and a pull request "<title> (backport of #N to <target>)" is opened with
//! the original's labels and milestone (or `-m`).
//!
//! A conflict undoes that target (abort, back to the starting branch, temporary branch deleted)
//! and carries on with the next; the command exits 1 at the end. With `--keep` it stops on the
//! backport branch instead, with the cherry-pick in progress, and `gea pr backport --continue`
//! finishes it once the conflicts are resolved: the backport's state is kept in the branch's git
//! config (`branch.<name>.gea-backport*`). Every other exit path returns to the branch the
//! command started on.

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::config::HostKey;
use gitea_core::context::git::{Checkout, FetchSpec, GitCtx, PushSpec};
use gitea_core::error::{StepFailure, TargetsPhase};
use gitea_core::types::RepoSlug;
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::{CreatePullRequestOption, PullRequest};

use super::common;
use crate::args::{PrSelector, RefName, YesArg};
use crate::cmd::support::interact::Action;
use crate::cmd::support::resolve::IdFallback;
use crate::cmd::support::{self, Emit, usage};
use crate::global::GlobalOpts;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

/// `branch.<name>.<key>`: the pull request a backport branch is for, and where it goes.
const KEY_NUMBER: &str = "gea-backport";
const KEY_TARGET: &str = "gea-backport-target";
const KEY_ONTO: &str = "gea-backport-onto";
const KEY_FROM: &str = "gea-backport-from";

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Cherry-pick a merged pull request onto other branches, and open a pull request for each.

The commits the merge left on the base branch are cherry-picked (with -x) onto a new
branch started from each --to branch, pushed to the base repository's remote, and
opened as \"<title> (backport of #N to <branch>)\" with the original's labels.

A conflict undoes that backport and moves on to the next --to; the command then
exits 1. With --keep it stops on the backport branch instead: resolve the conflicts,
git add them, git cherry-pick --continue, then gea pr backport --continue.

  gea pr backport 42 --to release/1.2
  gea pr backport 42 --to release/1.1 --to release/1.2 --yes
  gea pr backport 42 --to release/1.2 --keep
  gea pr backport --continue")]
pub struct Args {
    /// The merged pull request: number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Branch to backport to. Repeatable; required unless --continue
    #[arg(long = "to", value_name = "BRANCH")]
    pub to: Vec<RefName>,

    /// Local branch to cherry-pick onto (default: backport-<N>-<BRANCH>); only with one --to
    #[arg(long, value_name = "NAME")]
    pub branch: Option<RefName>,

    /// Milestone of the new pull requests, by title (default: the original's)
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// Stop at a conflict to resolve it, instead of undoing that backport
    #[arg(long)]
    pub keep: bool,

    /// Push the checked-out backport branch after resolving its conflicts, and open its pull
    /// request
    #[arg(long = "continue", id = "resume", conflicts_with_all = ["pr", "to", "branch", "keep"])]
    pub resume: bool,

    #[command(flatten)]
    pub yes: YesArg,
}

impl Args {
    /// Refuse what the command line alone contradicts, before the runtime.
    pub fn check(&self) -> Result<()> {
        if self.to.is_empty() && !self.resume {
            return Err(support::missing("--to", "the branch to backport to"));
        }
        if self.branch.is_some() && self.to.len() > 1 {
            return Err(usage("--branch names one branch, so it takes exactly one --to"));
        }
        Ok(())
    }
}

/// What one `--to` came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The commits are on the backport branch, which the caller pushes.
    Picked,
    /// The target already has the change; nothing was left behind.
    AlreadyThere,
    /// The cherry-pick stopped at conflicts in `files`; `kept` says whether it is still in
    /// progress on `branch`.
    Conflict { branch: String, files: Vec<String>, kept: bool },
}

/// Returns to the branch the command started on when dropped, unless disarmed (`--keep` leaves
/// the user on the backport branch on purpose). A cherry-pick still in progress is aborted first.
struct Return<'a> {
    git: &'a dyn GitCtx,
    from: String,
    armed: bool,
}

impl Drop for Return<'_> {
    fn drop(&mut self) {
        if self.armed {
            if picking(self.git) {
                let _ = self.git.try_run(&["cherry-pick", "--abort"]);
            }
            let _ = self.git.try_checkout(&Checkout::Rev(self.from.clone()));
        }
    }
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    gitea_core::context::require_git_repo(rt.git())?;
    let git = rt.git();
    if picking(git) {
        // Before the pull request is read: the repository is the one this command resolves.
        let resume = gitea_core::error::render::command(
            "pr backport --continue",
            Some(&rt.host().to_string()),
            rt.repo(globals).ok().map(|ctx| &ctx.slug),
        );
        return Err(usage(format!(
            "a cherry-pick is in progress; finish it with `git cherry-pick --continue` (then \
             `{resume}`) or drop it with `git cherry-pick --abort`"
        )));
    }
    let api = support::api(rt);
    if args.resume {
        let opened = resume(rt, globals, &api, args).await?;
        let url = defang_line(&opened.html_url);
        return emit.one_text(&opened, |_| format!("{url}\n"));
    }
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let pr = &found.pr;
    let n = pr.number.get();
    if !pr.merged || pr.merge_commit_sha.is_empty() {
        return Err(usage(format!("#{n} is not merged, so there is nothing to backport yet")));
    }
    // Only tracked changes are in the way of a checkout; untracked files are left alone.
    if !git.tracked_clean()? {
        return Err(usage("the working tree has changes; commit or stash them before a backport"));
    }
    let remote = remote_of(rt, &found.slug)?;
    let base = pr.base.as_ref().map(|b| b.r#ref.clone()).unwrap_or_default();
    fetch_tip(git, &remote, &format!("refs/heads/{base}"))?;
    let head = fetch_tip(git, &remote, &format!("refs/pull/{n}/head"))?;
    let picks = landed_commits(git, &pr.merge_commit_sha, &pr.merge_base, &head)?;
    let targets: Vec<String> = args.to.iter().map(|t| t.as_str().to_owned()).collect();
    support::confirm(
        args.yes,
        Action::Fragment(&format!(
            "backport #{n} to {} and push the branches to {remote}",
            targets.join(", ")
        )),
    )?;
    let milestone = milestone(&api, &found.slug, args, pr).await?;
    let at = Opening { api: &api, slug: &found.slug, git, remote: &remote, pr, milestone };

    let from = starting_point(git)?;
    // What finishes a kept backport, reaching this pull request's repository from anywhere.
    let resume = found.command(rt.host(), "pr backport --continue");
    let mut opened = Vec::new();
    let mut failed = Vec::new();
    for (i, to) in targets.iter().enumerate() {
        let branch =
            args.branch.as_ref().map_or_else(|| default_branch(n, to), |b| b.as_str().to_owned());
        let job = Job {
            git,
            remote: &remote,
            number: n,
            picks: &picks,
            to,
            branch: &branch,
            resume: &resume,
        };
        let mut back = Return { git, from: from.clone(), armed: true };
        match job.pick(&from, args.keep) {
            Ok(Outcome::Picked) => {
                drop(back);
                match finish(&at, to, &branch).await {
                    Ok(made) => opened.push(made),
                    Err(e) if gitea_core::dry_run::withheld(&e) => return Err(e),
                    Err(e) => failed.push((to.clone(), StepFailure::new(e.to_string(), &e))),
                }
            }
            Ok(Outcome::AlreadyThere) => {
                support::note(
                    rt.term(),
                    &defang_line(&format!("#{n} is already on {to}; skipped")),
                );
            }
            Ok(Outcome::Conflict { branch, files, kept }) => {
                let said = conflict(to, &branch, &files, kept.then_some(resume.as_str()));
                if kept {
                    // Stopped on purpose: what was opened is still shown, and the targets not
                    // reached are named, before the conflict ends the command (exit 1).
                    back.armed = false;
                    show_opened(emit, &opened)?;
                    let again = Again { n, host: rt.host(), slug: &found.slug, args };
                    return Err(kept_conflict(&again, said, &failed, &targets[i + 1..]));
                }
                failed.push((to.clone(), conflicted(said)));
            }
            Err(e) if gitea_core::dry_run::withheld(&e) => return Err(e),
            Err(e) => failed.push((to.clone(), StepFailure::new(e.to_string(), &e))),
        }
    }
    report(emit, &opened, failed, targets.len())
}

/// The created pull requests: their URLs, or the documents under `--json`.
fn show_opened(emit: &mut Emit, opened: &[PullRequest]) -> Result<()> {
    if emit.machine() {
        return emit.json(&opened);
    }
    let urls: String = opened.iter().map(|p| format!("{}\n", defang_line(&p.html_url))).collect();
    emit.text(&urls)
}

/// The error a conflict kept with `--keep` ends the command with: a partial success (exit 1)
/// naming the conflict, the targets that failed before it, and those never attempted.
fn kept_conflict(
    again: &Again<'_>,
    said: String,
    failed: &[(String, StepFailure)],
    skipped: &[String],
) -> Error {
    let n = again.n;
    let mut message = said;
    for (to, why) in failed {
        message.push_str(&format!("; {to} failed: {}", why.reason));
    }
    if !skipped.is_empty() {
        message.push_str(&format!(
            "; not attempted: {} (backport them afterwards with `{}`)",
            skipped.join(", "),
            again.command(skipped)
        ));
    }
    Error::new(ErrorKind::StateConflict {
        resource: Some(format!("backport of #{n}")),
        state: Some("stopped at a conflict".to_owned()),
        server_message: defang_line(&message),
    })
}

/// The command that backports the targets a kept conflict never reached: the same pull request,
/// with the `-m` and `--keep` this run was given, and the `--host` and `-R` that reach its
/// repository from where the command runs (a pull request named by URL, or with `-R`, can live
/// in another), every value shell-quoted.
struct Again<'a> {
    n: i64,
    /// The instance, as saved, which the command names with `--host`.
    host: &'a HostKey,
    /// The pull request's repository, which the command names with `-R`.
    slug: &'a RepoSlug,
    args: &'a Args,
}

impl Again<'_> {
    fn command(&self, targets: &[String]) -> String {
        let quote = gitea_core::dry_run::shell_word;
        let mut words = vec![format!("pr backport {}", self.n)];
        words.extend(targets.iter().map(|t| format!("--to {}", quote(t))));
        if let Some(m) = &self.args.milestone {
            words.push(format!("-m {}", quote(m)));
        }
        if self.args.keep {
            words.push("--keep".to_owned());
        }
        gitea_core::error::render::command(
            &words.join(" "),
            Some(&self.host.to_string()),
            Some(self.slug),
        )
    }
}

/// The created pull requests, then exit 1 naming every target that failed.
fn report(
    emit: &mut Emit,
    opened: &[PullRequest],
    failed: Vec<(String, StepFailure)>,
    total: usize,
) -> Result<()> {
    show_opened(emit, opened)?;
    if failed.is_empty() {
        return Ok(());
    }
    if total == 1 {
        let why = failed.into_iter().map(|(_, why)| why.reason).collect::<Vec<_>>().join("; ");
        return Err(Error::new(ErrorKind::StateConflict {
            resource: Some("backport".to_owned()),
            state: None,
            server_message: why,
        }));
    }
    Err(Error::new(ErrorKind::TargetsFailed {
        phase: TargetsPhase::Act,
        failed,
        total,
        retry: None,
    }))
}

/// A conflict that undid its backport, as a failed target: no request failed, and it exits 1
/// with the others.
fn conflicted(said: String) -> StepFailure {
    StepFailure { reason: said, request: None, hint: None, exit: 1 }
}

/// The base repository's remote in this clone, which the backports are fetched from and pushed to.
fn remote_of(rt: &Runtime, slug: &RepoSlug) -> Result<String> {
    crate::cmd::repo::remote_for(rt, slug)?.ok_or_else(|| {
        usage(format!(
            "no git remote in this checkout points at {slug}; add one with `git remote add \
             upstream <url>`"
        ))
    })
}

/// The branch the command runs on, or the commit when HEAD is detached.
fn starting_point(git: &dyn GitCtx) -> Result<String> {
    match git.current_branch()? {
        Some(branch) => Ok(branch),
        None => git.stdout_of(&["rev-parse", "--verify", "HEAD^{commit}"]),
    }
}

/// `backport-<N>-<target>`, with the target's `/` as `-`.
fn default_branch(n: i64, to: &str) -> String {
    format!("backport-{n}-{}", to.replace('/', "-"))
}

/// `-m`, or the original's milestone.
async fn milestone(
    api: &Api,
    slug: &RepoSlug,
    args: &Args,
    pr: &PullRequest,
) -> Result<Option<i64>> {
    match &args.milestone {
        Some(title) => support::resolve::milestone_id(api, slug, title, IdFallback::Accept)
            .await
            .map(|id| Some(id.get())),
        None => Ok(pr.milestone.as_ref().map(|m| m.id.get())),
    }
}

/// What `refname` is at on `remote` (`ls-remote`), fetched into this clone. Named by id rather
/// than through `FETCH_HEAD`, which a dry run's fetch does not write.
fn fetch_tip(git: &dyn GitCtx, remote: &str, refname: &str) -> Result<String> {
    let id = git
        .ls_remote_ref(remote, refname)?
        .ok_or_else(|| usage(format!("{remote} has no {refname}")))?;
    git.fetch(&FetchSpec::new(remote).with_refspec(refname).quiet())?;
    Ok(id)
}

/// Whether a cherry-pick is stopped in this clone.
fn picking(git: &dyn GitCtx) -> bool {
    git.rev_exists("CHERRY_PICK_HEAD").unwrap_or(false)
}

/// One `--to`.
struct Job<'a> {
    git: &'a dyn GitCtx,
    remote: &'a str,
    number: i64,
    picks: &'a [String],
    to: &'a str,
    branch: &'a str,
    /// `gea pr backport --continue`, with the `--host` and `-R` that reach the pull request.
    resume: &'a str,
}

impl Job<'_> {
    /// Start the backport branch from the target and cherry-pick onto it.
    fn pick(&self, from: &str, keep: bool) -> Result<Outcome> {
        let git = self.git;
        let branch = self.branch;
        if git.rev_exists(&format!("refs/heads/{branch}"))? {
            return Err(usage(format!(
                "branch {branch} already exists; choose another with --branch, or finish its \
                 backport with `{}` on it",
                self.resume
            )));
        }
        let onto = fetch_tip(git, self.remote, &format!("refs/heads/{}", self.to))?;
        let last = self.picks.last().map_or("", String::as_str);
        if git.is_ancestor(last, &onto)? {
            return Ok(Outcome::AlreadyThere);
        }
        git.create_branch(branch, Some(&onto), false)?;
        git.checkout(&Checkout::Rev(branch.to_owned()))?;
        for (key, value) in [
            (KEY_NUMBER, self.number.to_string()),
            (KEY_TARGET, self.to.to_owned()),
            (KEY_ONTO, onto.clone()),
            (KEY_FROM, from.to_owned()),
        ] {
            git.config_set_local(&format!("branch.{branch}.{key}"), &value)?;
        }
        let mut argv = vec!["cherry-pick", "-x", "--allow-empty"];
        argv.extend(self.picks.iter().map(String::as_str));
        let mut out = git.try_run(&argv)?;
        while !out.ok {
            if !picking(git) {
                self.undo(from);
                return Err(usage(format!(
                    "could not cherry-pick to {}: {}",
                    self.to,
                    out.stderr.trim()
                )));
            }
            // A commit whose change the target already has stops the pick with nothing to commit.
            if empty_pick(git) {
                out = git.try_run(&["cherry-pick", "--skip"])?;
                continue;
            }
            let files = git
                .stdout_of(&["diff", "--name-only", "--diff-filter=U"])
                .map(|f| f.lines().map(str::to_owned).collect())
                .unwrap_or_default();
            if !keep {
                self.undo(from);
            }
            return Ok(Outcome::Conflict { branch: branch.to_owned(), files, kept: keep });
        }
        let added =
            git.stdout_of(&["rev-list", "--max-count=1", &format!("{onto}..refs/heads/{branch}")])?;
        if added.is_empty() {
            self.undo(from);
            return Ok(Outcome::AlreadyThere);
        }
        Ok(Outcome::Picked)
    }

    /// Abort the cherry-pick, go back to `from`, and delete the backport branch.
    fn undo(&self, from: &str) {
        let git = self.git;
        if picking(git) {
            let _ = git.try_run(&["cherry-pick", "--abort"]);
        }
        let _ = git.try_checkout(&Checkout::Rev(from.to_owned()));
        let _ = git.delete_branch(self.branch, true);
    }
}

/// Whether the stopped cherry-pick has no conflicts and nothing to commit.
fn empty_pick(git: &dyn GitCtx) -> bool {
    let unmerged = git.stdout_of(&["diff", "--name-only", "--diff-filter=U"]);
    matches!(unmerged.as_deref(), Ok(""))
        && git.succeeds(&["diff", "--cached", "--quiet", "HEAD"]).unwrap_or(false)
}

/// The message for a conflict on `to`: kept, with the command that resumes the backport
/// (`kept`), or undone.
fn conflict(to: &str, branch: &str, files: &[String], kept: Option<&str>) -> String {
    let files = if files.is_empty() { String::new() } else { format!(" in {}", files.join(", ")) };
    let said = if let Some(resume) = kept {
        format!(
            "cherry-picking to {to} conflicts{files}; resolve the conflicts on {branch}, `git add` \
             them, `git cherry-pick --continue`, then `{resume}`"
        )
    } else {
        format!(
            "cherry-picking to {to} conflicts{files}; that backport was undone. Run again with \
             --keep to resolve the conflicts yourself"
        )
    };
    defang_line(&said)
}

/// Where the backport pull requests are opened, and what they carry over from the original.
struct Opening<'a> {
    api: &'a Api,
    slug: &'a RepoSlug,
    git: &'a dyn GitCtx,
    remote: &'a str,
    pr: &'a PullRequest,
    milestone: Option<i64>,
}

/// Push the backport branch and open its pull request; then forget the backport's state.
async fn finish(at: &Opening<'_>, to: &str, branch: &str) -> Result<PullRequest> {
    let Opening { api, slug, git, remote, pr, milestone } = *at;
    git.push_or_fail(
        &PushSpec::new(remote)
            .with_refspec(format!("refs/heads/{branch}:refs/heads/{branch}"))
            .setting_upstream(true),
    )?;
    let n = pr.number.get();
    let body = CreatePullRequestOption {
        title: Some(format!("{} (backport of #{n} to {to})", pr.title)),
        body: Some(format!("Backport of #{n} to {to}.\n\n{}", pr.body).trim_end().to_owned()),
        base: Some(to.to_owned()),
        head: Some(branch.to_owned()),
        labels: (!pr.labels.is_empty()).then(|| pr.labels.iter().map(|l| l.id.get()).collect()),
        milestone,
        ..CreatePullRequestOption::default()
    };
    let opened = api.repo().create_pull_request(&slug.owner, &slug.name, &body).await?;
    for key in [KEY_NUMBER, KEY_TARGET, KEY_ONTO, KEY_FROM] {
        let _ = git.config_unset_local(&format!("branch.{branch}.{key}"));
    }
    Ok(opened)
}

/// `--continue`: on the branch `--keep` left, once its cherry-pick is finished.
async fn resume(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &Args) -> Result<PullRequest> {
    let git = rt.git();
    let not_one = || {
        usage(
            "`gea pr backport --continue` runs on the backport branch `gea pr backport --keep` \
             left, and this is not one",
        )
    };
    let branch = git.current_branch()?.ok_or_else(not_one)?;
    let get = |key: &str| git.config_get(&format!("branch.{branch}.{key}")).ok().flatten();
    let number: i64 = get(KEY_NUMBER).and_then(|n| n.parse().ok()).ok_or_else(not_one)?;
    let (Some(to), Some(onto)) = (get(KEY_TARGET), get(KEY_ONTO)) else { return Err(not_one()) };
    let from = get(KEY_FROM);
    let added =
        git.stdout_of(&["rev-list", "--max-count=1", &format!("{onto}..refs/heads/{branch}")])?;
    if added.is_empty() {
        return Err(usage(format!("{branch} has no commits beyond {to}; nothing to backport")));
    }
    let selector: PrSelector = number.to_string().parse().map_err(|_| not_one())?;
    let found = common::find(rt, globals, api, Some(&selector)).await?;
    let remote = remote_of(rt, &found.slug)?;
    support::confirm(
        args.yes,
        Action::Fragment(&format!("push {branch} to {remote} and open its pull request")),
    )?;
    let milestone = milestone(api, &found.slug, args, &found.pr).await?;
    let at = Opening { api, slug: &found.slug, git, remote: &remote, pr: &found.pr, milestone };
    let opened = finish(&at, &to, &branch).await?;
    if let Some(from) = from {
        let _ = git.try_checkout(&Checkout::Rev(from));
    }
    Ok(opened)
}

/// Oldest first, the commits merging the pull request (head `head`, started from `merge_base`)
/// left on the base branch, ending at `merge`. A port of `gt`'s `landedCommits`.
pub fn landed_commits(
    git: &dyn GitCtx,
    merge: &str,
    merge_base: &str,
    head: &str,
) -> Result<Vec<String>> {
    let parents = git.stdout_of(&["rev-list", "--parents", "--max-count=1", merge])?;
    if parents.split_whitespace().count() > 2 {
        let merged = git.stdout_of(&[
            "rev-list",
            "--reverse",
            "--no-merges",
            &format!("{merge}^1..{merge}"),
        ])?;
        let commits: Vec<String> = merged.lines().map(str::to_owned).collect();
        if commits.is_empty() {
            return Err(usage(format!(
                "could not list the commits the merge commit {merge} merged"
            )));
        }
        return Ok(commits);
    }
    let just_merge = || Ok(vec![merge.to_owned()]);
    if merge_base.is_empty() {
        return just_merge();
    }
    let pulled = authored(git, &["--no-merges", &format!("{merge_base}..{head}")])?;
    if pulled.len() < 2 {
        return just_merge();
    }
    let max = format!("--max-count={}", pulled.len());
    let landed = authored(git, &["--first-parent", &max, merge])?;
    // A rebase drops the commits whose changes the base branch already has, so the run can lack
    // some of the pull request's commits: walk both backwards, matching by author and subject.
    let mut commits = Vec::new();
    let mut next = pulled.len();
    for (commit, who) in landed.iter().rev() {
        while next > 0 && pulled[next - 1].1 != *who {
            next -= 1;
        }
        if next == 0 {
            break;
        }
        commits.push(commit.clone());
        next -= 1;
    }
    if commits.is_empty() {
        return just_merge();
    }
    commits.reverse();
    Ok(commits)
}

/// Commits oldest first, each with its author, author date and subject, which a rebase keeps and
/// a squash does not.
///
/// A failed `rev-list` is an error, not an empty list: read as none, a rebase-merged pull
/// request would be backported as its last commit alone. It usually means a shallow clone lacks
/// the history, so the error says how to fetch it.
fn authored(git: &dyn GitCtx, args: &[&str]) -> Result<Vec<(String, String)>> {
    let mut argv = vec!["rev-list", "--reverse", "--format=%an <%ae> %at %s"];
    argv.extend_from_slice(args);
    let out = git.stdout_of(&argv).map_err(|e| {
        e.with_hint(
            "could not list the commits the pull request landed; in a shallow clone, fetch the \
             history first with `git fetch --unshallow`, then run the backport again",
        )
    })?;
    let mut commits: Vec<(String, String)> = Vec::new();
    for line in out.lines() {
        if let Some(commit) = line.strip_prefix("commit ") {
            commits.push((commit.to_owned(), String::new()));
        } else if let Some(last) = commits.last_mut() {
            line.clone_into(&mut last.1);
        }
    }
    Ok(commits)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::context::git::{FakeGit, GitOutput};
    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing;

    fn out(stdout: &str) -> GitOutput {
        GitOutput::success().with_stdout(stdout.to_owned())
    }

    fn fail() -> GitOutput {
        GitOutput::failure(1, "error: could not apply 1234567")
    }

    /// The three ways a pull request lands: a merge commit contributes what it merged; a
    /// rebase, the run of the pull request's commits matched by author and subject (one the
    /// base already had is dropped); a squash, itself.
    #[test]
    fn landed_commits_for_merge_squash_and_rebase_styles() {
        let merge = FakeGit::repo().with_response(out("M P1 P2")).with_response(out("c1\nc2"));
        assert_eq!(landed_commits(&merge, "M", "B", "H").unwrap(), ["c1", "c2"]);

        let squash = FakeGit::repo()
            .with_response(out("S P1"))
            .with_response(out("commit h1\nal 1 one\ncommit h2\nal 2 two"))
            .with_response(out("commit x\nbob 9 other\ncommit S\nal 3 squashed"));
        assert_eq!(landed_commits(&squash, "S", "B", "H").unwrap(), ["S"]);

        let rebase = FakeGit::repo()
            .with_response(out("r3 P"))
            .with_response(out("commit h1\nal 1 one\ncommit h2\nal 2 two\ncommit h3\nal 3 three"))
            .with_response(out(
                "commit x\nbob 9 other\ncommit r1\nal 1 one\ncommit r3\nal 3 three",
            ));
        assert_eq!(landed_commits(&rebase, "r3", "B", "H").unwrap(), ["r1", "r3"]);

        // No merge base to compare with: the commit alone.
        let bare = FakeGit::repo().with_response(out("S P1"));
        assert_eq!(landed_commits(&bare, "S", "", "H").unwrap(), ["S"]);
    }

    /// Bug this prevents: a `rev-list` that failed (a shallow clone without the merge base) read
    /// as no commits, so a rebase-merged pull request was backported as its last commit alone,
    /// silently dropping the rest. The failure is returned, with how to fetch the history.
    #[test]
    fn a_failed_commit_walk_is_refused_with_how_to_fetch_history() {
        let shallow = GitOutput::failure(128, "fatal: bad revision 'B..H'");
        for walks in
            [vec![shallow.clone()], vec![out("commit h1\nal 1 one\ncommit h2\nal 2 two"), shallow]]
        {
            let mut git = FakeGit::repo().with_response(out("r3 P"));
            for w in walks {
                git = git.with_response(w);
            }
            let e = landed_commits(&git, "r3", "B", "H").expect_err("the walk failed");
            let said =
                gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
            assert!(said.contains("git fetch --unshallow"), "{said}");
        }
    }

    fn job<'a>(git: &'a FakeGit, picks: &'a [String]) -> Job<'a> {
        Job {
            git,
            remote: "origin",
            number: 42,
            picks,
            to: "release/1",
            branch: "backport-42-release-1",
            resume: "gea pr backport --continue --host h -R o/r",
        }
    }

    /// A target whose cherry-pick stops at a conflict, on a fresh clone.
    fn conflicting() -> FakeGit {
        FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("CHERRY_PICK_HEAD")
            .with_response(GitOutput::success()) // fetch
            .with_response(GitOutput::success()) // branch
            .with_response(GitOutput::success()) // checkout
            .with_response(fail()) // cherry-pick
            .with_response(out("a.txt")) // unmerged files: not an empty pick
            .with_response(out("a.txt")) // the files, for the message
    }

    #[test]
    fn a_conflict_without_keep_aborts_and_continues_with_the_next_target() {
        let picks = vec!["c1".to_owned()];
        let git = conflicting();
        let outcome = job(&git, &picks).pick("main", false).unwrap();
        assert_eq!(
            outcome,
            Outcome::Conflict {
                branch: "backport-42-release-1".to_owned(),
                files: vec!["a.txt".to_owned()],
                kept: false
            }
        );
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("cherry-pick --abort"), "{lines}");
        assert!(lines.contains("checkout --no-overwrite-ignore main"), "{lines}");
        assert!(lines.contains("branch -D backport-42-release-1"), "{lines}");

        // The next target is a clone that takes the pick cleanly.
        let clean = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/release/2", "onto2")
            .with_response(GitOutput::success()) // fetch
            .with_response(GitOutput::success()) // branch
            .with_response(GitOutput::success()) // checkout
            .with_response(GitOutput::success()) // cherry-pick
            .with_response(out("new")); // rev-list: a commit was added
        let next = Job { to: "release/2", branch: "backport-42-release-2", ..job(&clean, &picks) };
        assert_eq!(next.pick("main", false).unwrap(), Outcome::Picked);
        let lines = clean.command_lines().join("\n");
        assert!(lines.contains("cherry-pick -x --allow-empty c1"), "{lines}");
        assert!(lines.contains("branch backport-42-release-2 onto2"), "{lines}");
    }

    #[test]
    fn keep_stops_on_the_backport_branch() {
        let picks = vec!["c1".to_owned()];
        let git = conflicting();
        let outcome = job(&git, &picks).pick("main", true).unwrap();
        assert!(matches!(outcome, Outcome::Conflict { kept: true, .. }));
        let lines = git.command_lines().join("\n");
        assert!(!lines.contains("cherry-pick --abort") && !lines.contains("branch -D"), "{lines}");
        // The state `--continue` reads is recorded on the branch.
        assert!(lines.contains("branch.backport-42-release-1.gea-backport 42"), "{lines}");
        let resume = "gea pr backport --continue --host h -R o/r";
        assert!(conflict("release/1", "b", &[], Some(resume)).contains(resume));
    }

    /// A conflict kept with `--keep` is a partial success: exit 1 (not a usage error), naming
    /// what failed before it and the targets it never reached.
    #[test]
    fn a_kept_conflict_names_the_skipped_targets_and_exits_one() {
        let failed = vec![("release/0".to_owned(), conflicted("push refused".to_owned()))];
        let skipped = vec!["release/2".to_owned(), "release/3".to_owned()];
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let argv = ["x", "42", "--to", "release/1", "-m", "v 1.0", "--keep"];
        let args = <Harness as clap::Parser>::try_parse_from(argv).unwrap().args;
        let host = gitea_core::config::HostKey::parse("git.work.example").unwrap();
        let slug = RepoSlug::new("o", "r");
        let again = Again { n: 42, host: &host, slug: &slug, args: &args };
        let said = "cherry-picking to release/1 conflicts".to_owned();
        let e = kept_conflict(&again, said, &failed, &skipped);
        assert_eq!(e.exit_code(), 1);
        let said = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(said.contains("release/0 failed: push refused"), "{said}");
        assert!(said.contains("not attempted: release/2, release/3"), "{said}");
        assert!(
            said.contains(
                "gea pr backport 42 --to release/2 --to release/3 -m 'v 1.0' --keep \
                 --host git.work.example -R o/r"
            ),
            "{said}"
        );
    }

    #[test]
    fn starting_branch_is_restored_after_a_failure() {
        let git = FakeGit::repo();
        drop(Return { git: &git, from: "main".to_owned(), armed: true });
        assert!(
            git.command_lines().iter().any(|l| l == "checkout --no-overwrite-ignore main"),
            "{:?}",
            git.command_lines()
        );
        let git = FakeGit::repo();
        drop(Return { git: &git, from: "main".to_owned(), armed: false });
        assert!(git.command_lines().is_empty(), "disarmed by --keep");
    }

    const MERGED: &str = r#"{"number":42,"title":"Fix it","body":"why","state":"closed","merged":true,"merge_commit_sha":"m1","merge_base":"b1","html_url":"https://forge.test/o/r/pulls/42","labels":[{"id":7,"name":"bug"}],"head":{"ref":"fix","sha":"h1"},"base":{"ref":"main","sha":"b"}}"#;

    fn server() -> Arc<gitea_core::http::FakeTransport> {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, MERGED),
        );
        Arc::new(testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/pulls",
            Canned::json(
                201,
                r#"{"number":43,"title":"t","html_url":"https://forge.test/o/r/pulls/43"}"#,
            ),
        ))
    }

    fn on_kept_branch() -> FakeGit {
        FakeGit::repo()
            .with_branch("backport-42-release-1")
            .with_remote("origin", "https://forge.test/o/r.git")
            .with_config("branch.backport-42-release-1.gea-backport", "42")
            .with_config("branch.backport-42-release-1.gea-backport-target", "release/1")
            .with_config("branch.backport-42-release-1.gea-backport-onto", "onto")
            .with_config("branch.backport-42-release-1.gea-backport-from", "main")
            .with_response(out("picked")) // rev-list onto..branch
    }

    #[test]
    fn continue_reads_the_recorded_pr_and_opens_it() {
        let fake = server();
        let (result, printed) = testing::run_captured(
            &["pr", "backport", "--continue", "--yes"],
            fake.clone(),
            on_kept_branch,
        );
        result.unwrap();
        assert_eq!(printed, "https://forge.test/o/r/pulls/43\n");
        let sent = testing::body(&fake, "POST", "/api/v1/repos/o/r/pulls");
        assert_eq!(sent["title"], "Fix it (backport of #42 to release/1)");
        assert_eq!(sent["base"], "release/1");
        assert_eq!(sent["head"], "backport-42-release-1");
        assert_eq!(sent["labels"], serde_json::json!([7]));
    }

    #[test]
    fn unmerged_pr_is_refused() {
        let open = MERGED.replace(r#""merged":true"#, r#""merged":false"#);
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, open),
        ));
        let err = testing::run_argv(
            &["pr", "backport", "42", "--to", "release/1", "--yes"],
            fake.clone(),
            testing::checkout,
        )
        .expect_err("not merged");
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("not merged"), "{err}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls").is_empty());
    }

    #[test]
    fn branch_takes_one_target() {
        let fake = Arc::new(testing::transport());
        let argv = ["pr", "backport", "42", "--to", "a", "--to", "b", "--branch", "x"];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).expect_err("two --to");
        assert_eq!(err.exit_code(), 2);
        assert_eq!(fake.call_count(), 0);
    }

    /// A title is the author's text: the opened pull request's URL line is defanged, and so is a
    /// conflict naming a hostile file.
    #[test]
    fn hostile_file_names_are_defanged() {
        let said = conflict("release/1", "b", &["a\u{1b}]0;x\u{7}".to_owned()], None);
        assert!(!said.contains('\u{1b}'), "{said:?}");
    }
}
