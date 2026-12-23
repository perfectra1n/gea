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
//! Each backport is made in a worktree of its own (`git worktree add`, under the repository's git
//! directory at `gea/backport/<branch>`), never in the checkout the command runs in: a
//! cherry-pick has no `--no-overwrite-ignore`, and would replace an ignored file the picked
//! commits add. So the checkout's files, ignored ones and uncommitted changes included, are
//! never touched, and its branch never changes.
//!
//! A conflict undoes that target (pick aborted, worktree removed, branch deleted) and carries on
//! with the next; the command exits 1 at the end. With `--keep` it stops instead, leaving the
//! worktree with the cherry-pick in progress and naming its path, and `gea pr backport
//! --continue` (run in that worktree, or anywhere in the clone when one backport is kept)
//! finishes it once the conflicts are resolved: the backport's state is kept in the branch's git
//! config (`branch.<name>.gea-backport*`), the worktree's path, the pull request's repository and
//! instance with it, so `--continue` reaches the same pull request wherever the checkout's own
//! remotes point.

use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::config::HostKey;
use gitea_core::context::git::refname::{branch_name_problem, is_object_id};
use gitea_core::context::git::{GitCtx, PushSpec, could_not_reach};
use gitea_core::error::render::{self, Command};
use gitea_core::error::{StepFailure, TargetsPhase};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::IssueIndex;
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::{CreatePullRequestOption, PullRequest};

use super::common;
use crate::args::{PrSelector, RefName, YesArg};
use crate::cmd::support::interact::Action;
use crate::cmd::support::resolve::IdFallback;
use crate::cmd::support::{self, Emit, usage};
use crate::global::GlobalOpts;
use crate::output::table::{defang_line, defang_prose_line};
use crate::runtime::Runtime;

/// `branch.<name>.<key>`: the pull request a backport branch is for, and where it goes.
const KEY_NUMBER: &str = "gea-backport";
const KEY_TARGET: &str = "gea-backport-target";
const KEY_ONTO: &str = "gea-backport-onto";
/// The worktree the backport is made in, which `--continue` finishes in and then removes.
const KEY_WORKTREE: &str = "gea-backport-worktree";
/// The pull request's repository, `owner/name`, and its instance, as `hosts.toml` saves it.
/// Absent on a branch kept before they were recorded; `--continue` then reads the number in the
/// repository it resolves, as it did.
const KEY_REPO: &str = "gea-backport-repo";
const KEY_HOST: &str = "gea-backport-host";
/// Where the backport is in its life, a [`BackportState`].
const KEY_STATE: &str = "gea-backport-state";
/// The milestone `-m` named, by title, so a bare `--continue` keeps it.
const KEY_MILESTONE: &str = "gea-backport-milestone";
/// The commits to pick, space-separated: what `--continue` checks are all on the branch before it
/// pushes. Absent on a branch kept before they were recorded.
const KEY_PICKS: &str = "gea-backport-picks";
/// The picks gea passed over as empty (`cherry-pick --skip`: the target already has their
/// change), space-separated: present, though not picked.
const KEY_SKIPPED: &str = "gea-backport-skipped";
/// Every key above, which a finished backport forgets.
const KEYS: [&str; 10] = [
    KEY_NUMBER,
    KEY_TARGET,
    KEY_ONTO,
    KEY_WORKTREE,
    KEY_REPO,
    KEY_HOST,
    KEY_STATE,
    KEY_MILESTONE,
    KEY_PICKS,
    KEY_SKIPPED,
];

/// Where a backport is in its life, recorded as `branch.<name>.gea-backport-state` until its pull
/// request is open: what `--continue` may do with it when its worktree is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackportState {
    /// The worktree exists and its cherry-pick may be unfinished: the branch is not the
    /// backport yet.
    Picking,
    /// The cherry-pick is complete on the branch, which can be pushed as it is.
    Picked,
}

impl BackportState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Picking => "picking",
            Self::Picked => "picked",
        }
    }

    /// The state a config value names; `None` for anything else, which counts as not picked.
    fn parse(value: &str) -> Option<Self> {
        [Self::Picking, Self::Picked].into_iter().find(|s| s.as_str() == value)
    }

    /// `branch`'s recorded state.
    fn of(git: &dyn GitCtx, branch: &str) -> Result<Option<Self>> {
        Ok(git
            .config_get(&format!("branch.{branch}.{KEY_STATE}"))?
            .as_deref()
            .and_then(Self::parse))
    }

    /// Record `self` as `branch`'s state.
    fn record(self, git: &dyn GitCtx, branch: &str) -> Result<()> {
        git.config_set_local(&format!("branch.{branch}.{KEY_STATE}"), self.as_str())
    }
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Cherry-pick a merged pull request onto other branches, and open a pull request for each.

The commits the merge left on the base branch are cherry-picked (with -x) onto a new
branch started from each --to branch, pushed to the base repository's remote, and
opened as \"<title> (backport of #N to <branch>)\" with the original's labels.
A merge commit among the pull request's commits that changed something of its own
(a resolved conflict) is refused: picking the commits around it would leave that out.

Each backport is made in a worktree of its own, so this checkout's files and branch
are never touched. A conflict undoes that backport and moves on to the next --to;
the command then exits 1. With --keep it stops instead and names the worktree: resolve
the conflicts there, git add them, git commit --cleanup=scissors (which keeps the
message's own # lines), git cherry-pick --continue if commits are left to pick, then
run gea pr backport --continue.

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

    /// Local branch to cherry-pick onto (default: backport-<N>-<BRANCH>); only with one --to.
    /// With --continue, the unfinished backport to finish
    #[arg(long, value_name = "NAME")]
    pub branch: Option<RefName>,

    /// Milestone of the new pull requests, by title (default: the original's)
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// Stop at a conflict to resolve it, instead of undoing that backport
    #[arg(long)]
    pub keep: bool,

    /// Finish a backport left unfinished (a conflict `--keep` stopped at, or a push that
    /// failed): push it, open its pull request, and remove its worktree. With several, name it
    /// with --branch
    #[arg(long = "continue", id = "resume", conflicts_with_all = ["pr", "to", "keep"])]
    pub resume: bool,

    /// With --continue: push the backport though commits of the pull request are missing from
    /// it, which you skipped on purpose; they are recorded as skipped, and named
    #[arg(long, requires = "resume")]
    pub skip_missing: bool,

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
        // Two targets whose default backport branches are one (`release/1.2`, `release-1.2`):
        // the second would meet the first's branch. `--branch` takes one target, so there is no
        // naming them apart in one run.
        if self.branch.is_none() {
            let default = |t: &RefName| t.as_str().replace('/', "-");
            if let Some((a, b)) = self.to.iter().enumerate().find_map(|(i, b)| {
                self.to[..i].iter().find(|a| default(a) == default(b) && a != &b).map(|a| (a, b))
            }) {
                return Err(usage(defang_line(&format!(
                    "--to {a} and --to {b} would both be backported on the branch \
                     backport-<number>-{}; backport to them in two runs, naming one's branch with \
                     --branch",
                    default(a)
                ))));
            }
        }
        // Each target once: a second pass over the same branch would only meet the first one's
        // backport branch.
        if let Some((_, again)) =
            self.to.iter().enumerate().find(|(i, t)| self.to[..*i].contains(t))
        {
            return Err(usage(defang_line(&format!("--to {again} is given more than once"))));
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
    /// `branch` is already this target's backport, unfinished: `--continue --branch` finishes it.
    Unfinished { branch: String, state: BackportState },
    /// The cherry-pick stopped at conflicts in `files`; `kept` says whether it is still in
    /// progress on `branch`, in the worktree at `worktree`.
    Conflict { branch: String, worktree: String, files: Vec<String>, kept: bool },
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    gitea_core::context::require_git_repo(rt.git())?;
    let git = rt.git();
    let api = support::api(rt);
    if args.resume {
        let opened = resume(rt, globals, &api, args).await?;
        let url = defang_line(&opened.html_url);
        return emit.one_text(&opened, |_| format!("{url}\n"));
    }
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let pr = &found.pr;
    let n = pr.number.get();
    merged_ids(pr)?;
    let base = base_branch(pr)?;
    let remote = remote_of(rt, &found)?;
    fetch_tip(git, &remote, &format!("refs/heads/{base}"))?;
    let head = fetch_tip(git, &remote, &format!("refs/pull/{n}/head"))?;
    let picks = landed_commits(git, &pr.merge_commit_sha, &pr.merge_base, &head)?;
    let targets: Vec<String> = args.to.iter().map(|t| t.as_str().to_owned()).collect();
    let push_to = push_remote_of(rt, &found)?;
    support::confirm(
        args.yes,
        Action::Fragment(&format!(
            "backport #{n} to {} and push the branches to {push_to}",
            targets.join(", ")
        )),
    )?;
    let milestone = milestone(&api, &found.slug, args.milestone.as_deref(), pr).await?;
    let at = Opening {
        api: &api,
        slug: &found.slug,
        git,
        remote: &push_to,
        fetch_from: &remote,
        pr,
        milestone,
    };

    // What finishes a kept backport, reaching this pull request's repository from anywhere,
    // with the milestone asked for (recorded on the branch too).
    let resume = found.command(rt.host(), "pr backport --continue");
    let resume = match &args.milestone {
        Some(m) => resume.flag_value("-m", m),
        None => resume,
    };
    let again = Again { n, host: rt.host(), slug: &found.slug, args };
    let mut opened = Vec::new();
    let mut failed = Vec::new();
    // Targets picked whose push or pull request failed: finished with `--continue`, not retried.
    let mut kept = Vec::new();
    for (i, to) in targets.iter().enumerate() {
        let branch =
            args.branch.as_ref().map_or_else(|| default_branch(n, to), |b| b.as_str().to_owned());
        let job = Job {
            git,
            remote: &remote,
            push_to: &push_to,
            number: n,
            picks: &picks,
            to,
            branch: &branch,
            host: rt.host(),
            slug: &found.slug,
            milestone: args.milestone.as_deref(),
        };
        match job.run(|dir| rt.git_in(dir), args.keep) {
            Ok(Outcome::Picked) => match finish(&at, to, &branch).await {
                Ok(made) => opened.push(made),
                Err(e) if gitea_core::dry_run::withheld(&e) => return Err(e),
                // The server's branch of that name is not this backport's: `--continue` could
                // never push over it either.
                Err(e) if rejected_push(&e) => {
                    let (failure, left) = rejected(&job, &e, args.keep, &resume);
                    failed.push((to.clone(), failure));
                    kept.extend(left);
                }
                Err(e) => {
                    failed.push((to.clone(), unfinished(&e, &branch, &resume)));
                    kept.push(Kept { to: to.clone(), branch, state: BackportState::Picked });
                }
            },
            Ok(Outcome::Unfinished { branch, state }) => {
                let finish = continue_on(&resume, &branch);
                let said = already_unfinished(&branch, state, &finish);
                failed.push((to.clone(), conflicted(said)));
                kept.push(Kept { to: to.clone(), branch, state });
            }
            Ok(Outcome::AlreadyThere) => {
                support::note(
                    rt.term(),
                    &defang_line(&format!("#{n} is already on {to}; skipped")),
                );
            }
            Ok(Outcome::Conflict { branch, worktree, files, kept: stopped }) => {
                let kept_at = stopped.then_some((worktree.as_str(), &resume));
                let said = conflict(to, &branch, &files, kept_at);
                if stopped {
                    // Stopped on purpose: what was opened is still shown, and the targets not
                    // reached are named, before the conflict ends the command (exit 1).
                    show_opened(emit, &opened)?;
                    return Err(kept_conflict(&again, said, &failed, &targets[i + 1..]));
                }
                failed.push((to.clone(), conflicted(said)));
            }
            Err(e) if gitea_core::dry_run::withheld(&e) => return Err(e),
            // The only target: its error, kind, exit code and hint as they are, is the answer.
            Err(e) if targets.len() == 1 => return Err(e),
            Err(e) => failed.push((to.clone(), StepFailure::new(e.to_string(), &e))),
        }
    }
    report(emit, &opened, failed, targets.len(), &again, &kept, &resume)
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
        server_message: defang_prose_line(&message),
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
    /// `gea pr backport <n> --host … -R … --to <target>… [-m <milestone>] [--keep]`.
    fn command(&self, targets: &[String]) -> Command {
        let cmd = render::command_with(
            &format!("pr backport {}", self.n),
            &[],
            Some(&self.host.to_string()),
            Some(self.slug),
        );
        let cmd = targets.iter().fold(cmd, |cmd, to| cmd.flag_value("--to", to));
        let cmd = match &self.args.milestone {
            Some(m) => cmd.flag_value("-m", m),
            None => cmd,
        };
        if self.args.keep { cmd.flag("--keep") } else { cmd }
    }
}

/// The created pull requests, then exit 1 naming every target that failed.
fn report(
    emit: &mut Emit,
    opened: &[PullRequest],
    failed: Vec<(String, StepFailure)>,
    total: usize,
    again: &Again<'_>,
    kept: &[Kept],
    resume: &Command,
) -> Result<()> {
    show_opened(emit, opened)?;
    if failed.is_empty() {
        return Ok(());
    }
    Err(failure(failed, total, again, kept, resume, opened))
}

/// A target whose branch is kept, picked, for `--continue --branch` to finish: its push or pull
/// request failed, or it was already an unfinished backport.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    to: String,
    branch: String,
    /// Where it is: a `picking` one still has conflicts to resolve before `--continue`.
    state: BackportState,
}

/// The commit that finishes a resolved pick, which [`pick_argv`] prepares: its scissors line cut,
/// with git's notes below it, and nothing else; the message's own `#` lines kept.
const COMMIT_RESOLVED: &str = "git commit --cleanup=scissors";

/// `git cherry-pick` of `picks`, with `-x`, keeping empty ones, and with git's notes on a
/// conflict ("Conflicts: …") below a scissors line: so [`COMMIT_RESOLVED`] keeps the message's
/// own lines that start with `#`, which `git cherry-pick --continue` would strip as comments.
fn pick_argv(picks: &[String]) -> Vec<&str> {
    let mut argv = vec!["-c", "commit.cleanup=scissors", "cherry-pick", "-x", "--allow-empty"];
    argv.extend(picks.iter().map(String::as_str));
    argv
}

/// What a target whose backport branch is already an unfinished backport says, by its state: one
/// still `picking` has its cherry-pick (its conflicts) to finish in its worktree before `finish`
/// (`--continue --branch`) can push it; one `picked` only needs `finish`.
fn already_unfinished(branch: &str, state: BackportState, finish: &Command) -> String {
    defang_line(&match state {
        BackportState::Picking => format!(
            "{branch} is already a backport whose cherry-pick is unfinished, with conflicts still \
             to resolve; resolve them in its worktree, `git add` them, `{COMMIT_RESOLVED}` (and \
             `git cherry-pick --continue` if commits are left to pick), then finish it with \
             `{finish}`"
        ),
        BackportState::Picked => format!(
            "{branch} is already a picked backport whose pull request is not open yet; finish it \
             with `{finish}`"
        ),
    })
}

/// `resume` (`gea pr backport --continue`, reaching the pull request, with `-m`) for `branch`.
fn continue_on(resume: &Command, branch: &str) -> Command {
    resume.clone().flag_value("--branch", branch)
}

/// The error for the targets that failed. When every one is kept (picked, its push or pull request
/// failed, or already an unfinished backport), what is left is to finish them: a partial success
/// whose next steps are their `--continue --branch` commands. Otherwise the one target's conflict
/// (a lone target's error is returned as it is, before this), or each target's reason with the
/// command that backports those again, with this run's other flags, exiting as
/// [`ErrorKind::TargetsFailed`] does for every several-target command; the kept ones are left out
/// of it, their reasons naming their `--continue`.
fn failure(
    failed: Vec<(String, StepFailure)>,
    total: usize,
    again: &Again<'_>,
    kept: &[Kept],
    resume: &Command,
    opened: &[PullRequest],
) -> Error {
    let is_kept = |to: &String| kept.iter().any(|k| k.to == *to);
    if failed.iter().all(|(to, _)| is_kept(to)) {
        // Worded by state: one still `picking` is not picked, it has conflicts to resolve.
        let picking = kept.iter().any(|k| k.state == BackportState::Picking);
        let what = match (picking, total == 1) {
            (true, true) => "the backport is unfinished, with conflicts still to resolve",
            (true, false) => "a backport is unfinished, with conflicts still to resolve",
            (false, true) => "the backport was picked",
            (false, false) => "every backport was picked",
        };
        return Error::new(ErrorKind::PartlyDone {
            what: what.to_owned(),
            done: opened.iter().map(|p| format!("opened {}", defang_line(&p.html_url))).collect(),
            failed,
            retry: kept
                .iter()
                .map(|k| render::Carried::Gea(continue_on(resume, &k.branch)))
                .collect(),
        });
    }
    if total == 1 {
        let why = failed.into_iter().map(|(_, why)| why.reason).collect::<Vec<_>>().join("; ");
        return Error::new(ErrorKind::StateConflict {
            resource: Some("backport".to_owned()),
            state: None,
            server_message: why,
        });
    }
    let targets: Vec<String> =
        failed.iter().map(|(to, _)| to.clone()).filter(|to| !is_kept(to)).collect();
    let retry = (!targets.is_empty()).then(|| again.command(&targets));
    Error::new(ErrorKind::TargetsFailed {
        phase: TargetsPhase::Act,
        failed,
        total,
        retry,
        retry_note: None,
    })
}

/// Whether `err` is git refusing a push as not a fast-forward: the server's branch of that name
/// has commits the backport does not, so it is somebody else's.
fn rejected_push(err: &Error) -> bool {
    matches!(err.kind(), ErrorKind::GitFailed { stderr, .. }
        if stderr.contains("non-fast-forward") || stderr.contains("(fetch first)"))
}

/// A target whose push [`rejected_push`]: the server's `branch` differs from the backport;
/// `left` says what became of the local branch and what to do next.
fn server_differs(err: &Error, branch: &str, remote: &str, left: &str) -> StepFailure {
    StepFailure::new(
        defang_line(&format!(
            "{remote} already has a branch {branch} that is not this backport, so it was not \
             pushed; {left}"
        )),
        err,
    )
}

/// What became of the local `branch` of a backport the server rejected, and the way on.
enum Left<'a> {
    /// Undone, and deleted ([`Job::forget`]).
    Deleted,
    /// Undone, but git would not delete the branch.
    NotDeleted,
    /// Kept, picked, as `--keep` asks and `--continue` leaves it: finished with `finish` once
    /// the server's branch is gone, or dropped with `drop`.
    Kept { finish: &'a Command, drop: &'a str },
}

impl Left<'_> {
    fn said(&self, branch: &str, remote: &str) -> String {
        let delete_theirs = support::git_hint(&["push", remote, "--delete", branch]);
        let again = format!(
            "backport again under another name with --branch NAME, or delete the server's branch \
             with `{delete_theirs}` if it is not needed and run again"
        );
        match self {
            Self::Deleted => format!("the local branch {branch} was deleted; {again}"),
            Self::NotDeleted => format!(
                "git would not delete the local branch {branch}: delete it with `{}`, then {again}",
                support::git_hint(&["branch", "-D", branch])
            ),
            Self::Kept { finish, drop } => format!(
                "the local branch {branch} is kept, picked: delete the server's branch with \
                 `{delete_theirs}` if it is not needed, then finish it with `{finish}`; or drop it \
                 with `{drop}` and backport again under another name with --branch NAME"
            ),
        }
    }
}

/// A target whose push [`rejected_push`] (`err`): undone ([`Job::forget`]) so a rerun does not
/// meet it as an unfinished backport, or with `keep`, kept for `--continue` once the server's
/// branch is gone. The failure says which; the [`Kept`] entry is the kept one's.
fn rejected(
    job: &Job<'_>,
    err: &Error,
    keep: bool,
    resume: &Command,
) -> (StepFailure, Option<Kept>) {
    let (branch, remote) = (job.branch, job.push_to);
    if keep {
        let finish = continue_on(resume, branch);
        let drop = support::git_hint(&["branch", "-D", branch]);
        let said = Left::Kept { finish: &finish, drop: &drop }.said(branch, remote);
        let kept =
            Kept { to: job.to.to_owned(), branch: branch.to_owned(), state: BackportState::Picked };
        return (server_differs(err, branch, remote, &said), Some(kept));
    }
    let left = if job.forget() { Left::Deleted } else { Left::NotDeleted };
    (server_differs(err, branch, remote, &left.said(branch, remote)), None)
}

/// A target picked cleanly whose push or pull request then failed (`err`): its branch is kept,
/// recorded `picked`, and `--continue --branch` finishes it.
fn unfinished(err: &Error, branch: &str, resume: &Command) -> StepFailure {
    let finish = continue_on(resume, branch);
    StepFailure::new(format!("{err}; {branch} is kept: finish it with `{finish}`"), err)
}

/// A conflict that undid its backport, as a failed target: no request failed, and it exits 1
/// with the others.
fn conflicted(said: String) -> StepFailure {
    StepFailure { reason: said, request: None, hint: None, exit: 1 }
}

/// Refuse `pr` unless it is merged, with a merge commit and a merge base the server named as
/// full object ids (the merge base may be missing: it is then found here). Both reach git as
/// revisions, so anything else (`--all`, `HEAD~3`, a branch's name) is not the server's to name.
fn merged_ids(pr: &PullRequest) -> Result<()> {
    let n = pr.number;
    if !pr.merged || pr.merge_commit_sha.is_empty() {
        return Err(usage(format!("#{n} is not merged, so there is nothing to backport yet")));
    }
    for (what, id, may_be_missing) in
        [("merge commit", &pr.merge_commit_sha, false), ("merge base", &pr.merge_base, true)]
    {
        if !(is_object_id(id) || may_be_missing && id.is_empty()) {
            return Err(usage(defang_line(&format!(
                "the server reported {id:?} as #{n}'s {what}, which is not a commit id; backport \
                 it by hand with `git cherry-pick -x`"
            ))));
        }
    }
    Ok(())
}

/// The branch `pr` was merged into. The server leaves it out only for a damaged pull request,
/// and fetching `refs/heads/` with no name would fail with git's words instead: refused first.
fn base_branch(pr: &PullRequest) -> Result<&str> {
    match pr.base.as_ref().map(|b| b.r#ref.as_str()) {
        Some(base) if !base.trim().is_empty() => match branch_name_problem(base) {
            None => Ok(base),
            // Fetched as `refs/heads/<base>`: a name git refuses is not one to hand it.
            Some(why) => Err(usage(defang_line(&format!(
                "the server says #{} was merged into {base:?}, which is not a branch name git \
                 accepts ({why}); backport it by hand with `git cherry-pick -x`",
                pr.number
            )))),
        },
        _ => Err(usage(format!(
            "the server did not say which branch #{} was merged into, so its commits cannot be \
             found on it; backport it by hand with `git cherry-pick -x`",
            pr.number
        ))),
    }
}

/// The base repository's remote in this clone, which the backports' targets are fetched from.
fn remote_of(rt: &Runtime, found: &common::Found) -> Result<String> {
    crate::cmd::repo::remote_for(rt, &found.slug)?.ok_or_else(|| no_remote(found))
}

/// The remote that pushes to the base repository, which the backport branches are pushed to: by
/// its push URL, which `remote.<name>.pushurl` can point elsewhere than where it fetches from.
fn push_remote_of(rt: &Runtime, found: &common::Found) -> Result<String> {
    push_remote_in(rt.git(), rt.remote_target(), found)
}

/// [`push_remote_of`] against an explicit git and host. With no remote pushing to the
/// repository but one fetching from it, that one is named, where it pushes instead, and how to
/// push here, rather than "no remote points at" it.
fn push_remote_in(
    git: &dyn GitCtx,
    host: gitea_core::context::remote_url::RemoteTarget<'_>,
    found: &common::Found,
) -> Result<String> {
    crate::cmd::repo::push_remote_or_explain(git, host, &found.slug, || no_remote(found))
}

/// The URLs a push through `remote` goes to (`git remote get-url --push --all`: every pushurl,
/// else the URL, rewritten as git rewrites them); the remote's name when git cannot say.
fn push_urls(git: &dyn GitCtx, remote: &str) -> Result<Vec<String>> {
    gitea_core::context::git::refname::refuse_option("a remote", remote)?;
    let out = git.try_run(&["remote", "get-url", "--push", "--all", remote])?;
    let urls: Vec<String> =
        out.stdout.lines().map(str::trim).filter(|u| !u.is_empty()).map(str::to_owned).collect();
    Ok(if out.ok && !urls.is_empty() { urls } else { vec![remote.to_owned()] })
}

/// The warning for a push URL (`shown`, redacted) that could not be asked whether it has
/// `branch` already: what git said (`e`), and that the push will say.
fn unknown_branch_warning(shown: &str, branch: &str, e: &Error) -> String {
    defang_line(&format!(
        "warning: could not tell whether {shown} already has a branch {branch} ({}); the push \
         will say",
        support::git_said(e)
    ))
}

/// The URL a fetch through `remote` asks (`git remote get-url`), if git can say.
fn fetch_url(git: &dyn GitCtx, remote: &str) -> Option<String> {
    let out = git.try_run(&["remote", "get-url", remote]).ok().filter(|out| out.ok)?;
    Some(out.stdout.trim().to_owned()).filter(|u| !u.is_empty())
}

/// No remote in this clone points at the pull request's repository.
fn no_remote(found: &common::Found) -> Error {
    usage(format!(
        "no git remote in this checkout points at {}; add one with `{}`",
        found.slug,
        defang_line(&common::add_remote(&found.pr))
    ))
}

/// `backport-<N>-<target>`, with the target's `/` as `-`.
fn default_branch(n: i64, to: &str) -> String {
    format!("backport-{n}-{}", to.replace('/', "-"))
}

/// The milestone `title` names (`-m`), or the original's.
async fn milestone(
    api: &Api,
    slug: &RepoSlug,
    title: Option<&str>,
    pr: &PullRequest,
) -> Result<Option<i64>> {
    match title {
        Some(title) => support::resolve::milestone_id(api, slug, title, IdFallback::Accept)
            .await
            .map(|id| Some(id.get())),
        None => Ok(pr.milestone.as_ref().map(|m| m.id.get())),
    }
}

/// What `refname` is at on `remote`, fetched into this clone and checked to be here
/// ([`support::fetch_ref_commit`]).
fn fetch_tip(git: &dyn GitCtx, remote: &str, refname: &str) -> Result<String> {
    support::fetch_ref_commit(git, remote, refname, true)?
        .found(remote, refname)?
        .ok_or_else(|| usage(format!("{remote} has no {refname}")))
}

/// Whether a cherry-pick stopped on a commit (a conflict, nothing to commit, or a commit git
/// could not make), which [`Job::picked`] tells apart by the unmerged files and the index. A
/// sequence stopped before a commit began (an untracked file in the way) has no
/// `CHERRY_PICK_HEAD`: it is a failure, aborted by the undo.
fn picking(git: &dyn GitCtx) -> bool {
    git.rev_exists("CHERRY_PICK_HEAD").unwrap_or(false)
}

/// End whatever cherry-pick an undo finds, a sequence stopped with no `CHERRY_PICK_HEAD`
/// included; with none in progress git refuses, which is fine.
fn abort_pick(git: &dyn GitCtx) {
    let _ = git.try_run(&["cherry-pick", "--abort"]);
}

/// One `--to`.
struct Job<'a> {
    git: &'a dyn GitCtx,
    /// The remote the target is fetched from.
    remote: &'a str,
    /// The remote the backport branch is pushed to, which may be another
    /// (`remote.<name>.pushurl`): where the server's branch of the name is.
    push_to: &'a str,
    number: i64,
    picks: &'a [String],
    to: &'a str,
    branch: &'a str,
    /// The pull request's instance and repository, recorded for `--continue`.
    host: &'a HostKey,
    slug: &'a RepoSlug,
    /// `-m`, recorded for `--continue`.
    milestone: Option<&'a str>,
}

impl Job<'_> {
    /// The whole backport to one target: [`Job::start`] the worktree, open a git context in it
    /// with `open`, and [`Job::pick_in`] it.
    fn run(&self, open: impl Fn(&Path) -> Box<dyn GitCtx>, keep: bool) -> Result<Outcome> {
        match self.start()? {
            Started::AlreadyThere => Ok(Outcome::AlreadyThere),
            Started::Unfinished(state) => {
                Ok(Outcome::Unfinished { branch: self.branch.to_owned(), state })
            }
            Started::At { onto, worktree } => {
                let tree = open(Path::new(&worktree));
                self.pick_in(tree.as_ref(), &worktree, &onto, keep)
            }
        }
    }

    /// Fetch the target and, unless it already has the change, make the backport branch from
    /// it in a new worktree, leaving this checkout as it is.
    fn start(&self) -> Result<Started> {
        let git = self.git;
        let branch = self.branch;
        if git.rev_exists(&format!("refs/heads/{branch}"))? {
            // A branch with this job's backport recorded on it (this pull request, to this
            // target) is kept for `--continue`; any other, another backport's included, is in the
            // way.
            if self.is_this_backport(branch)? {
                // Recorded, so read: anything but `picked` is not picked.
                let state = BackportState::of(git, branch)?.unwrap_or(BackportState::Picking);
                return Ok(Started::Unfinished(state));
            }
            // A target that has the change already needs no branch at all: skipped, with its
            // note, rather than refused over a name nothing would be made under. (A target that
            // cannot be read here is the refusal's to report: the name is in the way either way.)
            let last = self.picks.last().map_or("", String::as_str);
            if let Ok(onto) = fetch_tip(git, self.remote, &format!("refs/heads/{}", self.to))
                && git.is_ancestor(last, &onto).unwrap_or(false)
            {
                return Ok(Started::AlreadyThere);
            }
            return Err(usage(format!(
                "branch {branch} already exists; choose another with --branch, or delete it \
                 with `{}` if it is not needed",
                support::git_hint(&["branch", "-D", branch])
            )));
        }
        let onto = fetch_tip(git, self.remote, &format!("refs/heads/{}", self.to))?;
        let last = self.picks.last().map_or("", String::as_str);
        if git.is_ancestor(last, &onto)? {
            return Ok(Started::AlreadyThere);
        }
        // A branch of the name on the server is somebody else's (this clone has none to be the
        // backport's): found now, before the pick, not by the push after it.
        // Asked of each URL the push goes to: `ls-remote <name>` would ask the fetch URL.
        let refname = format!("refs/heads/{branch}");
        let urls = push_urls(git, self.push_to)?;
        // `ls-remote <name>` asks the fetch URL: a fallback only where that is where pushes go,
        // and its answer then the push target's.
        let by_name = fetch_url(git, self.push_to).is_some_and(|f| urls == [f]);
        let stops = |e: &Error| gitea_core::dry_run::withheld(e) || !could_not_reach(e);
        for url in urls.iter() {
            // A URL `ls-remote` cannot reach by itself (an `insteadOf`, a credential helper keyed
            // on the remote) is asked through the remote's name, where that asks the same URL.
            // Unreachable either way, the push says what is wrong, so the backport goes on; a
            // remote that answers and refuses (HTTP 403) stops it here.
            let shown = gitea_core::http::redact::url(url);
            let unknown = |e: &Error| support::warn(&unknown_branch_warning(&shown, branch, e));
            let there = match git.ls_remote_ref(url, &refname) {
                Ok(there) => there,
                Err(e) if stops(&e) => return Err(e),
                Err(e) if !by_name => {
                    unknown(&e);
                    None
                }
                Err(_) => match git.ls_remote_ref(self.push_to, &refname) {
                    Ok(there) => there,
                    Err(e) if stops(&e) => return Err(e),
                    Err(e) => {
                        unknown(&e);
                        None
                    }
                },
            };
            if there.is_some() {
                // The URL redacted (it may carry a credential); the hint by the remote's name,
                // which pushes to it.
                return Err(usage(defang_line(&format!(
                    "{shown} already has a branch {branch}; choose another name with --branch \
                     <name>, or delete it there with `{}` if it is not needed",
                    support::git_hint(&["push", self.push_to, "--delete", branch])
                ))));
            }
        }
        let worktree = worktree_path(git, branch)?;
        // At the target's commit, not its branch, which may be checked out elsewhere.
        gitea_core::context::git::refname::refuse_option("a commit for a worktree", &onto)?;
        let mut args = vec!["worktree", "add", "--quiet", "-b", branch];
        args.extend(git.end_of_options());
        args.extend([worktree.as_str(), onto.as_str()]);
        git.run(&args)?;
        Ok(Started::At { onto, worktree })
    }

    /// Whether `branch` holds this job's unfinished backport: a recorded state, and the pull
    /// request and target recorded on it are this job's, in this job's repository and on its
    /// instance where those are recorded (a branch kept before they were has only the rest).
    fn is_this_backport(&self, branch: &str) -> Result<bool> {
        let get = |key: &str| self.git.config_get(&format!("branch.{branch}.{key}"));
        let repo_is = |r: Option<String>| {
            r.is_none_or(|r| r.parse::<RepoSlug>().is_ok_and(|r| r.same_repo(self.slug)))
        };
        let host_is =
            |h: Option<String>| h.is_none_or(|h| HostKey::parse(&h).is_ok_and(|h| h == *self.host));
        Ok(BackportState::of(self.git, branch)?.is_some()
            && get(KEY_NUMBER)?.as_deref() == Some(self.number.to_string().as_str())
            && get(KEY_TARGET)?.as_deref() == Some(self.to)
            && repo_is(get(KEY_REPO)?)
            && host_is(get(KEY_HOST)?))
    }

    /// Record what `--continue` needs and cherry-pick, in the worktree `tree` at `worktree`.
    /// Any failure undoes the backport (worktree removed, branch deleted), so a rerun does not
    /// stop at "branch already exists"; a conflict kept with `--keep` is an outcome, and stays.
    fn pick_in(
        &self,
        tree: &dyn GitCtx,
        worktree: &str,
        onto: &str,
        keep: bool,
    ) -> Result<Outcome> {
        self.picked(tree, worktree, onto, keep).inspect_err(|_| self.undo(tree, worktree))
    }

    fn picked(&self, tree: &dyn GitCtx, worktree: &str, onto: &str, keep: bool) -> Result<Outcome> {
        let branch = self.branch;
        for (key, value) in [
            (KEY_NUMBER, self.number.to_string()),
            (KEY_TARGET, self.to.to_owned()),
            (KEY_ONTO, onto.to_owned()),
            (KEY_WORKTREE, worktree.to_owned()),
            (KEY_REPO, self.slug.to_string()),
            (KEY_HOST, self.host.to_string()),
            (KEY_STATE, BackportState::Picking.as_str().to_owned()),
            (KEY_PICKS, self.picks.join(" ")),
        ] {
            self.git.config_set_local(&format!("branch.{branch}.{key}"), &value)?;
        }
        if let Some(title) = self.milestone {
            self.git.config_set_local(&format!("branch.{branch}.{KEY_MILESTONE}"), title)?;
        }
        let mut out = tree.try_run(&pick_argv(self.picks))?;
        let mut skipped = 0;
        let mut passed_over: Vec<String> = Vec::new();
        while !out.ok {
            if !picking(tree) {
                // Undone by [`Job::pick_in`], as every failure here is.
                return Err(usage(format!(
                    "could not cherry-pick to {}: {}",
                    self.to,
                    out.stderr.trim()
                )));
            }
            // A commit whose change the target already has stops the pick with nothing to commit:
            // skipped. A skip that fails without moving on to another commit is git's error, and
            // there are never more skips than commits to pick.
            if empty_pick(tree) {
                let stopped_at = || {
                    tree.stdout_of(&["rev-parse", "--verify", "--quiet", "CHERRY_PICK_HEAD"])
                        .unwrap_or_default()
                };
                let at = stopped_at();
                skipped += 1;
                passed_over.push(at.clone());
                let next = tree.try_run(&["cherry-pick", "--skip"])?;
                if (!next.ok && stopped_at() == at) || skipped > self.picks.len() {
                    return Err(usage(format!(
                        "could not cherry-pick to {}: {}",
                        self.to,
                        next.stderr.trim()
                    )));
                }
                out = next;
                continue;
            }
            let files: Vec<String> = tree
                .stdout_of(&["diff", "--name-only", "--diff-filter=U"])
                .map(|f| f.lines().map(str::to_owned).collect())
                .unwrap_or_default();
            // Stopped with nothing in conflict and something to commit: git could not make the
            // commit (no committer identity, a hook refusing it). Not a conflict to resolve:
            // a failure in git's own words, undone by [`Job::pick_in`].
            if files.is_empty() {
                return Err(usage(format!(
                    "could not cherry-pick to {}: {}",
                    self.to,
                    out.stderr.trim()
                )));
            }
            if !keep {
                self.undo(tree, worktree);
            } else {
                self.record_skipped_or_warn(&passed_over);
            }
            return Ok(Outcome::Conflict {
                branch: branch.to_owned(),
                worktree: worktree.to_owned(),
                files,
                kept: keep,
            });
        }
        let added = self.git.stdout_of(&[
            "rev-list",
            "--max-count=1",
            &format!("{onto}..refs/heads/{branch}"),
            "--",
        ])?;
        if added.is_empty() {
            self.undo(tree, worktree);
            return Ok(Outcome::AlreadyThere);
        }
        // The branch has the commits; its worktree has done its job. The backport stays recorded,
        // `picked`, until its pull request is open, so a failed push is finished with
        // `--continue`, which pushes it from the branch.
        self.record_skipped_or_warn(&passed_over);
        BackportState::Picked.record(self.git, branch)?;
        // gea's own worktree, which only its pick ran in, a moment ago: no one's work is there.
        remove_scratch_worktree(self.git, worktree);
        Ok(Outcome::Picked)
    }

    /// [`Job::record_skipped`], a failure a warning: never an error that would undo a pick that went
    /// through, or a conflict kept with `--keep` the user is about to resolve. (`--continue` then
    /// finds the pick missing, and `--skip-missing` lets it go on.)
    fn record_skipped_or_warn(&self, passed_over: &[String]) {
        if let Err(e) = self.record_skipped(passed_over) {
            support::warn(&defang_line(&format!(
                "warning: could not record {} as passed over ({e}); `--continue` will ask about \
                 {}",
                passed_over.join(", "),
                if passed_over.len() == 1 { "it" } else { "them" }
            )));
        }
    }

    /// Record the picks passed over as empty, for `--continue` to count present
    /// ([`missing_picks`]).
    fn record_skipped(&self, passed_over: &[String]) -> Result<()> {
        if passed_over.is_empty() {
            return Ok(());
        }
        let key = format!("branch.{}.{KEY_SKIPPED}", self.branch);
        self.git.config_set_local(&key, &passed_over.join(" "))
    }

    /// Abort the cherry-pick, remove the worktree, and delete the backport branch.
    fn undo(&self, tree: &dyn GitCtx, worktree: &str) {
        abort_pick(tree);
        // gea's own scratch worktree, made for this pick a moment ago and its pick aborted: no
        // work of anyone's is in it, and whatever the failed pick left goes with it.
        remove_scratch_worktree(self.git, worktree);
        if !self.forget() {
            support::warn(&undo_left(self.branch));
        }
    }

    /// Delete the backport branch and forget it (its `gea-backport*` keys): the part of
    /// [`Job::undo`] that applies once its worktree is gone. Whether the branch was deleted; a
    /// dry run's withheld delete counts, since nothing was made to delete.
    fn forget(&self) -> bool {
        let deleted = match self.git.delete_branch(self.branch, true) {
            Ok(deleted) => deleted,
            Err(e) if gitea_core::dry_run::withheld(&e) => return true,
            Err(_) => false,
        };
        // Forgotten whatever the delete did: a branch left behind must not read as an
        // unfinished backport on the next run.
        for key in KEYS {
            let _ = self.git.config_unset_local(&format!("branch.{}.{key}", self.branch));
        }
        deleted
    }
}

/// The warning for a backport branch [`Job::undo`] could not delete.
fn undo_left(branch: &str) -> String {
    defang_line(&format!(
        "warning: the backport was undone, but git would not delete its branch {branch}; delete \
         it with `{}`",
        support::git_hint(&["branch", "-D", branch])
    ))
}

/// What [`Job::start`] made.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Started {
    /// The target already has the change; nothing was made.
    AlreadyThere,
    /// The branch is already this target's backport, unfinished, in this state; nothing was made.
    Unfinished(BackportState),
    /// The backport branch, from `onto`, checked out in the worktree at `worktree`.
    At { onto: String, worktree: String },
}

/// Where the worktree for `branch` goes: `gea/backport/<branch>` in the repository's own git
/// directory, shared by every worktree of the clone, so it is out of the work tree, found again
/// by `--continue`, and removed with the backport. One directory, the branch's name with `%` and
/// `/` escaped (`fix%2Fx`): `fix/x`'s worktree is never inside `fix`'s, nor any two the same.
fn worktree_path(git: &dyn GitCtx, branch: &str) -> Result<String> {
    let common = common_dir(git)?;
    let one_name = branch.replace('%', "%25").replace('/', "%2F");
    let path = common.join("gea").join("backport").join(one_name);
    let shown = path.to_str().map(str::to_owned).ok_or_else(|| {
        usage(format!("the repository's git directory {} is not a UTF-8 path", common.display()))
    })?;
    if path.exists() {
        let remove = support::git_hint(&["worktree", "remove", "--force", &shown]);
        let listed = git.stdout_of(&["worktree", "list", "--porcelain"])?;
        let known = listed.lines().filter_map(|l| l.strip_prefix("worktree ")).any(|w| {
            Path::new(w) == path
                || std::fs::canonicalize(w).ok() == std::fs::canonicalize(&path).ok()
        });
        return Err(usage(if known {
            format!(
                "an earlier backport's worktree is still at {shown}; remove it with `{remove}` and \
                 run again"
            )
        } else {
            format!(
                "{shown} is left over from an earlier backport, and git no longer knows it as a \
                 worktree; remove the directory and run again"
            )
        }));
    }
    Ok(shown)
}

/// The repository's common git directory (the main checkout's `.git`, whichever worktree this
/// is), absolute: [`GitCtx::common_git_dir`].
fn common_dir(git: &dyn GitCtx) -> Result<PathBuf> {
    git.common_git_dir()
}

/// Remove a backport's worktree, and the directories above it that only held it. Never with work
/// in it: `tree`, git in it, is asked first, and one with an operation stopped, a change, or any
/// untracked file (`--untracked-files=all`, which `status.showUntrackedFiles=no` would otherwise
/// hide from git's own check) is kept, with a warning. A removal that fails is said too, with the
/// command that does it, rather than dropped.
fn remove_worktree(git: &dyn GitCtx, tree: Option<&dyn GitCtx>, worktree: &str) {
    if let Some(tree) = tree {
        let busy = match tree.operation_in_progress() {
            Ok(Some(op)) => Some(format!("{} is stopped there", op.noun())),
            Ok(None) => match tree.try_run(&[
                "status",
                "--porcelain",
                "--untracked-files=all",
                // A submodule's own changes and commits too, whatever the configuration hides.
                "--ignore-submodules=none",
            ]) {
                Ok(out) if out.ok && out.stdout.trim().is_empty() => hidden_files(tree, worktree)
                    .map(|files| format!("git was told to look away from {}", files.join(", "))),
                Ok(out) if out.ok => Some("it holds changes or untracked files".to_owned()),
                Ok(out) => Some(out.detail().to_owned()),
                Err(e) if gitea_core::dry_run::withheld(&e) => return,
                Err(e) => Some(e.to_string()),
            },
            Err(e) => Some(e.to_string()),
        };
        if let Some(why) = busy {
            return warn_kept(worktree, &why);
        }
    }
    match git.try_run(&["worktree", "remove", worktree]) {
        Ok(out) if out.ok => remove_empty_parents(worktree),
        // git refuses any worktree holding a submodule, work or none; the checks above found
        // none here, so that refusal alone is no reason to keep it.
        Ok(out) if out.stderr.contains("containing submodules") => match tree {
            Some(tree) => match submodule_work(tree) {
                None => remove_scratch_worktree(git, worktree),
                Some(why) => warn_kept(worktree, &why),
            },
            None => warn_kept(worktree, out.stderr.trim()),
        },
        Ok(out) => warn_kept(worktree, out.stderr.trim()),
        Err(e) if gitea_core::dry_run::withheld(&e) => {}
        Err(e) => warn_kept(worktree, &e.to_string()),
    }
}

/// What a worktree's submodules hold that `--force` would throw away, or `None` when there is
/// nothing: a submodule whose HEAD is off the commit the worktree records for it (`+`, a commit
/// made there; `U`, a conflict), or one with changes or untracked files of its own, nested ones
/// included. Asked before git is told to remove a worktree with submodules by force.
fn submodule_work(tree: &dyn GitCtx) -> Option<String> {
    let Ok(listed) = tree.run(&["submodule", "status", "--recursive"]) else {
        return Some("its submodules could not be read".to_owned());
    };
    let moved: Vec<&str> = listed
        .stdout
        .lines()
        .filter(|l| l.starts_with(['+', 'U']))
        .filter_map(|l| l[1..].split_whitespace().nth(1))
        .collect();
    if !moved.is_empty() {
        return Some(format!("its submodule {} has commits of its own", moved.join(", ")));
    }
    let inside = [
        "submodule",
        "foreach",
        "--quiet",
        "--recursive",
        "git status --porcelain --untracked-files=all --ignore-submodules=none",
    ];
    match tree.run(&inside) {
        Ok(out) if out.stdout.trim().is_empty() => None,
        Ok(_) => Some("its submodules hold changes or untracked files".to_owned()),
        Err(e) => Some(e.to_string()),
    }
}

/// The files in the worktree at `dir` that git was told to look away from (`update-index
/// --assume-unchanged`, a lowercase tag in `ls-files -v`, and `--skip-worktree`, `S`, when the file
/// is there; a sparse checkout marks what it leaves out `S` too, and that is not there): no `git
/// status` covers an edit to one. `None` when there are none, or git cannot say.
fn hidden_files(tree: &dyn GitCtx, dir: &str) -> Option<Vec<String>> {
    // `-z`: a name as it is, where git would otherwise quote one like `q"t`.
    let listed = tree.stdout_of(&["ls-files", "-v", "-z"]).ok()?;
    let hidden: Vec<String> = listed
        .split('\0')
        .filter_map(|entry| entry.split_once(' '))
        .filter(|(tag, name)| {
            tag.chars().all(|c| c.is_ascii_lowercase())
                || (*tag == "S" && Path::new(dir).join(name).symlink_metadata().is_ok())
        })
        .map(|(_, name)| name.to_owned())
        .collect();
    (!hidden.is_empty()).then_some(hidden)
}

/// The empty directories a removed worktree leaves under `gea/backport` (one an older gea made
/// for a branch named `fix/x` leaves `fix/`), up to and including `gea/` itself; a worktree
/// outside it (recorded by an older gea, or by hand) has no directory above it that is gea's.
fn remove_empty_parents(worktree: &str) {
    let Some(top) = Path::new(worktree).ancestors().find(|a| a.ends_with("gea/backport")) else {
        return;
    };
    let stop = top.parent().and_then(Path::parent);
    for dir in Path::new(worktree).ancestors().skip(1) {
        if Some(dir) == stop || std::fs::remove_dir(dir).is_err() {
            break;
        }
    }
}

/// Remove a backport's scratch worktree, `--force`: one this run made for its pick a moment ago,
/// which only that pick ran in, whether the pick went through or was aborted ([`Job::undo`]), so
/// nothing in it is anyone's work, and a file a failed pick left would otherwise keep it. Never
/// for a worktree a user may have worked in, as a kept one on `--continue` ([`remove_worktree`]
/// is for those).
fn remove_scratch_worktree(git: &dyn GitCtx, worktree: &str) {
    match git.try_run(&["worktree", "remove", "--force", worktree]) {
        Ok(out) if out.ok => remove_empty_parents(worktree),
        Ok(out) => warn_kept(worktree, out.stderr.trim()),
        Err(e) if gitea_core::dry_run::withheld(&e) => {}
        Err(e) => warn_kept(worktree, &e.to_string()),
    }
}

/// The warning for a worktree [`remove_worktree`] could not remove.
fn warn_kept(worktree: &str, why: &str) {
    support::warn(&defang_line(&format!(
        "warning: kept the backport's worktree {worktree} ({why}); once nothing in it is \
         needed, remove it with `{}`",
        support::git_hint(&["worktree", "remove", "--force", worktree])
    )));
}

/// Whether the stopped cherry-pick has no conflicts and nothing to commit.
fn empty_pick(git: &dyn GitCtx) -> bool {
    let unmerged = git.stdout_of(&["diff", "--name-only", "--diff-filter=U"]);
    matches!(unmerged.as_deref(), Ok(""))
        && git.succeeds(&["diff", "--cached", "--quiet", "HEAD", "--"]).unwrap_or(false)
}

/// The message for a conflict on `to`: kept, in its worktree and with the command that resumes
/// the backport (`kept`), or undone.
fn conflict(to: &str, branch: &str, files: &[String], kept: Option<(&str, &Command)>) -> String {
    let files = if files.is_empty() { String::new() } else { format!(" in {}", files.join(", ")) };
    let said = if let Some((worktree, resume)) = kept {
        let resume = continue_on(resume, branch);
        format!(
            "cherry-picking to {to} conflicts{files}; {branch} is kept in the worktree {worktree}: \
             resolve the conflicts there, `git add` them, `{COMMIT_RESOLVED}` (it keeps the \
             message's own lines that start with #), `git cherry-pick --continue` if commits are \
             left to pick, then `{resume}`"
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
    /// The remote it is pushed to.
    remote: &'a str,
    /// The remote the base repository is fetched from, which the branch tracks.
    fetch_from: &'a str,
    pr: &'a PullRequest,
    milestone: Option<i64>,
}

/// Push `branch` to `push_to`. Through the remote it fetches from (`fetch_from`), with `-u`, so
/// it tracks the branch pushed; through another (a push-only remote), without, the branch set to
/// fetch from `fetch_from` and push to `push_to` (`branch.<name>.remote`, `.merge`, `.pushRemote`),
/// so a `git pull` fetches from where the remote fetches, not from where it only pushes.
fn push_backport(git: &dyn GitCtx, push_to: &str, fetch_from: &str, branch: &str) -> Result<()> {
    let same = push_to == fetch_from;
    git.push_or_fail(
        &PushSpec::new(push_to)
            .with_refspec(format!("refs/heads/{branch}:refs/heads/{branch}"))
            .setting_upstream(same),
    )?;
    if !same {
        git.config_set_local(&format!("branch.{branch}.remote"), fetch_from)?;
        git.config_set_local(&format!("branch.{branch}.merge"), &format!("refs/heads/{branch}"))?;
        git.config_set_local(&format!("branch.{branch}.pushRemote"), push_to)?;
    }
    Ok(())
}

/// Push the backport branch and open its pull request; then forget the backport's state.
async fn finish(at: &Opening<'_>, to: &str, branch: &str) -> Result<PullRequest> {
    let Opening { api, slug, git, remote, fetch_from, pr, milestone } = *at;
    push_backport(git, remote, fetch_from, branch)?;
    let n = pr.number.get();
    let body = CreatePullRequestOption {
        // raw on purpose: the new pull request's title, sent to the server
        title: Some(format!("{} (backport of #{n} to {to})", pr.title)),
        // raw on purpose: the new pull request's body, sent to the server
        body: Some(format!("Backport of #{n} to {to}.\n\n{}", pr.body).trim_end().to_owned()),
        base: Some(to.to_owned()),
        head: Some(branch.to_owned()),
        labels: (!pr.labels.is_empty()).then(|| pr.labels.iter().map(|l| l.id.get()).collect()),
        milestone,
        ..CreatePullRequestOption::default()
    };
    let opened = api.repo().create_pull_request(&slug.owner, &slug.name, &body).await?;
    for key in KEYS {
        let _ = git.config_unset_local(&format!("branch.{branch}.{key}"));
    }
    Ok(opened)
}

/// `--continue`: a backport left unfinished (a conflict `--keep` stopped at, once resolved, or a
/// clean pick whose push or pull request failed), run in its worktree or anywhere in the clone;
/// then its worktree is removed and the backport forgotten.
async fn resume(rt: &Runtime, globals: &GlobalOpts, api: &Api, args: &Args) -> Result<PullRequest> {
    let git = rt.git();
    let not_one = || {
        usage(
            "`gea pr backport --continue` finishes a backport left unfinished, and there is none \
             here",
        )
    };
    let named = args.branch.as_ref().map(RefName::as_str);
    let branch = kept_branch(git, named)?.ok_or_else(not_one)?;
    let get = |key: &str| git.config_get(&format!("branch.{branch}.{key}")).ok().flatten();
    let number: i64 = get(KEY_NUMBER).and_then(|n| n.parse().ok()).ok_or_else(not_one)?;
    let (Some(to), Some(onto)) = (get(KEY_TARGET), get(KEY_ONTO)) else { return Err(not_one()) };
    let worktree = live_worktree(git, get(KEY_WORKTREE));
    let has_commits = match &worktree {
        Some(dir) => ready_to_push(git, &branch, &onto, Some((dir, rt.git_in(dir).as_ref())))?,
        None => ready_to_push(git, &branch, &onto, None)?,
    };
    if !has_commits {
        // Its cherry-pick was undone (or never made): what is kept is only in the way of a fresh
        // run, which would meet this branch again. Say how to drop it and start over.
        let slug = get(KEY_REPO).and_then(|r| r.parse::<RepoSlug>().ok());
        let again = render::command_with(
            &format!("pr backport {number}"),
            &[],
            get(KEY_HOST).as_deref(),
            slug.as_ref(),
        )
        .flag_value("--to", &to);
        let drop = match &worktree {
            Some(dir) => {
                format!("{} && ", support::git_hint(&["worktree", "remove", "--force", dir]))
            }
            None => String::new(),
        };
        return Err(usage(defang_line(&format!(
            "{branch} has no commits beyond {to}, so there is nothing to backport; drop it with \
             `{drop}{}` and start again with `{again}`",
            support::git_hint(&["branch", "-D", &branch])
        ))));
    }
    // Every commit to pick must be on the branch: one whose pick was given up (`git cherry-pick
    // --skip`, a sequence aborted part-way) would leave the pull request half the change.
    let skipped: Vec<String> = get(KEY_SKIPPED)
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    let given_up = match get(KEY_PICKS) {
        Some(picks) => {
            let picks: Vec<String> = picks.split_whitespace().map(str::to_owned).collect();
            settle_picks(git, &branch, &onto, &picks, &skipped, args.skip_missing)?
        }
        None => Vec::new(),
    };
    if !given_up.is_empty() {
        support::note(
            rt.term(),
            &defang_line(&format!(
                "pushing {branch} without {}, skipped on purpose (--skip-missing)",
                given_up.join(", ")
            )),
        );
    }
    let found = match get(KEY_REPO) {
        Some(repo) => recorded(rt, globals, api, &repo, get(KEY_HOST), number).await?,
        // Kept before the repository was recorded: the number, where this command resolves it.
        None => {
            let selector: PrSelector = number.to_string().parse().map_err(|_| not_one())?;
            common::find(rt, globals, api, Some(&selector)).await?
        }
    };
    let remote = push_remote_of(rt, &found)?;
    support::confirm(
        args.yes,
        Action::Fragment(&format!("push {branch} to {remote} and open its pull request")),
    )?;
    let title = requested_milestone(args.milestone.as_deref(), get(KEY_MILESTONE));
    let milestone = milestone(api, &found.slug, title.as_deref(), &found.pr).await?;
    let fetch_from = remote_of(rt, &found).unwrap_or_else(|_| remote.clone());
    let at = Opening {
        api,
        slug: &found.slug,
        git,
        remote: &remote,
        fetch_from: &fetch_from,
        pr: &found.pr,
        milestone,
    };
    // Asked, and the push under way: the picks `--skip-missing` lets it go without are recorded
    // skipped now, and never in a dry run, which pushes nothing.
    if !given_up.is_empty() && crate::session::dry_run().is_none() {
        record_user_skipped(git, &branch, &skipped, &given_up)?;
    }
    let opened = match finish(&at, &to, &branch).await {
        Ok(opened) => opened,
        // Kept, not undone: the branch may hold conflicts resolved by hand, which a fresh run
        // would not make again. The error says so, and how to finish or drop it.
        Err(e) if rejected_push(&e) => {
            let finish = continue_on(&found.command(rt.host(), "pr backport --continue"), &branch);
            let drop = match &worktree {
                Some(dir) => format!(
                    "{} && {}",
                    support::git_hint(&["worktree", "remove", "--force", dir]),
                    support::git_hint(&["branch", "-D", &branch])
                ),
                None => support::git_hint(&["branch", "-D", &branch]),
            };
            let said = Left::Kept { finish: &finish, drop: &drop }.said(&branch, &remote);
            let differs = server_differs(&e, &branch, &remote, &said);
            return Err(e.with_hint(differs.reason));
        }
        Err(e) => {
            // The pick in the worktree is finished: recorded so, so a later `--continue` pushes
            // the branch even with that worktree gone. Not for a dry run's withheld push, which
            // changed nothing.
            if worktree.is_some() && !gitea_core::dry_run::withheld(&e) {
                let _ = BackportState::Picked.record(git, &branch);
            }
            return Err(e);
        }
    };
    if let Some(dir) = worktree {
        if cfg!(windows) && running_inside(&dir) {
            // Windows will not delete the directory a process is in.
            support::note(
                rt.term(),
                &defang_line(&format!(
                    "the worktree {dir} stays, because this runs inside it; remove it from the \
                     main checkout with `{}`",
                    support::git_hint(&["worktree", "remove", "--force", &dir])
                )),
            );
        } else {
            // git removes the worktree even from inside it; the branch stays, pushed.
            remove_worktree(git, Some(rt.git_in(&dir).as_ref()), &dir);
        }
    }
    Ok(opened)
}

/// Settle the commits of `picks` missing from `branch` ([`missing_picks`]) before `--continue`
/// pushes it: refused, with the two ways out (keep each as an empty commit with its `-x` line, or
/// `--skip-missing`); or, with `skip_missing`, answered, for the caller to name them, and to record
/// them ([`record_user_skipped`]) once the push is under way.
fn settle_picks(
    git: &dyn GitCtx,
    branch: &str,
    onto: &str,
    picks: &[String],
    skipped: &[String],
    skip_missing: bool,
) -> Result<Vec<String>> {
    let missing = missing_picks(git, branch, onto, picks, skipped)?;
    if missing.is_empty() {
        return Ok(missing);
    }
    if skip_missing {
        return Ok(missing);
    }
    let mut keep = vec!["cherry-pick", "-x", "--allow-empty", "--keep-redundant-commits"];
    keep.extend(missing.iter().map(String::as_str));
    Err(usage(defang_line(&format!(
        "{branch} lacks {} of the pull request's commits, whose pick was given up: {}; pick {} \
         onto it in its worktree (`{}` keeps one whose change is there already, with its \
         cherry-picked-from line), or, if you skipped {} on purpose, run this again with \
         --skip-missing",
        missing.len(),
        missing.join(", "),
        if missing.len() == 1 { "it" } else { "them" },
        support::git_hint(&keep),
        if missing.len() == 1 { "it" } else { "them" },
    ))))
}

/// Record `given_up`, picks `--skip-missing` let the push go without, as skipped beside `skipped`
/// (those already recorded): once the push is under way, never before the prompt or in a dry run.
fn record_user_skipped(
    git: &dyn GitCtx,
    branch: &str,
    skipped: &[String],
    given_up: &[String],
) -> Result<()> {
    let all: Vec<&str> = skipped.iter().chain(given_up).map(String::as_str).collect();
    git.config_set_local(&format!("branch.{branch}.{KEY_SKIPPED}"), &all.join(" "))
}

/// The commits of `picks` that `branch` (started at `onto`) does not have: neither picked onto it
/// (its `(cherry picked from commit …)` line, which a pick whose conflicts were resolved keeps)
/// nor there already by its change (`git cherry`, by patch id: a pick git found empty and
/// skipped). In `picks`' order.
fn missing_picks(
    git: &dyn GitCtx,
    branch: &str,
    onto: &str,
    picks: &[String],
    skipped: &[String],
) -> Result<Vec<String>> {
    let full = format!("refs/heads/{branch}");
    let messages = git.stdout_of(&["log", "--format=%B", &format!("{onto}..{full}"), "--"])?;
    let mut missing = Vec::new();
    for pick in picks {
        gitea_core::context::git::refname::refuse_option("a commit", pick)?;
        // Passed over as empty by gea (its change on the target already), on the target itself,
        // or picked with its `-x` line: present.
        if skipped.contains(pick)
            || git.is_ancestor(pick, onto).unwrap_or(false)
            || messages.contains(&format!("(cherry picked from commit {pick})"))
        {
            continue;
        }
        // Bounded by its parent, so only it is compared; a root commit has none to bound it by.
        let parent = format!("{pick}^");
        let mut args = vec!["cherry", full.as_str(), pick.as_str()];
        if git.rev_exists(&format!("{parent}^{{commit}}"))? {
            args.push(&parent);
        }
        let out = git.try_run(&args)?;
        let equivalent = out.ok && out.stdout.lines().any(|l| l.starts_with('-'));
        if !equivalent {
            missing.push(pick.clone());
        }
    }
    Ok(missing)
}

/// Whether `--continue` may push `branch`. With its worktree (`tree`, at its path) the pick there
/// must be finished. Without one, only a backport recorded `picked` is pushed: a `picking` one
/// lost the worktree holding its unfinished pick, and the branch is not the backport.
///
/// A check only, answering whether the branch has commits beyond `onto`: nothing is recorded
/// here, so a declined prompt, a refused host or a dry run leaves the backport as it was.
/// `--continue` records `picked` itself once the push is under way ([`resume`]).
fn ready_to_push(
    git: &dyn GitCtx,
    branch: &str,
    onto: &str,
    tree: Option<(&str, &dyn GitCtx)>,
) -> Result<bool> {
    let has_commits = || -> Result<bool> {
        let range = format!("{onto}..refs/heads/{branch}");
        Ok(!git.stdout_of(&["rev-list", "--max-count=1", &range, "--"])?.is_empty())
    };
    if let Some((dir, tree)) = tree {
        // The pick is the worktree's: one still stopped there is the user's to finish first.
        if tree.cherry_pick_in_progress()? {
            return Err(usage(defang_line(&format!(
                "the cherry-pick in {dir} is not finished; resolve the conflicts there, `git add` \
                 them, `{COMMIT_RESOLVED}` (and `git cherry-pick --continue` if commits are left \
                 to pick), then run this again"
            ))));
        }
        // Nor is anything else stopped there: a rebase or a merge leaves the branch half made.
        if let Some(op) = tree.operation_in_progress()? {
            return Err(usage(defang_line(&format!(
                "{dir} is in the middle of {}, so {branch} may be half made; finish it or give \
                 it up there first ({}), then run this again",
                op.noun(),
                op.way_out()
            ))));
        }
        // The resolved pick is on the branch only while the worktree is on it.
        let on = tree.current_branch()?;
        if on.as_deref() != Some(branch) {
            let at = on.map_or_else(|| "a detached HEAD".to_owned(), |b| format!("on {b}"));
            return Err(usage(defang_line(&format!(
                "the worktree {dir} is {at}, not {branch}, so what was resolved there may not be \
                 on {branch}; check it out there (`{}`) and run this again",
                support::git_hint(&["checkout", branch])
            ))));
        }
        return has_commits();
    }
    match BackportState::of(git, branch)? {
        Some(BackportState::Picked) => has_commits(),
        Some(BackportState::Picking) | None => {
            let key = format!("branch.{branch}.{KEY_STATE}");
            Err(usage(defang_line(&format!(
                "the worktree holding {branch}'s unfinished pick is gone, so nothing was pushed. \
                 Start over: delete the branch with `{}` and run the backport again. Or, if you \
                 finished the pick on the branch yourself, check it (`{}`), mark it done with \
                 `{}`, and run `--continue` again",
                support::git_hint(&["branch", "-D", branch]),
                support::git_hint(&["log", branch, "--"]),
                support::git_hint(&["config", &key, BackportState::Picked.as_str()]),
            ))))
        }
    }
}

/// The milestone `--continue` asks for: the `-m` typed with it, or else the one recorded on the
/// branch when the backport started, so a bare `--continue` keeps it.
fn requested_milestone(typed: Option<&str>, recorded: Option<String>) -> Option<String> {
    typed.map(str::to_owned).or(recorded)
}

/// The recorded worktree, if it is still there. One already removed (after a clean pick, or by
/// hand) leaves the branch, which still pushes; git is told that this worktree's directory is
/// gone (`worktree remove --force` drops the record of a missing one), never a global
/// `worktree prune`, which would forget every other missing worktree of the clone too.
fn live_worktree(git: &dyn GitCtx, recorded: Option<String>) -> Option<String> {
    let dir = recorded?;
    if Path::new(&dir).is_dir() {
        return Some(dir);
    }
    let _ = git.try_run(&["worktree", "remove", "--force", &dir]);
    None
}

/// Whether this command runs inside `dir`.
fn running_inside(dir: &str) -> bool {
    let canonical = |p: &Path| std::fs::canonicalize(p).ok();
    let here = std::env::current_dir().ok().and_then(|d| canonical(&d));
    match (here, canonical(Path::new(dir))) {
        (Some(here), Some(dir)) => here.starts_with(dir),
        _ => false,
    }
}

/// The backport `--continue` finishes: the branch checked out here (in its worktree), the one
/// `--branch` names, or else the one backport left unfinished in this clone. Each is found by its
/// recorded pull request number (`branch.<name>.gea-backport`), which stays until its pull request
/// is open. Several unfinished are refused, naming them, rather than one guessed.
fn kept_branch(git: &dyn GitCtx, named: Option<&str>) -> Result<Option<String>> {
    let recorded = |branch: &str| -> Result<bool> {
        Ok(git.config_get(&format!("branch.{branch}.{KEY_NUMBER}"))?.is_some())
    };
    if let Some(branch) = named {
        if recorded(branch)? {
            return Ok(Some(branch.to_owned()));
        }
        return Err(usage(defang_line(&format!("{branch} is not an unfinished backport"))));
    }
    if let Some(branch) = git.current_branch()?
        && recorded(&branch)?
    {
        return Ok(Some(branch));
    }
    let suffix = format!(".{KEY_NUMBER}");
    let kept: Vec<String> = git
        .config_get_regexp(&format!("^branch\\..*\\.{KEY_NUMBER}$"))?
        .into_iter()
        .filter_map(|(key, _)| Some(key.strip_prefix("branch.")?.strip_suffix(&suffix)?.to_owned()))
        .collect();
    match kept.as_slice() {
        [] => Ok(None),
        [branch] => Ok(Some(branch.clone())),
        several => Err(usage(defang_line(&format!(
            "{} backports are unfinished: {}; name the one to finish with `--branch`",
            several.len(),
            several.join(", ")
        )))),
    }
}

/// The refusal of a backport branch that records `repo`, which is not owner/name.
fn not_owner_name(repo: &str) -> Error {
    usage(format!(
        "the backport branch records the repository {}, which is not owner/name; finish the \
         cherry-pick and open the pull request by hand",
        gitea_core::types::shown_quoted(repo, gitea_core::types::masked)
    ))
}

/// Pull request `number` of the repository `--keep` recorded (`repo`, on `host`), whatever the
/// checkout or `$GEA_REPO` would resolve. A `--host` or `-R` that names somewhere else is refused
/// rather than read there: the backport branch was cut for this pull request.
async fn recorded(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    repo: &str,
    host: Option<String>,
    number: i64,
) -> Result<common::Found> {
    let slug: RepoSlug = repo.parse().map_err(|_| not_owner_name(repo))?;
    let here = rt.host().to_string();
    let typed = globals.repo.as_ref().is_some_and(|r| !r.slug.same_repo(&slug));
    if typed || host.as_ref().is_some_and(|h| *h != here) {
        let host = host.unwrap_or(here);
        let again =
            gitea_core::error::render::command("pr backport --continue", Some(&host), Some(&slug));
        return Err(usage(format!(
            "this backport is of #{number} in {slug} on {host}; run `{again}`"
        )));
    }
    common::find_in(rt, api, slug, IssueIndex::new(number)).await
}

/// Oldest first, the commits merging the pull request (head `head`, started from `merge_base`)
/// left on the base branch, ending at `merge`. A port of `gt`'s `landedCommits`.
pub fn landed_commits(
    git: &dyn GitCtx,
    merge: &str,
    merge_base: &str,
    head: &str,
) -> Result<Vec<String>> {
    let parents = git.stdout_of(&["rev-list", "--parents", "--max-count=1", merge, "--"])?;
    let parents: Vec<&str> = parents.split_whitespace().skip(1).collect();
    let is_merge = parents.len() > 1;
    // A merge commit that is not the head itself (a fast-forward whose last commit is the pull
    // request's own `git merge main` is the head, and is matched below). Its second parent is the
    // pull request's head for a plain merge (`M^1..M`), or the rebased head for a rebase-merge
    // onto a base that had moved (`M^1..M^2`); either way only the non-merge commits are picked,
    // since a merge commit cannot be cherry-picked whole without `-m`.
    if let [base, second] = parents[..]
        && merge != head
        && base != head
    {
        let range = if second == head {
            format!("{merge}^1..{merge}")
        } else {
            format!("{merge}^1..{merge}^2")
        };
        let merged = git.stdout_of(&["rev-list", "--reverse", "--no-merges", &range, "--"])?;
        let commits: Vec<String> = merged.lines().map(str::to_owned).collect();
        if commits.is_empty() {
            return Err(usage(format!(
                "could not list the commits the merge commit {merge} merged ({range} has none \
                 but merges)"
            )));
        }
        // The pull request's side only: `M` itself, in `M^1..M`, is Gitea's own merge.
        refuse_merges_of_their_own(git, &format!("{merge}^1..{merge}^2"))?;
        return Ok(commits);
    }
    // The fallback is the commit that landed, picked whole: never a merge commit.
    let just_merge = || {
        if is_merge {
            return Err(usage(format!(
                "{merge} is a merge commit, and which of its commits the pull request landed \
                 could not be told apart, so there is no safe set to cherry-pick; backport the \
                 commits yourself"
            )));
        }
        Ok(vec![merge.to_owned()])
    };
    // Gitea did not say where the pull request started: found here as the landed commit's
    // parent against the head; failing that, only a pull request of one commit is picked whole.
    // A fast-forward's landed commit is the head itself, whose parent tells nothing.
    let unknown = || {
        usage(format!(
            "the server reported no merge base for the pull request, and it could not be found \
             here, so which of its commits landed as {merge} cannot be told; backport them \
             yourself with `git cherry-pick`"
        ))
    };
    let found_base;
    let merge_base = if merge_base.is_empty() {
        if merge == head {
            return Err(unknown());
        }
        let parent = format!("{merge}^");
        match git.try_run(&["merge-base", &parent, head]) {
            Ok(out) if out.ok && !out.stdout.trim().is_empty() => {
                found_base = out.stdout.trim().to_owned();
                found_base.as_str()
            }
            _ => {
                let range = format!("{parent}..{head}");
                let count = git
                    .stdout_of(&["rev-list", "--count", "--no-merges", &range, "--"])
                    .ok()
                    .and_then(|c| c.trim().parse::<u64>().ok());
                return if count == Some(1) { just_merge() } else { Err(unknown()) };
            }
        }
    } else {
        merge_base
    };
    let pulled = authored(git, &["--no-merges", &format!("{merge_base}..{head}")])?;
    // A fast-forward lands the head itself: the pull request's own commits, merges left out, are
    // what landed, whatever the head is (a `git merge main` on top included).
    if merge == head && !pulled.is_empty() && pulled.iter().all(|(commit, _)| commit != merge) {
        refuse_merges_of_their_own(git, &format!("{merge_base}..{head}"))?;
        return Ok(pulled.into_iter().map(|(commit, _)| commit).collect());
    }
    if pulled.len() < 2 {
        return just_merge();
    }
    let max = format!("--max-count={}", pulled.len());
    // Without merges, as the pull request's commits are listed: a merge of the base into the
    // branch, fast-forwarded with the rest, would otherwise stop the walk short. Bounded by the
    // merge base, so it never reaches commits the base had before the pull request, one of
    // which could match a pull request's commit by author and subject. (Matching by patch-id
    // too would cost a diff per commit on both sides; the bound is what rules out the base's.)
    let not_before = format!("^{merge_base}");
    let landed = authored(git, &["--first-parent", &max, "--no-merges", merge, &not_before])?;
    // A rebase drops the commits whose changes the base branch already has, so the run can lack
    // some of the pull request's commits: walk both backwards, matching by author and subject.
    let mut commits = Vec::new();
    let mut next = pulled.len();
    let mut past_the_start = false;
    for (commit, who) in landed.iter().rev() {
        while next > 0 && pulled[next - 1].1 != *who {
            next -= 1;
        }
        if next == 0 {
            past_the_start = true;
            break;
        }
        commits.push(commit.clone());
        next -= 1;
    }
    if commits.is_empty() {
        return just_merge();
    }
    // The walk ran out of history before reaching below the pull request's oldest commit: what
    // landed cannot be told apart from what is missing, and a backport of part of it would say
    // nothing of the rest.
    if !past_the_start && next > 0 {
        return Err(usage(format!(
            "could not match {next} of the pull request's commits to what landed on the base \
             branch, so the backport would be incomplete"
        ))
        .with_hint(
            "in a shallow clone, fetch the history first with `git fetch --unshallow`, then run \
             the backport again",
        ));
    }
    commits.reverse();
    Ok(commits)
}

/// Refuse a backport whose `range` holds a merge commit with a change of its own.
///
/// Only the commits around a merge are picked (it cannot be cherry-picked whole without `-m`,
/// which would bring the other side's commits too), so what the merge itself changed — a conflict
/// it resolved, an edit made in it — would be left out of the backport without a word. A merge
/// that changed nothing of its own (its tree is what git merges its parents to) loses nothing and
/// is passed over, so merging the base into the branch to update it is fine. One whose own
/// changes cannot be told (an octopus, a git before 2.38 without `merge-tree --write-tree`) is
/// refused too.
fn refuse_merges_of_their_own(git: &dyn GitCtx, range: &str) -> Result<()> {
    let merges = git.stdout_of(&["rev-list", "--merges", "--parents", range, "--"])?;
    // `merge-tree --write-tree`, which tells a merge's own changes, is git 2.38's.
    let old_git =
        git.git_version().is_some_and(|v| v < gitea_core::context::git::GitVersion(2, 38));
    let mut own: Vec<(String, String)> = Vec::new();
    // Each with why it could not be checked, which says whether it ever can be.
    let mut unchecked: Vec<((String, String), Unchecked)> = Vec::new();
    for line in merges.lines() {
        let ids: Vec<&str> = line.split_whitespace().collect();
        let Some((merge, parents)) = ids.split_first() else { continue };
        let verdict = match parents {
            [first, second] if !old_git => clean_merge(git, merge, first, second)?,
            [_, _] => Err(Unchecked::OldGit),
            _ => Err(Unchecked::Octopus),
        };
        if verdict == Ok(true) {
            continue;
        }
        let subject = git.stdout_of(&["log", "--max-count=1", "--format=%s", merge, "--"])?;
        let commit = ((*merge).to_owned(), subject);
        match verdict {
            Ok(_) => own.push(commit),
            Err(why) => unchecked.push((commit, why)),
        }
    }
    let by_hand = "backport it by hand (`git cherry-pick -x -m 1 <merge>` takes a merge's \
                   changes along with its side's)";
    let unchecked_said = (!unchecked.is_empty()).then(|| {
        let listed: Vec<String> = unchecked
            .iter()
            .take(10)
            .map(|(commit, why)| {
                format!("{} ({})", support::name_commits(std::slice::from_ref(commit)), why.said())
            })
            .collect();
        let more = unchecked.len().saturating_sub(listed.len());
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        format!(
            "{} merge commit(s) that could not be checked for changes of their own: {}{more}",
            unchecked.len(),
            listed.join("; ")
        )
    });
    if !own.is_empty() {
        let also = unchecked_said.map(|u| format!(" They also include {u}.")).unwrap_or_default();
        return Err(usage(format!(
            "the pull request's commits include {} merge commit(s) with changes of their own (a \
             resolved conflict, or an edit made in the merge): {}; picking the commits around \
             them would leave those changes out of the backport.{also} Instead, {by_hand}",
            own.len(),
            support::name_commits(&own)
        )));
    }
    let Some(unchecked_said) = unchecked_said else { return Ok(()) };
    // "Make them checkable" only where each can be.
    let or_checkable = if unchecked.iter().all(|(_, why)| why.fixable()) {
        ", or make them checkable and run this again"
    } else {
        ""
    };
    Err(usage(format!(
        "the pull request's commits include {unchecked_said}. Picking the commits around them \
         could leave such a change out, so {by_hand}{or_checkable}"
    )))
}

/// Why a merge commit could not be checked for changes of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unchecked {
    /// More than two parents: `merge-tree` merges two.
    Octopus,
    /// A git known to be older than 2.38.
    OldGit,
    /// A git of unknown version without `merge-tree --write-tree`.
    NoWriteTree,
    /// `merge-tree` could not merge the parents: one this clone lacks, most likely.
    Unmergeable,
    /// The merge's own tree could not be read.
    NoTree,
    /// Its parents have no history in common, which `merge-tree` refuses to merge.
    Unrelated,
}

impl Unchecked {
    fn said(self) -> &'static str {
        match self {
            Self::Octopus => "an octopus merge, which git cannot check",
            Self::OldGit => "needs git 2.38 or later, for `merge-tree --write-tree`",
            Self::NoWriteTree => {
                "this git has no `merge-tree --write-tree`, which git 2.38 or later has"
            }
            Self::Unmergeable => {
                "git could not merge its parents; in a shallow clone, fetch them with `git fetch \
                 --unshallow`"
            }
            Self::NoTree => "its own tree could not be read",
            Self::Unrelated => "its parents share no history, which git will not merge to compare",
        }
    }

    /// Whether a known step makes it checkable: a newer git, or the history fetched.
    fn fixable(self) -> bool {
        matches!(self, Self::OldGit | Self::NoWriteTree | Self::Unmergeable)
    }
}

/// Whether `merge`'s tree is exactly what git merges `first` and `second` to: a merge with no
/// change of its own (`Ok(true)`); one git merges with conflicts, or to another tree, has changes
/// of its own (`Ok(false)`); [`Unchecked`] when that could not be told.
fn clean_merge(
    git: &dyn GitCtx,
    merge: &str,
    first: &str,
    second: &str,
) -> Result<std::result::Result<bool, Unchecked>> {
    let merged = git.try_run(&["merge-tree", "--write-tree", first, second])?;
    // Exit 0 is a clean merge, 1 a conflicted one; a git without `--write-tree` says so (129,
    // its usage); anything else no merge at all.
    match merged.code {
        Some(0) => {}
        Some(1) => return Ok(Ok(false)),
        Some(129) => return Ok(Err(Unchecked::NoWriteTree)),
        // An older git takes `--write-tree` for an option it lacks, or for a revision.
        _ if merged.stderr.contains("unknown option")
            || (merged.stderr.contains("unknown rev")
                && merged.stderr.contains("--write-tree")) =>
        {
            return Ok(Err(Unchecked::NoWriteTree));
        }
        _ if merged.stderr.contains("unrelated histories") => {
            return Ok(Err(Unchecked::Unrelated));
        }
        _ => return Ok(Err(Unchecked::Unmergeable)),
    }
    let Some(tree) = merged.stdout.lines().next().map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(Err(Unchecked::Unmergeable));
    };
    let ours = git.try_run(&["rev-parse", "--verify", "--quiet", &format!("{merge}^{{tree}}")])?;
    Ok(if ours.ok { Ok(ours.stdout.trim() == tree) } else { Err(Unchecked::NoTree) })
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
    // Every argument a revision, never a path that happens to share its name.
    argv.push("--");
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
        let merge = FakeGit::repo().with_response(out("M B1 H")).with_response(out("c1\nc2"));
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
        let bare = FakeGit::repo()
            .with_response(out("S P1"))
            .with_response(GitOutput::failure(1, "")) // merge-base: none
            .with_response(out("1")); // the head's one commit beyond S's parent
        assert_eq!(landed_commits(&bare, "S", "", "H").unwrap(), ["S"]);
    }

    /// Bug this prevents: a fast-forward of `c1` then `git merge main` (the head, a merge
    /// commit, is what landed) refused as "a merge commit", though it is plain which commit the
    /// pull request brought: `c1`. A fast-forward lands the head itself, so its commits are the
    /// pull request's own, merges left out.
    #[test]
    fn a_fast_forward_whose_head_merged_the_base_picks_its_one_commit() {
        let git = FakeGit::repo()
            .with_response(out("M c1 main")) // M = git merge main, the head itself
            .with_response(out("commit c1\nal 1 one")); // what the pull request brought
        assert_eq!(landed_commits(&git, "M", "B", "M").unwrap(), ["c1"]);
    }

    /// Bug this prevents: a backport handing git a merge commit or merge base the server named
    /// as something other than a commit id (`--all`, `HEAD~3`, `main`), which git reads as a
    /// revision, or as an option. Each must be a full object id; only the merge base may be
    /// missing.
    #[test]
    fn the_merge_commit_and_base_must_be_object_ids() {
        let id = "a".repeat(40);
        let pr = |merge: &str, base: &str| PullRequest {
            number: 7.into(),
            merged: true,
            merge_commit_sha: merge.to_owned(),
            merge_base: base.to_owned(),
            ..Default::default()
        };
        assert!(merged_ids(&pr(&id, &id)).is_ok());
        assert!(merged_ids(&pr(&id, "")).is_ok(), "no merge base: found locally");
        for (merge, base) in [("--all", ""), ("m1", ""), (id.as_str(), "main"), ("", "")] {
            let e = merged_ids(&pr(merge, base)).expect_err(merge);
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(!e.to_string().contains("  "), "one sentence: {e}");
        }
    }

    /// Bug this prevents: `GIT_DIR=~/.dotfiles GIT_WORK_TREE=~ gea pr backport`, a bare
    /// repository whose work tree is elsewhere, failing to find where its worktrees go: the
    /// common directory was asked with `-C <work tree>`, where gea then dropped the repository
    /// the environment names, and the work tree alone is no repository. Asked of the repository
    /// itself, it is the bare one.
    #[test]
    fn a_repository_named_in_the_environment_keeps_its_worktrees() {
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let bare = scratch.path().join("dotfiles.git");
        let home = scratch.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let sh = |args: &[&str]| {
            let mut git = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(git.current_dir(scratch.path()));
            let out = git
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_DIR", &bare)
                .env("GIT_WORK_TREE", &home)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let init = gea_testenv::git()
            .args(["init", "-q", "--bare", "-b", "main"])
            .arg(&bare)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .status()
            .unwrap();
        assert!(init.success());
        std::fs::write(home.join(".rc"), "x\n").unwrap();
        sh(&["add", ".rc"]);
        sh(&["commit", "-q", "-m", "rc"]);
        // The common directory too, as a hook is given it: one left in the environment of
        // whoever runs the tests would otherwise outrank the bare repository's own.
        let git = gitea_core::context::git::GitCli::new()
            .with_inherited_env("GIT_DIR", &bare)
            .with_inherited_env("GIT_WORK_TREE", &home)
            .with_inherited_env("GIT_COMMON_DIR", &bare);
        let canonical = |p: &Path| p.canonicalize().unwrap();
        assert_eq!(canonical(&common_dir(&git).expect("found")), canonical(&bare));
    }

    /// Bug this prevents: a refusal of a base branch git would not take carrying a run of
    /// spaces in the middle of its sentence, where a line continuation had been lost.
    #[test]
    fn a_refused_base_branch_reads_as_one_sentence() {
        let pr = PullRequest {
            number: 7.into(),
            base: Some(gitea_model::PrBranchInfo { r#ref: "-f".into(), ..Default::default() }),
            ..Default::default()
        };
        let e = base_branch(&pr).unwrap_err();
        assert!(!e.to_string().contains("  "), "one sentence: {e}");
        assert!(e.to_string().contains("branch name git accepts"), "{e}");
    }

    /// Bug this prevents: a merged pull request with no base branch fetched as `refs/heads/`,
    /// failing with git's words. It is refused before anything runs.
    #[test]
    fn a_pull_request_with_no_base_branch_is_refused() {
        let mut pr = PullRequest { number: 7.into(), ..Default::default() };
        let e = base_branch(&pr).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("which branch #7 was merged into"), "{e}");
        pr.base = Some(gitea_model::PrBranchInfo { r#ref: " ".into(), ..Default::default() });
        assert!(base_branch(&pr).is_err());
        pr.base = Some(gitea_model::PrBranchInfo { r#ref: "main".into(), ..Default::default() });
        assert_eq!(base_branch(&pr).unwrap(), "main");
    }

    /// Bug this prevents: a pull request whose merge base Gitea did not report backported as
    /// the commit that landed alone, though it may have been several. The base is found with
    /// `git merge-base` (the landed commit's parent against the head); failing that, only a
    /// pull request of one commit is picked whole, and a fast-forward, whose landed commit is the
    /// head itself, is refused.
    #[test]
    fn an_unreported_merge_base_is_found_or_the_backport_refused() {
        let pulled = "commit h1\nal 1 one\ncommit h2\nal 2 two";
        let rebased = FakeGit::repo()
            .with_response(out("r2 P")) // r2, a rebase's last commit
            .with_response(out("B")) // merge-base r2^ H
            .with_response(out(pulled))
            .with_response(out("commit r1\nal 1 one\ncommit r2\nal 2 two"));
        assert_eq!(landed_commits(&rebased, "r2", "", "H").unwrap(), ["r1", "r2"]);
        let lines = rebased.command_lines().join("\n");
        assert!(lines.contains("merge-base r2^ H"), "{lines}");

        let several = FakeGit::repo()
            .with_response(out("S P1"))
            .with_response(GitOutput::failure(1, "")) // merge-base: none
            .with_response(out("3"));
        let e = landed_commits(&several, "S", "", "H").expect_err("three commits");
        assert!(e.to_string().contains("merge base"), "{e}");

        let fast_forward = FakeGit::repo().with_response(out("H c1"));
        let e = landed_commits(&fast_forward, "H", "", "H").expect_err("which landed?");
        assert!(e.to_string().contains("merge base"), "{e}");
    }

    /// Bug this prevents: a rebase-merge (the branch rebased onto a base that had moved, then a
    /// merge commit) matched as a fast-forward, walking the base's first-parent line, which
    /// holds none of the rebased commits. Its second parent is the rebased head, not the pull
    /// request's: the commits are `M^1..M^2`'s, merges left out. A plain merge (second parent
    /// the head) still takes `M^1..M`.
    #[test]
    fn a_rebase_merge_takes_the_rebased_commits() {
        let git = FakeGit::repo().with_response(out("M B1 R2")).with_response(out("r1\nr2"));
        assert_eq!(landed_commits(&git, "M", "B", "H").unwrap(), ["r1", "r2"]);
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("rev-list --reverse --no-merges M^1..M^2"), "{lines}");

        let plain = FakeGit::repo().with_response(out("M B1 H")).with_response(out("c1\nc2"));
        assert_eq!(landed_commits(&plain, "M", "B", "H").unwrap(), ["c1", "c2"]);
        let lines = plain.command_lines().join("\n");
        assert!(lines.contains("rev-list --reverse --no-merges M^1..M --"), "{lines}");
        assert!(!lines.contains("--no-merges M^1..M^2"), "{lines}");
    }

    /// Bug this prevents, with real git: a pull request that merged the base into itself and
    /// resolved a conflict there, merged with a merge commit, backported as the commits around
    /// that merge, so the resolution (the merge's own change) was silently missing from the
    /// backport. Refused, naming the merge; a merge that changed nothing of its own (the base
    /// merged in cleanly) loses nothing, and the backport goes ahead.
    #[test]
    fn a_merge_with_changes_of_its_own_in_the_pull_request_is_refused() {
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let root = scratch.path();
        let sh = |args: &[&str]| -> String {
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
        let write = |file: &str, text: &str| std::fs::write(root.join(file), text).unwrap();
        let commit = |file: &str, text: &str, message: &str| {
            write(file, text);
            sh(&["add", file]);
            sh(&["commit", "-q", "-m", message]);
        };
        // The base and the branch both change `a`; the branch merges the base in, resolving it.
        sh(&["init", "-q", "-b", "main"]);
        commit("a", "base\n", "base");
        let base = sh(&["rev-parse", "HEAD"]);
        sh(&["checkout", "-q", "-b", "feature"]);
        commit("a", "feature\n", "c1");
        sh(&["checkout", "-q", "main"]);
        commit("a", "main\n", "m1");
        commit("other", "x\n", "m2");
        sh(&["checkout", "-q", "feature"]);
        sh(&["merge", "-q", "main"]);
        commit("a", "resolved\n", "merge main, resolving a");
        let resolved = sh(&["rev-parse", "HEAD"]);
        commit("b", "b\n", "c2");
        let head = sh(&["rev-parse", "HEAD"]);
        sh(&["checkout", "-q", "main"]);
        sh(&["merge", "-q", "--no-ff", "-m", "Merge feature", "feature"]);
        let merge = sh(&["rev-parse", "HEAD"]);
        let git = gitea_core::context::git::GitCli::in_dir(root);
        let e = landed_commits(&git, &merge, &base, &head).expect_err("a merge of its own");
        let said = e.to_string();
        assert!(said.contains("1 merge commit(s) with changes of their own"), "{said}");
        assert!(said.contains(&resolved[..12]) && said.contains("resolving a"), "{said}");

        // The same, with the base merged in cleanly: nothing of the merge's own to lose.
        sh(&["checkout", "-q", "-b", "clean", &base]);
        commit("c", "c\n", "d1");
        let d1 = sh(&["rev-parse", "HEAD"]);
        sh(&["merge", "-q", "-m", "update from main", &merge]);
        commit("d", "d\n", "d2");
        let d2 = sh(&["rev-parse", "HEAD"]);
        sh(&["checkout", "-q", "main"]);
        sh(&["merge", "-q", "--no-ff", "-m", "Merge clean", "clean"]);
        let landed = sh(&["rev-parse", "HEAD"]);
        assert_eq!(landed_commits(&git, &landed, &base, &d2).unwrap(), [d1, d2]);
    }

    /// Bug this prevents: Gitea's own merge commit `M`, in `M^1..M`, checked as if it were one of
    /// the pull request's merges, so every merged pull request's backport was refused on a git
    /// without `merge-tree --write-tree` (before 2.38). Only the pull request's side, `M^1..M^2`,
    /// is checked.
    #[test]
    fn only_the_pull_requests_own_merges_are_checked() {
        let git = FakeGit::repo().with_response(out("M B1 H")).with_response(out("c1\nc2"));
        assert_eq!(landed_commits(&git, "M", "B", "H").unwrap(), ["c1", "c2"]);
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("rev-list --merges --parents M^1..M^2 --"), "{lines}");
        assert!(!lines.contains("rev-list --merges --parents M^1..M --"), "{lines}");
    }

    /// Bug this prevents: a merge refused as one "with changes of its own" on a git before 2.38,
    /// which has no `merge-tree --write-tree` to tell, so the refusal was wrong about why. It
    /// says the merge could not be checked on this git, and names the version that can.
    #[test]
    fn a_merge_an_old_git_cannot_check_is_said_so() {
        let git = FakeGit::repo()
            .with_version("git version 2.34.1")
            .with_response(out("M P1 P2")) // rev-list --merges --parents
            .with_response(out("merge main")); // its subject
        let e = refuse_merges_of_their_own(&git, "a..b").expect_err("cannot tell");
        let said = e.to_string();
        assert!(said.contains("git 2.38"), "{said}");
        assert!(said.contains("could not be checked"), "{said}");
        assert!(!git.command_lines().iter().any(|l| l.starts_with("merge-tree")), "not asked");
    }

    /// Bug this prevents: a merge gea could not check (an octopus, or `merge-tree` failing as in
    /// a shallow clone missing a parent) refused as one "with changes of its own", which nobody
    /// had found. It is said to be unchecked, with how to make it checkable; a merge git found
    /// in conflict (`merge-tree` exit 1) is one with changes of its own, as before.
    #[test]
    fn a_merge_that_could_not_be_checked_is_said_so() {
        let octopus = FakeGit::repo()
            .with_response(out("M P1 P2 P3")) // rev-list --merges --parents
            .with_response(out("octopus")); // its subject
        let said = refuse_merges_of_their_own(&octopus, "a..b").expect_err("unchecked").to_string();
        assert!(said.contains("could not be checked") && said.contains("octopus"), "{said}");
        assert!(!said.contains("with changes of their own"), "{said}");

        let shallow = FakeGit::repo()
            .with_response(out("M P1 P2"))
            .with_response(GitOutput::failure(128, "fatal: unknown commit P2")) // merge-tree
            .with_response(out("merge main"));
        let said = refuse_merges_of_their_own(&shallow, "a..b").expect_err("unchecked").to_string();
        assert!(said.contains("could not be checked"), "{said}");
        assert!(said.contains("git fetch --unshallow"), "{said}");

        let conflicted = FakeGit::repo()
            .with_response(out("M P1 P2"))
            .with_response(GitOutput::failure(1, "").with_stdout("tree1\n")) // merge-tree: conflicts
            .with_response(out("merge main"));
        let said = refuse_merges_of_their_own(&conflicted, "a..b").expect_err("own").to_string();
        assert!(said.contains("with changes of their own"), "{said}");
    }

    /// Bug this prevents: one reason given for every unchecked merge (an octopus told to fetch
    /// with `--unshallow`), and the unchecked ones left unsaid beside a merge with changes of its
    /// own, so the next run stopped on them. Each has its own reason, and both are said.
    #[test]
    fn each_unchecked_merge_says_why() {
        let both = FakeGit::repo()
            .with_response(out("M1 P1 P2 P3\nM2 P4 P5")) // rev-list --merges --parents
            .with_response(out("octopus")) // M1's subject
            .with_response(GitOutput::failure(128, "fatal: unknown commit P5")) // M2's merge-tree
            .with_response(out("shallow merge")); // M2's subject
        let said = refuse_merges_of_their_own(&both, "a..b").expect_err("unchecked").to_string();
        assert!(said.contains("octopus (an octopus merge, which git cannot check)"), "{said}");
        assert!(said.contains("shallow merge (git could not merge its parents"), "{said}");
        let old = FakeGit::repo()
            .with_version("git version 2.34.1")
            .with_response(out("M1 P1 P2 P3\nM2 P4 P5"))
            .with_response(out("octopus"))
            .with_response(out("two parents"));
        let said = refuse_merges_of_their_own(&old, "a..b").expect_err("unchecked").to_string();
        assert!(said.contains("octopus (an octopus merge, which git cannot check)"), "{said}");
        assert!(said.contains("two parents (needs git 2.38 or later"), "{said}");
        let mixed = FakeGit::repo()
            .with_response(out("M1 P1 P2\nM2 P1 P2 P3"))
            .with_response(GitOutput::failure(1, "").with_stdout("tree1\n")) // M1: conflicts
            .with_response(out("resolved"))
            .with_response(out("octopus"));
        let said = refuse_merges_of_their_own(&mixed, "a..b").expect_err("own").to_string();
        assert!(said.contains("with changes of their own") && said.contains("resolved"), "{said}");
        assert!(said.contains("could not be checked") && said.contains("octopus"), "{said}");
    }

    /// Bug this prevents: "make them checkable" said of an octopus, which never is, and the
    /// `--unshallow` advice given for a merge whose tree could not be read, or for a git of
    /// unknown version with no `merge-tree --write-tree`. Each has its own reason, and only
    /// merges that can all be made checkable are told so.
    #[test]
    fn only_merges_that_can_be_made_checkable_are_told_so() {
        let octopus = FakeGit::repo()
            .with_response(out("M P1 P2 P3")) // rev-list --merges --parents
            .with_response(out("octopus")); // its subject
        let said = refuse_merges_of_their_own(&octopus, "a..b").expect_err("unchecked").to_string();
        assert!(!said.contains("make them checkable"), "{said}");
        let no_tree = FakeGit::repo()
            .with_response(out("M P1 P2"))
            .with_response(out("tree1\n")) // merge-tree: clean; no `M^{tree}` to compare
            .with_response(out("merge main"));
        let said = refuse_merges_of_their_own(&no_tree, "a..b").expect_err("unchecked").to_string();
        assert!(said.contains("merge main (its own tree could not be read)"), "{said}");
        assert!(!said.contains("--unshallow"), "{said}");
        let unknown = FakeGit::repo()
            .with_version("git version custom")
            .with_response(out("M P1 P2"))
            .with_response(GitOutput::failure(129, "error: unknown option `write-tree'"))
            .with_response(out("merge main"));
        let said = refuse_merges_of_their_own(&unknown, "a..b").expect_err("unchecked").to_string();
        assert!(said.contains("merge main (this git has no `merge-tree --write-tree`"), "{said}");
        assert!(!said.contains("--unshallow") && said.contains("make them checkable"), "{said}");
        // Bug this prevents: an older git reading `--write-tree` as a revision (exit 128) told
        // to fetch with `--unshallow`, and parents with no history in common the same.
        let as_a_rev = FakeGit::repo()
            .with_version("git version custom")
            .with_response(out("M P1 P2"))
            .with_response(GitOutput::failure(128, "fatal: unknown rev --write-tree"))
            .with_response(out("merge main"));
        let said =
            refuse_merges_of_their_own(&as_a_rev, "a..b").expect_err("unchecked").to_string();
        assert!(said.contains("merge main (this git has no `merge-tree --write-tree`"), "{said}");
        let unrelated = FakeGit::repo()
            .with_response(out("M P1 P2"))
            .with_response(GitOutput::failure(128, "fatal: refusing to merge unrelated histories"))
            .with_response(out("merge main"));
        let said =
            refuse_merges_of_their_own(&unrelated, "a..b").expect_err("unchecked").to_string();
        assert!(said.contains("merge main (its parents share no history"), "{said}");
        assert!(!said.contains("--unshallow") && !said.contains("make them checkable"), "{said}");
    }

    /// A merge commit is never picked whole (that needs `-m`, and picks the base's side too):
    /// where the only answer left would be the merge commit itself, the backport is refused.
    #[test]
    fn a_merge_commit_is_never_the_pick() {
        // The head is a merge of the base, fast-forwarded, and the pull request brought no
        // commit of its own beside it.
        let git = FakeGit::repo().with_response(out("M c1 main")).with_response(out(""));
        let e = landed_commits(&git, "M", "B", "M").expect_err("only a merge commit");
        assert!(e.to_string().contains("merge commit"), "{e}");
        // No merge base to compare with, and a merge commit: refused too.
        let bare = FakeGit::repo().with_response(out("M c1 main"));
        assert!(landed_commits(&bare, "M", "", "M").is_err());
    }

    /// Bug this prevents: a fast-forward-only merge whose last commit is the pull request's own
    /// `git merge main` taken for a merge commit, so the backport was whatever `M^1..M` held:
    /// the base's commits, not the pull request's. Only a commit whose second parent is the pull
    /// request's head (and whose first is not) merged it; any other is matched as a
    /// fast-forward or rebase is.
    #[test]
    fn a_fast_forwarded_merge_of_the_base_is_not_a_merge_commit() {
        let pulled = "commit c1\nal 1 one\ncommit c2\nal 2 two";
        let git = FakeGit::repo()
            .with_response(out("M c2 main")) // M = git merge main, the head itself
            .with_response(out(pulled))
            .with_response(out("")); // rev-list --merges: M is the base's, merged cleanly
        assert_eq!(landed_commits(&git, "M", "B", "M").unwrap(), ["c1", "c2"]);
        let lines = git.command_lines().join("\n");
        assert!(!lines.contains("M^1..M"), "{lines}");
    }

    /// Bug this prevents: a fast-forward merge of c1, c2, M (a merge of the base into the
    /// branch), c3 backporting c3 alone: the walk down the base met M, which the pull request's
    /// commits (listed without merges) cannot match, and stopped. Merges are skipped on both
    /// sides. A walk that runs out before every commit of the pull request is accounted for (a
    /// shallow history) is refused, not cut short.
    #[test]
    fn a_merge_inside_the_pull_request_does_not_stop_the_walk() {
        let pulled = "commit c1\nal 1 one\ncommit c2\nal 2 two\ncommit c3\nal 3 three";
        let git = FakeGit::repo()
            .with_response(out("c3 P"))
            .with_response(out(pulled))
            .with_response(out(pulled));
        assert_eq!(landed_commits(&git, "c3", "B", "H").unwrap(), ["c1", "c2", "c3"]);
        let walk = git.command_lines().into_iter().find(|l| l.contains("--first-parent")).unwrap();
        assert!(walk.contains("--no-merges"), "{walk}");
        // Bounded by the merge base: the walk never reaches commits the base had before the
        // pull request, which could match one of its commits by author and subject.
        assert!(walk.ends_with("c3 ^B --"), "{walk}");

        let short = FakeGit::repo()
            .with_response(out("c3 P"))
            .with_response(out(pulled))
            .with_response(out("commit c2\nal 2 two\ncommit c3\nal 3 three"));
        let e = landed_commits(&short, "c3", "B", "H").expect_err("c1 unaccounted for");
        let said = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(said.contains("--unshallow") && said.contains("could not match 1"), "{said}");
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

    static HOST: std::sync::LazyLock<HostKey> =
        std::sync::LazyLock::new(|| HostKey::parse("h").expect("a host"));
    static SLUG: std::sync::LazyLock<RepoSlug> =
        std::sync::LazyLock::new(|| RepoSlug::new("o", "r"));
    static RESUME: std::sync::LazyLock<Command> = std::sync::LazyLock::new(|| {
        render::command_with("pr backport --continue", &[], Some("h"), Some(&SLUG))
    });

    fn job<'a>(git: &'a FakeGit, picks: &'a [String]) -> Job<'a> {
        Job {
            git,
            remote: "origin",
            push_to: "origin",
            number: 42,
            picks,
            to: "release/1",
            branch: "backport-42-release-1",
            host: &HOST,
            slug: &SLUG,
            milestone: None,
        }
    }

    /// Bug this prevents: a backport fetched through one remote and pushed through another
    /// (`remote.<name>.pushurl`) naming the fetch remote where it says the server already has
    /// the branch, and advising `git push <fetch remote> --delete`, which deletes it elsewhere or
    /// nowhere. Every push, refusal and hint about the server's branch names the push remote.
    #[test]
    fn the_server_branch_is_the_push_remotes() {
        let picks = vec!["c1".to_owned()];
        // `ls-remote <name>` asks the remote's fetch URL: the push URL is asked, by URL.
        let pushes = "https://push.test/o/r.git";
        let git = FakeGit::repo()
            .with_split_remote("pushes", "https://fetch.test/o/r.git", pushes)
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("onto^{commit}")
            .with_advertised("refs/heads/backport-42-release-1", "theirs");
        let job = Job { remote: "upstream", push_to: "pushes", ..job(&git, &picks) };
        let e = job.start().expect_err("the server has the branch");
        let said = e.to_string();
        assert!(said.contains(&format!("{pushes} already has a branch")), "{said}");
        assert!(said.contains("git push pushes --delete backport-42-release-1"), "{said}");
        let lines = git.command_lines().join("\n");
        let asked = format!("ls-remote {pushes} refs/heads/backport-42-release-1");
        assert!(lines.contains(&asked), "{lines}");
        assert!(lines.contains("fetch upstream refs/heads/release/1"), "{lines}");
    }

    /// Bug this prevents: a backport stopped by a push URL `ls-remote` could not reach directly
    /// (an `insteadOf` only the remote's name carries, a credential helper keyed on it), though
    /// the push itself would go. It asks through the remote's name instead, which, for a remote
    /// that fetches from where it pushes, is the push target's answer; when that fails too, the
    /// push will say, so the backport goes on.
    #[test]
    fn a_push_url_ls_remote_cannot_reach_is_asked_through_the_remote() {
        let picks = vec!["c1".to_owned()];
        let url = "https://forge.test/o/r.git";
        let base = || {
            FakeGit::repo()
                .with_remote("pushes", url)
                .with_unreachable(url)
                .with_advertised("refs/heads/release/1", "onto")
                .with_rev("onto^{commit}")
        };
        let git = base();
        let first = Job { remote: "upstream", push_to: "pushes", ..job(&git, &picks) };
        assert!(matches!(first.start(), Ok(Started::At { .. })), "{:?}", git.command_lines());
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("ls-remote pushes refs/heads/backport-42-release-1"), "{lines}");
        // The name asks the URL the push goes to: a branch there is refused, as asked directly.
        let git = base().with_advertised("refs/heads/backport-42-release-1", "theirs");
        let taken = Job { remote: "upstream", push_to: "pushes", ..job(&git, &picks) };
        let said = taken.start().expect_err("the push target has the branch").to_string();
        assert!(said.contains("already has a branch"), "{said}");
        // Neither reachable: on to the push, which says what is wrong.
        let git = base().with_unreachable("pushes");
        let second = Job { remote: "upstream", push_to: "pushes", ..job(&git, &picks) };
        assert!(matches!(second.start(), Ok(Started::At { .. })), "{:?}", git.command_lines());
        // Bug this prevents: a remote that answered and refused the credentials (HTTP 403)
        // gone past as unreachable. That is its answer, and the backport stops on it.
        let git = base().with_refusing("pushes");
        let refused = Job { remote: "upstream", push_to: "pushes", ..job(&git, &picks) };
        let said = refused.start().expect_err("refused").to_string();
        assert!(!said.contains("already has a branch"), "{said}");
        let git = FakeGit::repo()
            .with_remote("pushes", url)
            .with_refusing(url)
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("onto^{commit}");
        let refused = Job { remote: "upstream", push_to: "pushes", ..job(&git, &picks) };
        assert!(refused.start().is_err(), "{:?}", git.command_lines());
    }

    /// Bug this prevents: an unreachable push URL's warning saying only "Git command failed:
    /// git ls-remote …", not what git said (a host that does not resolve, say).
    #[test]
    fn an_unreachable_push_urls_warning_says_what_git_said() {
        let e = FakeGit::repo()
            .with_unreachable("https://h/o/r.git")
            .ls_remote_ref("https://h/o/r.git", "refs/heads/x")
            .expect_err("unreachable");
        let said = unknown_branch_warning("https://h/o/r.git", "x", &e);
        assert!(said.contains("Could not resolve host"), "{said}");
    }

    /// Bug this prevents: the by-name fallback asking a remote with its own `pushurl`, whose
    /// name `ls-remote` takes to the fetch URL: an answer about another server. It is not asked.
    #[test]
    fn a_separate_push_url_is_never_asked_through_the_remotes_name() {
        let picks = vec!["c1".to_owned()];
        let pushes = "https://push.test/o/r.git";
        let git = FakeGit::repo()
            .with_split_remote("pushes", "https://fetch.test/o/r.git", pushes)
            .with_unreachable(pushes)
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("onto^{commit}")
            .with_advertised("refs/heads/backport-42-release-1", "theirs");
        let job = Job { remote: "upstream", push_to: "pushes", ..job(&git, &picks) };
        assert!(matches!(job.start(), Ok(Started::At { .. })), "{:?}", git.command_lines());
        let lines = git.command_lines().join("\n");
        assert!(!lines.contains("ls-remote pushes "), "{lines}");
    }

    /// Bug this prevents: a remote URL's credentials (`https://ci:token@…`) printed in a refusal
    /// and in a hint meant to be pasted into a bug report. Every URL said is redacted, and a hint
    /// names the remote where git takes a name; where it needs the URL, it says it is redacted.
    #[test]
    fn a_remote_urls_credentials_are_never_said() {
        let secret = "glpat-s3cr3t";
        let picks = vec!["c1".to_owned()];
        let git = FakeGit::repo()
            .with_split_remote(
                "pushes",
                "https://fetch.test/o/r.git",
                &format!("https://ci:{secret}@push.test/o/r.git"),
            )
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("onto^{commit}")
            .with_advertised("refs/heads/backport-42-release-1", "theirs");
        let job = Job { remote: "upstream", push_to: "pushes", ..job(&git, &picks) };
        let said = job.start().expect_err("there already").to_string();
        assert!(!said.contains(secret), "{said}");
        assert!(said.contains("git push pushes --delete backport-42-release-1"), "{said}");

        let host = HostKey::parse("forge.test").unwrap();
        let target = gitea_core::context::remote_url::RemoteTarget { key: &host, ssh_host: None };
        let found = common::Found { slug: RepoSlug::new("o", "r"), pr: PullRequest::default() };
        let git = FakeGit::repo().with_split_remote(
            "origin",
            &format!("https://ci:{secret}@forge.test/o/r.git"),
            &format!("https://ci:{secret}@forge.test/me/fork.git"),
        );
        let said = push_remote_in(&git, target, &found).expect_err("none pushes here").to_string();
        assert!(!said.contains(secret), "{said}");
        assert!(said.contains("redacted"), "{said}");
    }

    /// Bug this prevents: a backport pushed through a push-only remote with `-u`, so the branch
    /// tracked that remote and the next `git pull` fetched from where it only pushes. Through
    /// another remote than the one it fetches from, the branch fetches from that one and pushes
    /// to the other (`branch.<name>.remote` and `.pushRemote`); through one remote, `-u` as ever.
    #[test]
    fn a_backport_pushed_through_another_remote_tracks_the_fetch_remote() {
        let git = FakeGit::repo();
        push_backport(&git, "pushes", "upstream", "b").unwrap();
        let lines = git.command_lines();
        assert!(lines.iter().any(|l| l == "push pushes refs/heads/b:refs/heads/b"), "{lines:?}");
        let config = git.config_snapshot();
        assert_eq!(config.get("branch.b.remote").map(String::as_str), Some("upstream"));
        assert_eq!(config.get("branch.b.merge").map(String::as_str), Some("refs/heads/b"));
        assert_eq!(config.get("branch.b.pushRemote").map(String::as_str), Some("pushes"));
        let one = FakeGit::repo();
        push_backport(&one, "origin", "origin", "b").unwrap();
        let lines = one.command_lines();
        assert!(lines.iter().any(|l| l == "push -u origin refs/heads/b:refs/heads/b"), "{lines:?}");
    }

    /// Bug this prevents: backports to `fix` and to `fix/x` given worktrees one inside the other
    /// (`gea/backport/fix` and `gea/backport/fix/x`), so removing the first, its pick done,
    /// removed the second, unfinished, with it. Each branch's worktree is one directory of its
    /// own, its name the branch's with `/` (and `%`) escaped, so no two names share one.
    #[test]
    fn every_backport_branch_has_a_worktree_of_its_own() {
        let git = FakeGit::repo();
        let at = |branch: &str| PathBuf::from(worktree_path(&git, branch).unwrap());
        let names = ["fix", "fix/x", "fix%2Fx", "a/b/c"];
        let paths: Vec<PathBuf> = names.iter().map(|b| at(b)).collect();
        for (i, a) in paths.iter().enumerate() {
            assert_eq!(a.parent(), Some(Path::new("/fake/repo/.git/gea/backport")), "{a:?}");
            for b in &paths[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }

    /// Bug this prevents: `--continue` pushing the backport branch while its worktree was on
    /// another branch or a detached HEAD (where the resolved pick may be), or in the middle of a
    /// rebase or merge, publishing half of it. Each is refused, saying what to do there first.
    #[test]
    fn continue_refuses_a_worktree_not_on_the_backport_or_mid_operation() {
        let git = FakeGit::repo().with_response(out("picked"));
        for (tree, said) in
            [(FakeGit::repo(), "detached HEAD"), (FakeGit::repo().with_branch("other"), "on other")]
        {
            let e = ready_to_push(&git, "backport-42-release-1", "onto", Some(("/wt", &tree)))
                .expect_err(said);
            assert!(e.to_string().contains(said), "{e}");
            assert!(e.to_string().contains("backport-42-release-1"), "{e}");
        }
        let on_it = FakeGit::repo().with_branch("backport-42-release-1");
        assert!(
            ready_to_push(&git, "backport-42-release-1", "onto", Some(("/wt", &on_it))).unwrap()
        );
    }

    /// Bug this prevents: a conflicted backport finished as advised (`git cherry-pick
    /// --continue`) losing the lines of the original message that start with `#`, which git
    /// strips as comments when it opens the editor. The pick puts git's own notes below a
    /// scissors line, and the advised commit (`--cleanup=scissors`) cuts only those.
    #[test]
    fn a_resolved_pick_keeps_the_messages_hash_lines() {
        let (scratch, git) = real_clone();
        let root = scratch.path();
        let sh = |args: &[&str]| {
            let mut c = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(c.current_dir(root));
            let out = c
                .env("GIT_EDITOR", "true")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        // In the repository: a CI runner has no committer identity of its own.
        sh(&["config", "user.name", "t"]);
        sh(&["config", "user.email", "t@example.org"]);
        sh(&["checkout", "-q", "-b", "fix"]);
        std::fs::write(root.join("a"), "fixed\n").unwrap();
        sh(&["commit", "-q", "-a", "--cleanup=verbatim", "-m", "fix it\n\n# 42 is why\nbody"]);
        let fix = sh(&["rev-parse", "HEAD"]);
        sh(&["checkout", "-q", "-b", "release", "main"]);
        std::fs::write(root.join("a"), "release\n").unwrap();
        sh(&["commit", "-q", "-am", "release change"]);
        let picked = git.try_run(&pick_argv(std::slice::from_ref(&fix))).unwrap();
        assert!(!picked.ok, "a conflict");
        let said = conflict("release", "release", &["a".to_owned()], Some(("/wt", &RESUME)));
        assert!(said.contains("`git commit --cleanup=scissors`"), "{said}");
        std::fs::write(root.join("a"), "both\n").unwrap();
        sh(&["add", "a"]);
        sh(&["commit", "-q", "--cleanup=scissors"]);
        let message = sh(&["log", "-1", "--format=%B"]);
        assert!(message.contains("# 42 is why"), "{message}");
        assert!(!message.contains("Conflicts"), "{message}");
    }

    /// Bug this prevents: `--continue` pushing a backport branch that lacks a commit whose pick
    /// was given up (`git cherry-pick --skip`, or the sequence aborted part-way), so the pull
    /// request it opened carried half the change. Every recorded pick must be on the branch: by
    /// its `cherry picked from` line, or a change already there (as a pick git found empty).
    #[test]
    fn a_pick_given_up_is_found_missing() {
        let (scratch, git) = real_clone();
        let root = scratch.path();
        let sh = |args: &[&str]| {
            let mut c = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(c.current_dir(root));
            let out = c
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        sh(&["config", "user.name", "t"]);
        sh(&["config", "user.email", "t@example.org"]);
        let onto = sh(&["rev-parse", "HEAD"]);
        sh(&["checkout", "-q", "-b", "fix"]);
        let mut picks = Vec::new();
        for name in ["one", "two", "three"] {
            std::fs::write(root.join(name), format!("{name}\n")).unwrap();
            sh(&["add", name]);
            sh(&["commit", "-q", "-m", name]);
            picks.push(sh(&["rev-parse", "HEAD"]));
        }
        sh(&["checkout", "-q", "-b", "back", &onto]);
        // `one` picked, `two` given up, `three` already there by its change alone.
        sh(&["cherry-pick", "-x", &picks[0]]);
        std::fs::write(root.join("three"), "three\n").unwrap();
        sh(&["add", "three"]);
        sh(&["commit", "-q", "-m", "the same change, made here"]);
        let missing = missing_picks(&git, "back", &onto, &picks, &[]).unwrap();
        assert_eq!(missing, [picks[1].clone()]);
        // Bug this prevents: a pick gea passed over as empty (`--skip`, its change already on the
        // target) counted as given up, so `--continue` refused a complete backport. Recorded as
        // skipped, it is present; so is a pick the target already holds.
        let skipped = std::slice::from_ref(&picks[1]);
        assert!(missing_picks(&git, "back", &onto, &picks, skipped).unwrap().is_empty());
        assert!(
            missing_picks(&git, "back", &onto, std::slice::from_ref(&onto), &[])
                .unwrap()
                .is_empty()
        );
        // A root commit (no parent to bound it by) whose change the branch has is present too.
        sh(&["checkout", "-q", "--orphan", "root"]);
        sh(&["rm", "-rfq", "."]);
        std::fs::write(root.join("only"), "x\n").unwrap();
        sh(&["add", "only"]);
        sh(&["commit", "-q", "-m", "root"]);
        let root_pick = sh(&["rev-parse", "HEAD"]);
        sh(&["checkout", "-q", "back"]);
        sh(&["cherry-pick", &root_pick]); // no `-x` line: found by its change alone
        assert!(missing_picks(&git, "back", &onto, &[root_pick], &[]).unwrap().is_empty());
    }

    /// Bug this prevents: a clone whose remote fetches from the repository but pushes elsewhere
    /// (`remote.<name>.pushurl` at a fork) told "no git remote points at" the repository, though
    /// one plainly does. It names that remote, where it pushes, and how to push here.
    #[test]
    fn a_remote_that_only_fetches_from_the_repository_is_named() {
        let host = HostKey::parse("forge.test").unwrap();
        let target = gitea_core::context::remote_url::RemoteTarget { key: &host, ssh_host: None };
        let found = common::Found { slug: RepoSlug::new("o", "r"), pr: PullRequest::default() };
        let git = FakeGit::repo().with_split_remote(
            "origin",
            "https://forge.test/o/r.git",
            "https://forge.test/me/fork.git",
        );
        let e = push_remote_in(&git, target, &found).expect_err("no push remote");
        let said = e.to_string();
        assert!(
            said.contains("origin fetches from o/r but pushes to https://forge.test/me/fork.git"),
            "{said}"
        );
        assert!(
            said.contains("git remote set-url --push origin https://forge.test/o/r.git"),
            "{said}"
        );
        testing::assert_pasteable(&said);
        // Bug this prevents: with several push URLs, `set-url --push` changing only the first
        // (or refusing), the others still pushing elsewhere. They are unset first.
        let several = FakeGit::repo().with_push_urls(
            "origin",
            "https://forge.test/o/r.git",
            &["https://forge.test/me/fork.git", "https://mirror.test/me/r.git"],
        );
        let said =
            push_remote_in(&several, target, &found).expect_err("none pushes here").to_string();
        let unset = "git config --unset-all remote.origin.pushurl";
        let set = "git remote set-url --push origin https://forge.test/o/r.git";
        assert!(said.contains(&format!("`{unset} && {set}`")), "{said}");
    }

    /// Bug this prevents: a pick the user skipped on purpose (the target has its change in a form
    /// no patch id matches) blocking `--continue` for good. The refusal offers both ways out:
    /// keep the pick as an empty commit with its `-x` line, or `--skip-missing`, which records
    /// it as skipped by the user and goes on, naming it.
    #[test]
    fn a_missing_pick_can_be_kept_empty_or_skipped_on_purpose() {
        let picks = vec!["aaaa".to_owned()];
        let git = FakeGit::repo(); // `git cherry` answers nothing: not on the branch
        let e = settle_picks(&git, "b", "onto", &picks, &[], false).expect_err("missing");
        let said = e.to_string();
        assert!(
            said.contains("git cherry-pick -x --allow-empty --keep-redundant-commits aaaa"),
            "{said}"
        );
        assert!(said.contains("--skip-missing"), "{said}");
        let skipped = settle_picks(&git, "b", "onto", &picks, &[], true).expect("skipped");
        assert_eq!(skipped, picks);
        // Bug this prevents: the picks recorded skipped before the prompt (answered no) or in a
        // dry run, which pushes nothing. Settling records nothing; the push records them.
        let key = format!("branch.b.{KEY_SKIPPED}");
        assert!(!git.config_snapshot().contains_key(&key), "nothing recorded yet");
        record_user_skipped(&git, "b", &["zzzz".to_owned()], &skipped).unwrap();
        assert_eq!(git.config_snapshot().get(&key).map(String::as_str), Some("zzzz aaaa"));
    }

    /// Bug this prevents: a conflict stopped with `--keep` undone (worktree removed, branch
    /// deleted, the resolution the user was about to make lost) because recording the picks passed
    /// over as empty failed. That record is a convenience for `--continue`: its failure is a
    /// warning, and the conflict stays kept.
    #[test]
    fn a_failed_record_of_the_skipped_picks_never_undoes_a_kept_conflict() {
        let picks = vec!["c1".to_owned(), "c2".to_owned()];
        let git = conflicting().with_refused_config(KEY_SKIPPED).with_rev("CHERRY_PICK_HEAD");
        let job = job(&git, &picks);
        job.record_skipped_or_warn(&["c1".to_owned()]);
        let key = format!("branch.backport-42-release-1.{KEY_SKIPPED}");
        assert!(!git.config_snapshot().contains_key(&key), "not recorded");
        assert!(!git.command_lines().iter().any(|l| l.contains("branch -D")), "nothing undone");
    }

    /// [`Job::start`] and [`Job::pick_in`] on one fake: the clone and the worktree's git both.
    fn pick(job: &Job<'_>, git: &FakeGit, keep: bool) -> Result<Outcome> {
        match job.start()? {
            Started::AlreadyThere => Ok(Outcome::AlreadyThere),
            Started::Unfinished(state) => {
                Ok(Outcome::Unfinished { branch: job.branch.to_owned(), state })
            }
            Started::At { onto, worktree } => job.pick_in(git, &worktree, &onto, keep),
        }
    }

    const WORKTREE: &str = "/fake/repo/.git/gea/backport/backport-42-release-1";

    /// A target whose cherry-pick stops at a conflict.
    fn conflicting() -> FakeGit {
        FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("onto^{commit}")
            .with_rev("CHERRY_PICK_HEAD")
            .with_response(GitOutput::success()) // fetch
            .with_response(GitOutput::success()) // worktree add
            .with_response(fail()) // cherry-pick
            .with_response(out("a.txt")) // unmerged files: not an empty pick
            .with_response(out("a.txt")) // the files, for the message
    }

    /// Bug this prevents: a pick that went through, one commit passed over as empty on the way,
    /// undone (worktree removed, branch deleted) because recording that pass-over failed. The
    /// record is a convenience for `--continue`: its failure is a warning, and the pick stands.
    #[test]
    fn a_failed_record_of_the_skipped_picks_never_undoes_a_finished_pick() {
        let picks = vec!["c1".to_owned(), "c2".to_owned()];
        let git = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("onto^{commit}")
            .with_rev("CHERRY_PICK_HEAD")
            .with_refused_config(KEY_SKIPPED)
            .with_response(GitOutput::success()) // fetch
            .with_response(GitOutput::success()) // worktree add
            .with_response(fail()) // cherry-pick: c1 stops, empty
            .with_response(out("")) // unmerged files: none
            .with_response(GitOutput::success()) // diff --cached --quiet: nothing to commit
            .with_response(GitOutput::success()) // cherry-pick --skip: c2 goes through
            .with_response(out("new")); // rev-list: a commit was added
        let outcome = pick(&job(&git, &picks), &git, false).expect("picked");
        assert_eq!(outcome, Outcome::Picked);
        assert!(!git.command_lines().iter().any(|l| l.contains("branch -D")), "nothing undone");
    }

    /// Bug this prevents: an empty pick whose `cherry-pick --skip` failed and left the same
    /// commit stopped looping for ever. A skip that fails without moving on is git's error, and
    /// no more skips are made than there are commits to pick.
    #[test]
    fn a_skip_that_does_not_move_on_ends_the_pick() {
        let picks = vec!["c1".to_owned(), "c2".to_owned()];
        let mut git = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("onto^{commit}")
            .with_rev("CHERRY_PICK_HEAD")
            .with_response(GitOutput::success()) // fetch
            .with_response(GitOutput::success()) // worktree add
            .with_response(fail()); // cherry-pick
        // Then, for ever: nothing unmerged, nothing staged (empty), and a skip that fails.
        for _ in 0..50 {
            git = git
                .with_response(out(""))
                .with_response(GitOutput::success())
                .with_response(GitOutput::failure(128, "error: could not skip c1"));
        }
        let e = pick(&job(&git, &picks), &git, false).expect_err("stuck");
        assert!(rendered(&e).contains("could not skip"), "{}", rendered(&e));
        let skips = git.command_lines().iter().filter(|l| l.contains("cherry-pick --skip")).count();
        assert!(skips <= picks.len(), "{skips} skips");
    }

    /// Bug this prevents: a pick that stopped with nothing in conflict and something to commit
    /// (no committer identity, a hook refusing the commit) reported as a conflict "in" no
    /// files, to be resolved. It is a failure, with git's own words, and undone.
    #[test]
    fn a_pick_stopped_without_a_conflict_is_a_failure_not_a_conflict() {
        let picks = vec!["c1".to_owned()];
        let git = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("onto^{commit}")
            .with_rev("CHERRY_PICK_HEAD")
            .with_response(GitOutput::success()) // fetch
            .with_response(GitOutput::success()) // worktree add
            .with_response(GitOutput::failure(
                128,
                "Committer identity unknown\n\n*** Please tell me who you are.",
            )) // cherry-pick
            .with_response(out("")) // unmerged files: none
            .with_response(GitOutput::failure(1, "")) // diff --cached --quiet: something staged
            .with_response(out("")); // unmerged files, for the message: none
        let e = pick(&job(&git, &picks), &git, true).expect_err("not a conflict");
        let said = rendered(&e);
        assert!(said.contains("Committer identity unknown"), "{said}");
        assert!(!said.contains("conflict"), "{said}");
    }

    /// Bug this prevents: a backport made in the user's checkout, where the cherry-pick (which
    /// has no `--no-overwrite-ignore`) replaced an ignored file the picked commits add, and the
    /// checkout's branch changed under them. It is made in a worktree of its own from the
    /// target's commit; this checkout sees no checkout at all.
    #[test]
    fn a_conflict_without_keep_is_undone_in_its_worktree_and_the_next_target_runs() {
        let picks = vec!["c1".to_owned()];
        let git = conflicting();
        let outcome = pick(&job(&git, &picks), &git, false).unwrap();
        assert_eq!(
            outcome,
            Outcome::Conflict {
                branch: "backport-42-release-1".to_owned(),
                worktree: WORKTREE.to_owned(),
                files: vec!["a.txt".to_owned()],
                kept: false
            }
        );
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains(&format!(
                "worktree add --quiet -b backport-42-release-1 --end-of-options {WORKTREE} onto"
            )),
            "{lines}"
        );
        assert!(lines.contains("cherry-pick --abort"), "{lines}");
        // Undone: gea's own scratch worktree, its pick aborted, removed whatever it holds.
        assert!(lines.contains(&format!("worktree remove --force {WORKTREE}")), "{lines}");
        assert!(lines.contains("branch -D --end-of-options backport-42-release-1"), "{lines}");
        assert!(!git.command_lines().iter().any(|l| l.starts_with("checkout")), "{lines}");

        // The next target takes the pick cleanly, and its worktree goes once it has.
        let clean = FakeGit::repo()
            .with_branch("main")
            .with_advertised("refs/heads/release/2", "onto2")
            .with_rev("onto2^{commit}")
            .with_response(GitOutput::success()) // fetch
            .with_response(GitOutput::success()) // worktree add
            .with_response(GitOutput::success()) // cherry-pick
            .with_response(out("new")); // rev-list: a commit was added
        let next = Job { to: "release/2", branch: "backport-42-release-2", ..job(&clean, &picks) };
        assert_eq!(pick(&next, &clean, false).unwrap(), Outcome::Picked);
        let lines = clean.command_lines().join("\n");
        assert!(lines.contains("cherry-pick -x --allow-empty c1"), "{lines}");
        assert!(
            lines.contains(
                "-b backport-42-release-2 --end-of-options /fake/repo/.git/gea/backport/backport-42-release-2 onto2"
            ),
            "{lines}"
        );
        assert!(
            lines.contains(
                "worktree remove --force /fake/repo/.git/gea/backport/backport-42-release-2"
            ),
            "{lines}"
        );
        assert!(!lines.contains("branch -D"), "the branch is kept, to push: {lines}");
    }

    /// Bug this prevents: a pick of several commits that stopped before it began a commit (git
    /// refusing to overwrite a file) leaves the sequence in progress with no `CHERRY_PICK_HEAD`,
    /// and its branch behind, so the next run refused with "branch already exists". Any failure
    /// once the worktree exists undoes it all, with `--keep` too: aborted, removed, deleted.
    /// Bug this prevents: a backport branch name already taken *on the server* found only by
    /// the push, after the pick, which was then rejected and pointed at `--continue`, which
    /// could never push it either. The remote is asked first, and a name taken there is refused
    /// up front with `--branch`; a push rejected as not a fast-forward says the server's branch
    /// differs, with the ways out, never `--continue`.
    #[test]
    fn a_branch_name_taken_on_the_server_is_refused_up_front() {
        let picks = vec!["c1".to_owned()];
        let git = FakeGit::repo()
            .with_advertised("refs/heads/backport-42-release-1", "theirs")
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("onto^{commit}");
        let e = job(&git, &picks).start().expect_err("taken on the server");
        assert_eq!(e.exit_code(), 2);
        let said = e.to_string();
        assert!(said.contains("--branch") && said.contains("backport-42-release-1"), "{said}");
        assert!(!git.command_lines().iter().any(|l| l.starts_with("worktree add")), "nothing made");

        let push = Error::new(ErrorKind::GitFailed {
            command: "git push origin refs/heads/b:refs/heads/b".to_owned(),
            stderr: " ! [rejected]        b -> b (non-fast-forward)\nerror: failed to push"
                .to_owned(),
            status: Some(1),
        });
        assert!(rejected_push(&push));
    }

    /// A push the server rejected as not a fast-forward, for the branch `backport-42-release-1`.
    fn rejected_by_the_server() -> Error {
        Error::new(ErrorKind::GitFailed {
            command: "git push origin refs/heads/backport-42-release-1".to_owned(),
            stderr: " ! [rejected]        backport-42-release-1 -> backport-42-release-1 \
                     (non-fast-forward)\nerror: failed to push"
                .to_owned(),
            status: Some(1),
        })
    }

    /// A clone holding `backport-42-release-1`, picked, its push not made yet.
    fn with_a_picked_backport() -> FakeGit {
        FakeGit::repo()
            .with_branch("main")
            .with_local_branch("backport-42-release-1", "p1", None)
            .with_config("branch.backport-42-release-1.gea-backport", "42")
            .with_config("branch.backport-42-release-1.gea-backport-target", "release/1")
            .with_config("branch.backport-42-release-1.gea-backport-onto", "onto")
            .with_config("branch.backport-42-release-1.gea-backport-state", "picked")
    }

    /// Bug this prevents: a backport whose push the server rejected (its branch of that name is
    /// somebody else's) left behind, recorded `picked`, so the next run reported an "unfinished
    /// picked backport" and pointed at `--continue`, which the server rejects the same way. It is
    /// undone, and the error says the local branch was deleted; with `--keep` it is kept, and
    /// the error says so and how to finish it once the server's branch is gone.
    #[test]
    fn a_push_the_server_rejects_undoes_the_backport_unless_kept() {
        let picks = vec!["c1".to_owned()];
        let push = rejected_by_the_server();

        let git = with_a_picked_backport();
        let (failure, kept) = rejected(&job(&git, &picks), &push, false, &RESUME);
        assert_eq!(kept, None);
        let lines = git.command_lines();
        assert!(
            lines.iter().any(|l| l == "branch -D --end-of-options backport-42-release-1"),
            "{lines:?}"
        );
        assert_eq!(kept_branch(&git, None).unwrap(), None, "a rerun meets no unfinished backport");
        let said = &failure.reason;
        assert!(said.contains("the local branch backport-42-release-1 was deleted"), "{said}");
        assert!(said.contains("git push origin --delete backport-42-release-1"), "{said}");
        assert!(said.contains("--branch") && !said.contains("--continue"), "{said}");
        testing::assert_pasteable(said);

        let git = with_a_picked_backport();
        let (failure, kept) = rejected(&job(&git, &picks), &push, true, &RESUME);
        assert_eq!(
            kept,
            Some(Kept {
                to: "release/1".to_owned(),
                branch: "backport-42-release-1".to_owned(),
                state: BackportState::Picked,
            })
        );
        assert!(!git.command_lines().iter().any(|l| l.starts_with("branch -D")));
        assert_eq!(kept_branch(&git, None).unwrap().as_deref(), Some("backport-42-release-1"));
        let said = &failure.reason;
        assert!(said.contains("the local branch backport-42-release-1 is kept"), "{said}");
        assert!(said.contains("git push origin --delete backport-42-release-1"), "{said}");
        assert!(
            said.contains(
                "`gea pr backport --continue --host h -R o/r --branch backport-42-release-1`"
            ),
            "{said}"
        );
        testing::assert_pasteable(said);
    }

    /// Bug this prevents: a worktree outside `gea/backport` (recorded elsewhere, by an older
    /// gea or by hand) removed, then every empty directory above it deleted on the way up,
    /// directories that were never gea's. Only `gea/backport`'s own empty directories go.
    #[test]
    fn a_worktree_outside_gea_backport_leaves_its_parents_alone() {
        let scratch = tempfile::tempdir().unwrap();
        let parent = scratch.path().join("mine").join("empty");
        std::fs::create_dir_all(&parent).unwrap();
        let worktree = parent.join("wt");
        let git = FakeGit::repo(); // `worktree remove` succeeds
        remove_worktree(&git, None, worktree.to_str().unwrap());
        assert!(parent.is_dir(), "an empty directory that is not gea's stays");
    }

    /// Bug this prevents: an undo whose branch delete git refused leaving the branch recorded
    /// `picking`, so a later run took it for an unfinished backport, and saying nothing. The
    /// backport's record is forgotten whatever the delete did, and a refused delete is warned
    /// about with the command that finishes the cleanup.
    #[test]
    fn an_undo_whose_delete_fails_forgets_the_backport_and_says_so() {
        let picks = vec!["c1".to_owned()];
        let git = FakeGit::repo()
            .with_response(GitOutput::success()) // cherry-pick --abort
            .with_response(GitOutput::success()) // worktree remove
            .with_response(GitOutput::failure(1, "error: cannot delete")); // branch -D
        job(&git, &picks).undo(&git, WORKTREE);
        let lines = git.command_lines().join("\n");
        for key in KEYS {
            let unset = format!("config --local --unset branch.backport-42-release-1.{key}");
            assert!(lines.contains(&unset), "{key}: {lines}");
        }
        let said = undo_left("backport-42-release-1");
        assert!(said.contains("git branch -D backport-42-release-1"), "{said}");
    }

    #[test]
    fn a_failure_in_the_worktree_undoes_the_backport() {
        let picks = vec!["c1".to_owned(), "c2".to_owned()];
        for keep in [false, true] {
            let git = FakeGit::repo()
                .with_branch("main")
                .with_advertised("refs/heads/release/1", "onto")
                .with_rev("onto^{commit}")
                .with_response(GitOutput::success()) // fetch
                .with_response(GitOutput::success()) // worktree add
                .with_response(GitOutput::failure(
                    128,
                    "error: The following untracked working tree files would be overwritten by \
                     merge:\n\ttwo\nPlease move or remove them before you merge.\nAborting\n\
                     fatal: cherry-pick failed",
                )); // cherry-pick c1 c2: c1 committed, c2 stopped
            let e = pick(&job(&git, &picks), &git, keep).expect_err("not a conflict");
            assert!(e.to_string().contains("two"), "{e}");
            let lines = git.command_lines().join("\n");
            assert!(lines.contains("cherry-pick --abort"), "keep={keep}: {lines}");
            assert!(lines.contains(&format!("worktree remove --force {WORKTREE}")), "{lines}");
            assert!(
                lines.contains("branch -D --end-of-options backport-42-release-1"),
                "keep={keep}: {lines}"
            );
            assert!(!lines.contains("cherry-pick --skip"), "not an empty pick: {lines}");
        }
    }

    #[test]
    fn keep_leaves_the_worktree_and_names_it() {
        let picks = vec!["c1".to_owned()];
        let git = conflicting();
        let outcome = pick(&job(&git, &picks), &git, true).unwrap();
        assert!(
            matches!(&outcome, Outcome::Conflict { kept: true, worktree, .. } if worktree == WORKTREE)
        );
        let lines = git.command_lines().join("\n");
        assert!(!lines.contains("cherry-pick --abort") && !lines.contains("branch -D"), "{lines}");
        assert!(!lines.contains("worktree remove"), "{lines}");
        // The state `--continue` reads is recorded on the branch, its worktree included.
        assert!(lines.contains("branch.backport-42-release-1.gea-backport 42"), "{lines}");
        assert!(
            lines.contains(&format!(
                "branch.backport-42-release-1.gea-backport-worktree {WORKTREE}"
            )),
            "{lines}"
        );
        // And whose: `--continue` reaches it from a checkout whose remotes point elsewhere.
        assert!(lines.contains("branch.backport-42-release-1.gea-backport-repo o/r"), "{lines}");
        assert!(lines.contains("branch.backport-42-release-1.gea-backport-host h"), "{lines}");
        let resume = "gea pr backport --continue --host h -R o/r";
        let said = conflict("release/1", "b", &[], Some((WORKTREE, &RESUME)));
        assert!(said.contains(resume) && said.contains(WORKTREE), "{said}");
    }

    /// `--continue` finds the backport by its recorded number: the branch checked out (in its
    /// worktree), the one `--branch` names, or the one unfinished in the clone; several are named,
    /// never guessed.
    #[test]
    fn continue_finds_the_unfinished_backport() {
        let key = |b: &str| format!("branch.{b}.{KEY_NUMBER}");
        let here = FakeGit::repo()
            .with_branch("backport-42-release-1")
            .with_config(&key("backport-42-release-1"), "42");
        assert_eq!(kept_branch(&here, None).unwrap().as_deref(), Some("backport-42-release-1"));
        let one =
            FakeGit::repo().with_branch("main").with_config(&key("backport-42-release.1"), "42");
        assert_eq!(kept_branch(&one, None).unwrap().as_deref(), Some("backport-42-release.1"));
        let two = FakeGit::repo()
            .with_branch("main")
            .with_config(&key("a"), "42")
            .with_config(&key("b"), "42")
            .with_config("branch.c.gea-backport-target", "not a number key");
        let e = kept_branch(&two, None).expect_err("which one?");
        assert!(e.to_string().contains("a, b") && e.to_string().contains("--branch"), "{e}");
        assert_eq!(kept_branch(&two, Some("b")).unwrap().as_deref(), Some("b"));
        assert!(kept_branch(&two, Some("main")).is_err(), "not a backport");
        assert_eq!(kept_branch(&FakeGit::repo().with_branch("main"), None).unwrap(), None);
    }

    /// The whole flow against real git: the picked commit adds a file the checkout has as an
    /// ignored file of its own, which stays as it was; the checkout's branch does not change; the
    /// worktree goes once the pick is done. With `--keep` at a conflict the worktree stays, and
    /// once the user finishes the pick there `--continue` finds it from the checkout.
    #[test]
    fn real_git_backports_in_a_worktree_and_leaves_the_checkout_alone() {
        use gitea_core::context::git::GitCli;
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let sh = |dir: &Path, args: &[&str]| {
            let out = gea_testenv::git()
                .current_dir(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let origin = scratch.path().join("origin.git");
        let clone = scratch.path().join("clone");
        sh(scratch.path(), &["init", "-q", "--bare", "-b", "main", origin.to_str().unwrap()]);
        sh(scratch.path(), &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]);
        sh(&clone, &["config", "user.name", "t"]);
        sh(&clone, &["config", "user.email", "t@example.org"]);
        std::fs::write(clone.join("a"), "a\n").unwrap();
        sh(&clone, &["add", "a"]);
        sh(&clone, &["commit", "-q", "-m", "a"]);
        sh(&clone, &["push", "-q", "origin", "main:main", "main:release/1"]);
        std::fs::write(clone.join("local.toml"), "theirs\n").unwrap();
        sh(&clone, &["add", "local.toml"]);
        sh(&clone, &["commit", "-q", "-m", "track local.toml"]);
        sh(&clone, &["push", "-q", "origin", "main"]);
        let fix = sh(&clone, &["rev-parse", "HEAD"]);
        sh(&clone, &["reset", "-q", "--hard", "HEAD~1"]);
        std::fs::write(clone.join(".git/info/exclude"), "local.toml\n").unwrap();
        std::fs::write(clone.join("local.toml"), "mine\n").unwrap();

        let git = GitCli::in_dir(&clone);
        let picks = vec![fix];
        let job = Job {
            git: &git,
            remote: "origin",
            push_to: "origin",
            number: 42,
            picks: &picks,
            to: "release/1",
            branch: "backport-42-release-1",
            host: &HOST,
            slug: &SLUG,
            milestone: None,
        };
        let open = |dir: &Path| -> Box<dyn GitCtx> { Box::new(GitCli::in_dir(dir)) };
        assert_eq!(job.run(open, false).unwrap(), Outcome::Picked);
        assert_eq!(std::fs::read_to_string(clone.join("local.toml")).unwrap(), "mine\n");
        assert_eq!(git.current_branch().unwrap().as_deref(), Some("main"));
        let worktrees = sh(&clone, &["worktree", "list", "--porcelain"]);
        assert_eq!(worktrees.matches("worktree ").count(), 1, "removed: {worktrees}");
        let picked = sh(&clone, &["show", "-s", "--format=%s", "backport-42-release-1"]);
        assert_eq!(picked, "track local.toml");
        // Until its pull request is open (a failed push, say) it is unfinished: found again by
        // `--continue`, its removed worktree pruned, and a plain rerun keeps it for that.
        assert_eq!(kept_branch(&git, None).unwrap().as_deref(), Some("backport-42-release-1"));
        let recorded =
            git.config_get("branch.backport-42-release-1.gea-backport-worktree").unwrap();
        assert!(recorded.is_some(), "still recorded");
        let state = BackportState::of(&git, "backport-42-release-1").unwrap();
        assert_eq!(state, Some(BackportState::Picked));
        assert_eq!(live_worktree(&git, recorded), None, "removed, and pruned");
        let again = job.run(open, false).unwrap();
        let state = BackportState::Picked;
        assert_eq!(
            again,
            Outcome::Unfinished { branch: "backport-42-release-1".to_owned(), state }
        );

        // A conflict kept with --keep: the worktree stays, with the pick in progress there.
        std::fs::write(clone.join("a"), "on release\n").unwrap();
        sh(&clone, &["commit", "-q", "-am", "release change"]);
        sh(&clone, &["push", "-q", "origin", "HEAD:release/2"]);
        sh(&clone, &["reset", "-q", "--hard", "HEAD~1"]);
        std::fs::write(clone.join("a"), "on main\n").unwrap();
        sh(&clone, &["commit", "-q", "-am", "main change"]);
        let change = sh(&clone, &["rev-parse", "HEAD"]);
        let picks = vec![change];
        let job = Job { to: "release/2", branch: "backport-42-release-2", picks: &picks, ..job };
        let Outcome::Conflict { worktree, kept: true, .. } = job.run(open, true).unwrap() else {
            panic!("a kept conflict")
        };
        let tree = Path::new(&worktree);
        assert!(tree.is_dir());
        assert!(GitCli::in_dir(tree).cherry_pick_in_progress().unwrap());
        let state = BackportState::of(&git, "backport-42-release-2").unwrap();
        assert_eq!(state, Some(BackportState::Picking), "not the backport yet");
        assert!(kept_branch(&git, None).is_err(), "two unfinished: named, not guessed");
        assert_eq!(
            kept_branch(&git, Some("backport-42-release-2")).unwrap().as_deref(),
            Some("backport-42-release-2")
        );
        // The user resolves it there.
        std::fs::write(tree.join("a"), "both\n").unwrap();
        sh(tree, &["add", "a"]);
        sh(tree, &["-c", "core.editor=true", "cherry-pick", "--continue"]);
        assert!(!GitCli::in_dir(tree).cherry_pick_in_progress().unwrap());
        let onto = git.config_get(&format!("branch.backport-42-release-2.{KEY_ONTO}")).unwrap();
        let onto = onto.expect("recorded");
        let has = ready_to_push(
            &git,
            "backport-42-release-2",
            &onto,
            Some((&worktree, &GitCli::in_dir(tree))),
        )
        .unwrap();
        assert!(has, "the resolved pick is on the branch");
        // The check records nothing: `--continue` records `picked` itself once it pushes.
        let state = BackportState::of(&git, "backport-42-release-2").unwrap();
        assert_eq!(state, Some(BackportState::Picking), "only checked");
        assert_eq!(
            kept_branch(&GitCli::in_dir(tree), None).unwrap().as_deref(),
            Some("backport-42-release-2")
        );
        remove_worktree(&git, Some(&GitCli::in_dir(tree)), &worktree);
        assert!(!tree.exists());
    }

    /// The lifecycle state is a closed set, read once into its type.
    #[test]
    fn the_backport_state_parses_into_its_two_values() {
        assert_eq!(BackportState::parse("picking"), Some(BackportState::Picking));
        assert_eq!(BackportState::parse("picked"), Some(BackportState::Picked));
        assert_eq!(BackportState::parse("Picked"), None);
        assert_eq!(BackportState::Picked.as_str(), "picked");
    }

    /// Bug this prevents: `--continue` after the worktree of an unfinished pick was removed
    /// pushing the branch as it stood, half picked. Only a backport recorded `picked` pushes
    /// without its worktree; a `picking` one is refused, naming how to start over, and nothing is
    /// pushed. With the worktree there and its pick finished, the state becomes `picked`.
    #[test]
    fn continue_pushes_without_a_worktree_only_a_finished_pick() {
        let key = format!("branch.b.{KEY_STATE}");
        let picking = FakeGit::repo().with_config(&key, "picking");
        let e = ready_to_push(&picking, "b", "onto", None).expect_err("half picked");
        assert!(rendered(&e).contains("git config branch.b.gea-backport-state picked"), "{e}");
        assert!(
            e.to_string().contains("Start over") && e.to_string().contains("git branch -D b"),
            "{e}"
        );
        assert!(
            ready_to_push(&FakeGit::repo(), "b", "onto", None).is_err(),
            "no state: not picked"
        );
        let picked = FakeGit::repo().with_config(&key, "picked").with_response(out("c1"));
        assert!(ready_to_push(&picked, "b", "onto", None).unwrap());
        // The worktree is there, on the branch, and the user finished its pick.
        let tree = FakeGit::repo().with_branch("b");
        let picking = picking.with_response(out("c1"));
        assert!(ready_to_push(&picking, "b", "onto", Some(("/w/b", &tree))).unwrap());
        // A check only: nothing is recorded until the push is under way, so a declined prompt,
        // a refused host or a dry run leaves the backport as it was.
        assert!(
            !picking.command_lines().iter().any(|l| l.starts_with("config --local")),
            "{:?}",
            picking.command_lines()
        );
        // Still stopped there: the user's to finish first.
        let stopped = FakeGit::repo().with_rev("CHERRY_PICK_HEAD");
        assert!(ready_to_push(&picking, "b", "onto", Some(("/w/b", &stopped))).is_err());
    }

    /// Bug this prevents: a backport whose pick was aborted in its worktree recorded `picked`
    /// by `--continue` before it found the branch empty, so the next `--continue` (its worktree
    /// gone) took the empty branch for a finished backport. `picked` is recorded only once the
    /// branch has commits beyond its target.
    #[test]
    fn an_empty_pick_is_never_recorded_picked() {
        let key = format!("branch.b.{KEY_STATE}");
        let picking = FakeGit::repo().with_config(&key, "picking").with_response(out(""));
        let tree = FakeGit::repo().with_branch("b");
        assert!(!ready_to_push(&picking, "b", "onto", Some(("/w/b", &tree))).unwrap());
        assert!(
            !picking.command_lines().iter().any(|l| l.starts_with("config --local")),
            "{:?}",
            picking.command_lines()
        );
    }

    fn resume_cmd() -> Command {
        render::command_with("pr backport --continue", &[], Some("h"), Some(&SLUG))
            .flag_value("-m", "v 1.0")
    }

    fn rendered(e: &Error) -> String {
        gitea_core::error::render::render(e, gitea_core::error::render::Color::Never)
    }

    /// Bug this prevents: a backport whose push or pull request failed after a clean pick
    /// retried with the same `--to`, which then stopped at "branch already exists", or told to
    /// "run the command again naming only these targets". When every failure is a kept branch,
    /// what is printed is the `--continue --branch` command for each, with the `-m` asked for;
    /// beside other failures, the retry names only those, and the kept ones their `--continue`.
    #[test]
    fn unfinished_targets_are_continued_not_retried() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let argv = ["x", "42", "--to", "a", "--to", "b", "--to", "c", "-m", "v 1.0"];
        let args = <Harness as clap::Parser>::try_parse_from(argv).unwrap().args;
        let again = Again { n: 42, host: &HOST, slug: &SLUG, args: &args };
        let push = Error::new(ErrorKind::GitFailed {
            command: "git push origin refs/heads/backport-42-a".to_owned(),
            stderr: "rejected".to_owned(),
            status: Some(1),
        });
        let resume = resume_cmd();
        let kept = |to: &str, branch: &str| Kept {
            to: to.to_owned(),
            branch: branch.to_owned(),
            state: BackportState::Picked,
        };

        let all = vec![
            ("a".to_owned(), unfinished(&push, "backport-42-a", &resume)),
            ("b".to_owned(), unfinished(&push, "backport-42-b", &resume)),
        ];
        let e = failure(
            all,
            3,
            &again,
            &[kept("a", "backport-42-a"), kept("b", "backport-42-b")],
            &resume,
            &[],
        );
        let said = rendered(&e);
        for b in ["backport-42-a", "backport-42-b"] {
            let finish =
                format!("gea pr backport --continue --host h -R o/r -m 'v 1.0' --branch {b}");
            assert!(said.contains(&finish), "{said}");
        }
        assert!(!said.contains("naming only these targets") && !said.contains("--to"), "{said}");
        assert_eq!(e.exit_code(), 1);

        let mixed = vec![
            ("b".to_owned(), unfinished(&push, "backport-42-b", &resume)),
            ("c".to_owned(), conflicted("cherry-picking to c conflicts".to_owned())),
        ];
        let said =
            rendered(&failure(mixed, 3, &again, &[kept("b", "backport-42-b")], &resume, &[]));
        assert!(said.contains("gea pr backport 42 --host h -R o/r --to c -m 'v 1.0'"), "{said}");
        assert!(!said.contains("--to b"), "b is continued, not retried: {said}");
        assert!(
            said.contains("--continue --host h -R o/r -m 'v 1.0' --branch backport-42-b"),
            "{said}"
        );

        // One target, kept: its `--continue` too.
        let one = vec![("a".to_owned(), unfinished(&push, "backport-42-a", &resume))];
        let said = rendered(&failure(one, 1, &again, &[kept("a", "backport-42-a")], &resume, &[]));
        assert!(
            said.contains("--continue --host h -R o/r -m 'v 1.0' --branch backport-42-a"),
            "{said}"
        );
    }

    /// Bug this prevents: a target kept still `picking` (conflicts to resolve) reported under
    /// "the backport was picked", above advice to resolve them. The headline follows the state:
    /// unfinished, with conflicts to resolve, while any kept target is still picking.
    #[test]
    fn a_kept_picking_backport_is_not_called_picked() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let argv = ["x", "42", "--to", "a"];
        let args = <Harness as clap::Parser>::try_parse_from(argv).unwrap().args;
        let again = Again { n: 42, host: &HOST, slug: &SLUG, args: &args };
        let resume = resume_cmd();
        let picking = Kept {
            to: "a".to_owned(),
            branch: "backport-42-a".to_owned(),
            state: BackportState::Picking,
        };
        let failed = vec![("a".to_owned(), conflicted("unfinished".to_owned()))];
        let said = rendered(&failure(failed, 1, &again, &[picking], &resume, &[]));
        assert!(!said.contains("was picked"), "{said}");
        assert!(said.contains("unfinished") && said.contains("conflicts"), "{said}");
    }

    /// `-m` is recorded on the branch, so a bare `--continue` keeps it; one typed with
    /// `--continue` wins.
    #[test]
    fn continue_keeps_the_recorded_milestone() {
        let picks = vec!["c1".to_owned()];
        let git = conflicting();
        let job = Job { milestone: Some("v 1.0"), ..job(&git, &picks) };
        pick(&job, &git, true).unwrap();
        let lines = git.command_lines().join("\n");
        assert!(
            lines.contains("branch.backport-42-release-1.gea-backport-milestone v 1.0"),
            "{lines}"
        );
        assert_eq!(requested_milestone(None, Some("v 1.0".to_owned())).as_deref(), Some("v 1.0"));
        assert_eq!(
            requested_milestone(Some("v 2"), Some("v 1.0".to_owned())).as_deref(),
            Some("v 2")
        );
        assert_eq!(requested_milestone(None, None), None);
    }

    /// Bug this prevents: a rerun on a branch of the same name told to `--continue` a backport
    /// that was never one. Only a branch with a backport recorded is named with `--continue
    /// --branch`; any other with `--branch` or deleting it.
    #[test]
    fn a_rerun_on_an_existing_branch_says_what_it_is() {
        let picks = vec!["c1".to_owned()];
        let plain = FakeGit::repo().with_rev("refs/heads/backport-42-release-1");
        let e = job(&plain, &picks).start().expect_err("exists");
        assert!(e.to_string().contains("git branch -D backport-42-release-1"), "{e}");
        assert!(!e.to_string().contains("--continue"), "not a backport: {e}");
        let key = |k: &str| format!("branch.backport-42-release-1.{k}");
        let kept_for = |number: &str, target: &str| {
            FakeGit::repo()
                .with_rev("refs/heads/backport-42-release-1")
                .with_config(&key(KEY_STATE), "picked")
                .with_config(&key(KEY_NUMBER), number)
                .with_config(&key(KEY_TARGET), target)
        };
        // This job's unfinished backport is not refused: it is kept, for `--continue`.
        let open = |_: &Path| -> Box<dyn GitCtx> { Box::new(FakeGit::repo()) };
        let outcome = job(&kept_for("42", "release/1"), &picks).run(open, false).unwrap();
        let state = BackportState::Picked;
        assert_eq!(
            outcome,
            Outcome::Unfinished { branch: "backport-42-release-1".to_owned(), state }
        );
        // A target that has the change already is skipped, branch of that name or not: nothing
        // would be made on it.
        let there = FakeGit::repo()
            .with_rev("refs/heads/backport-42-release-1")
            .with_advertised("refs/heads/release/1", "onto")
            .with_rev("onto^{commit}")
            .with_ancestor("c1", "onto");
        assert_eq!(job(&there, &picks).start().unwrap(), Started::AlreadyThere);
        // Another pull request's backport (`--branch` reused), or another target's, is in the
        // way: refused, and never pointed at that backport's `--continue`.
        // So is #42's backport to release/1 in another repository or on another instance (two
        // clones' remotes in one checkout): the number and target alone do not make it this one.
        let elsewhere = kept_for("42", "release/1").with_config(&key(KEY_REPO), "them/r");
        let other_host = kept_for("42", "release/1")
            .with_config(&key(KEY_REPO), "o/r")
            .with_config(&key(KEY_HOST), "elsewhere.example");
        let same = kept_for("42", "release/1")
            .with_config(&key(KEY_REPO), "O/R")
            .with_config(&key(KEY_HOST), "h");
        assert!(matches!(job(&same, &picks).start(), Ok(Started::Unfinished(_))), "this one");
        for other in
            [kept_for("7", "release/1"), kept_for("42", "release/2"), elsewhere, other_host]
        {
            let e = job(&other, &picks).start().expect_err("another backport");
            assert!(e.to_string().contains("already exists"), "{e}");
            assert!(!e.to_string().contains("--continue"), "{e}");
        }
    }

    /// Bug this prevents: on Windows, `canonicalize` answering a `\\?\` verbatim path, which
    /// git and the user's tools then misread. The common directory is joined to the absolute
    /// top lexically, `.` and `..` folded, and never canonicalized.
    #[test]
    fn the_common_dir_is_joined_lexically() {
        let (_scratch, git) = real_clone();
        let common = common_dir(&git).unwrap();
        assert!(!common.to_string_lossy().starts_with(r"\\?\"), "{}", common.display());
        assert!(common.is_absolute() && common.ends_with(".git"), "{}", common.display());
    }

    /// A clone with one commit, for the worktree housekeeping tests.
    fn real_clone() -> (tempfile::TempDir, gitea_core::context::git::GitCli) {
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let sh = |args: &[&str]| {
            let mut git = gea_testenv::git();
            let out =
                gitea_core::context::git::find_repository_from_dir(git.current_dir(scratch.path()))
                    .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                    .args(args)
                    .output()
                    .expect("git runs");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        sh(&["init", "-q", "-b", "main"]);
        std::fs::write(scratch.path().join("a"), "a\n").unwrap();
        sh(&["add", "a"]);
        sh(&["commit", "-q", "-m", "a"]);
        let git = gitea_core::context::git::GitCli::in_dir(scratch.path());
        (scratch, git)
    }

    /// Bug this prevents: a backport's worktree removed with `--force` though it held work: a
    /// file the user added there, untracked (and hidden from `git status` by
    /// `status.showUntrackedFiles=no`), or an edit, or a pick still stopped. Each keeps the
    /// worktree, with a warning naming it.
    #[test]
    fn a_worktree_with_work_in_it_is_never_removed() {
        let (scratch, git) = real_clone();
        let sh = |dir: &Path, args: &[&str]| {
            let mut c = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(c.current_dir(dir));
            assert!(c.args(args).status().unwrap().success(), "git {args:?}");
        };
        sh(scratch.path(), &["config", "status.showUntrackedFiles", "no"]);
        let path = worktree_path(&git, "fix/back").unwrap();
        sh(scratch.path(), &["worktree", "add", "--quiet", "-b", "fix/back", &path, "HEAD"]);
        let tree = gitea_core::context::git::GitCli::in_dir(&path);
        std::fs::write(Path::new(&path).join("notes.txt"), "mine\n").unwrap();
        remove_worktree(&git, Some(&tree), &path);
        assert!(Path::new(&path).join("notes.txt").is_file(), "an untracked file keeps it");
        std::fs::remove_file(Path::new(&path).join("notes.txt")).unwrap();
        std::fs::write(Path::new(&path).join("a"), "edited\n").unwrap();
        remove_worktree(&git, Some(&tree), &path);
        assert!(Path::new(&path).join("a").is_file(), "an edit keeps it");
        sh(Path::new(&path), &["checkout", "--", "a"]);
        // An edit git was told to look away from (`update-index --assume-unchanged`, or
        // `--skip-worktree`), which no `git status` shows, keeps it too.
        sh(Path::new(&path), &["update-index", "--assume-unchanged", "a"]);
        std::fs::write(Path::new(&path).join("a"), "hidden edit\n").unwrap();
        remove_worktree(&git, Some(&tree), &path);
        assert!(Path::new(&path).join("a").is_file(), "a hidden edit keeps it");
        sh(Path::new(&path), &["update-index", "--no-assume-unchanged", "a"]);
        sh(Path::new(&path), &["checkout", "--", "a"]);
        remove_worktree(&git, Some(&tree), &path);
        assert!(!Path::new(&path).exists(), "clean, it goes");
    }

    /// Bug this prevents: a backport worktree with a submodule kept for good, with a warning,
    /// because `git worktree remove` refuses any worktree that holds a submodule, though gea's
    /// own checks (no change, no untracked or hidden file, nothing stopped) found nothing to
    /// keep. Refused for that alone, it is removed with `--force`.
    #[test]
    fn a_clean_worktree_with_a_submodule_is_removed() {
        let (scratch, git) = real_clone();
        let sh = |dir: &Path, args: &[&str]| {
            let mut c = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(c.current_dir(dir));
            let out = c
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(["-c", "protocol.file.allow=always"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let lib = tempfile::tempdir().unwrap();
        sh(lib.path(), &["init", "-q", "-b", "main"]);
        sh(lib.path(), &["commit", "-q", "--allow-empty", "-m", "lib"]);
        sh(scratch.path(), &["submodule", "add", "-q", lib.path().to_str().unwrap(), "lib"]);
        sh(scratch.path(), &["commit", "-q", "-m", "add lib"]);
        let path = worktree_path(&git, "fix/back").unwrap();
        sh(scratch.path(), &["worktree", "add", "--quiet", "-b", "fix/back", &path, "HEAD"]);
        sh(Path::new(&path), &["submodule", "update", "-q", "--init"]);
        let tree = gitea_core::context::git::GitCli::in_dir(&path);
        // Bug this prevents: the `--force` that git needs for a submodule throwing away work
        // inside it: a commit made there (its HEAD off the recorded commit), or an untracked
        // file. Either keeps the worktree, whatever the configuration hides from `git status`.
        sh(scratch.path(), &["config", "diff.ignoreSubmodules", "all"]);
        let sub = Path::new(&path).join("lib");
        sh(&sub, &["commit", "-q", "--allow-empty", "-m", "work in the submodule"]);
        remove_worktree(&git, Some(&tree), &path);
        assert!(Path::new(&path).exists(), "a commit in the submodule keeps it");
        sh(&sub, &["checkout", "-q", "HEAD~1"]);
        std::fs::write(sub.join("notes"), "mine\n").unwrap();
        remove_worktree(&git, Some(&tree), &path);
        assert!(sub.join("notes").is_file(), "an untracked file in the submodule keeps it");
        std::fs::remove_file(sub.join("notes")).unwrap();
        remove_worktree(&git, Some(&tree), &path);
        assert!(!Path::new(&path).exists(), "removed");
    }

    /// Removing a backport's worktree removes the directories it alone filled under
    /// `gea/backport`, up to and including `gea/`, and nothing above.
    #[test]
    fn removing_a_worktree_tidies_the_directories_it_alone_filled() {
        let (scratch, git) = real_clone();
        let path = worktree_path(&git, "fix/back").unwrap();
        assert!(git.run(&["worktree", "add", "--quiet", "-b", "fix/back", &path, "HEAD"]).is_ok());
        remove_worktree(&git, None, &path);
        let common = scratch.path().join(".git");
        assert!(!common.join("gea").exists(), "gea/backport/fix/back and its parents are gone");
        assert!(common.join("HEAD").exists(), "the git directory itself stays");
    }

    /// Bug this prevents: an earlier backport's leftover directory stopping `worktree add` with
    /// git's own "already exists". One git still knows is named with `git worktree remove`; one
    /// it has forgotten, by removing the directory: nothing tells it to `git worktree prune`,
    /// which would forget every missing worktree of the clone, not only this one.
    #[test]
    fn a_leftover_worktree_directory_is_named_with_how_to_clear_it() {
        let (_scratch, git) = real_clone();
        let path = worktree_path(&git, "backport-42-release-1").unwrap();
        assert!(git.run(&["worktree", "add", "--quiet", "--detach", &path, "HEAD"]).is_ok());
        let known = worktree_path(&git, "backport-42-release-1").expect_err("there");
        assert!(known.to_string().contains("git worktree remove --force"), "{known}");
        let orphan = worktree_path(&git, "backport-42-release-2").unwrap();
        std::fs::create_dir_all(&orphan).unwrap();
        let unknown = worktree_path(&git, "backport-42-release-2").expect_err("there");
        assert!(!unknown.to_string().contains("worktree prune"), "{unknown}");
        assert!(unknown.to_string().contains("remove the directory"), "{unknown}");
    }

    /// Bug this prevents: `--continue` after its worktree was removed by hand running a global
    /// `git worktree prune`, forgetting every other missing worktree of the clone as well. Only
    /// this backport's own record is removed.
    #[test]
    fn a_gone_worktree_forgets_only_its_own_record() {
        let git = FakeGit::repo();
        assert_eq!(live_worktree(&git, Some("/gone/backport-42".to_owned())), None);
        let lines = git.command_lines().join("\n");
        assert!(lines.contains("worktree remove --force /gone/backport-42"), "{lines}");
        assert!(!lines.contains("worktree prune"), "{lines}");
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
                "gea pr backport 42 --host git.work.example -R o/r --to release/2 --to release/3 \
                 -m 'v 1.0' --keep"
            ),
            "{said}"
        );
    }

    /// Several targets with some failed: exit 1, each named with its reason, and a retry that
    /// backports only the failed ones to the same repository with the same flags.
    #[test]
    fn failed_targets_carry_a_retry_for_just_those() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let argv = ["x", "42", "--to", "a", "--to", "b", "--to", "c", "-m", "v 1.0"];
        let args = <Harness as clap::Parser>::try_parse_from(argv).unwrap().args;
        let host = gitea_core::config::HostKey::parse("git.work.example").unwrap();
        let slug = RepoSlug::new("o", "r");
        let again = Again { n: 42, host: &host, slug: &slug, args: &args };
        let failed = vec![
            ("b".to_owned(), conflicted("push refused".to_owned())),
            ("c".to_owned(), conflicted("cherry-picking to c conflicts".to_owned())),
        ];
        let e = failure(failed, 3, &again, &[], &RESUME, &[]);
        assert_eq!(e.exit_code(), 1);
        let ErrorKind::TargetsFailed { phase, failed, total, retry, .. } = e.kind() else {
            panic!("several targets fail as TargetsFailed: {:?}", e.kind())
        };
        assert_eq!((*phase, failed.len(), *total), (TargetsPhase::Act, 2, 3));
        assert_eq!(
            retry.as_ref().map(ToString::to_string).as_deref(),
            Some("gea pr backport 42 --host git.work.example -R o/r --to b --to c -m 'v 1.0'")
        );
    }

    const MERGED: &str = r#"{"number":42,"title":"Fix it","body":"why","state":"closed","merged":true,"merge_commit_sha":"a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1","merge_base":"b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1","html_url":"https://forge.test/o/r/pulls/42","labels":[{"id":7,"name":"bug"}],"head":{"ref":"fix","sha":"h1"},"base":{"ref":"main","sha":"b"}}"#;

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
            .with_config("branch.backport-42-release-1.gea-backport-state", "picked")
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

    /// `--continue` whose push the server rejects keeps the branch (it may hold conflicts
    /// resolved by hand) and says so: kept, how to finish it once the server's branch is gone,
    /// and how to drop it.
    #[test]
    fn continue_rejected_by_the_server_says_the_branch_is_kept() {
        let fake = server();
        let make = || {
            on_kept_branch().with_response(GitOutput::failure(
                1,
                " ! [rejected]        backport-42-release-1 -> backport-42-release-1 \
                 (non-fast-forward)\nerror: failed to push",
            ))
        };
        let err = testing::run_argv(&["pr", "backport", "--continue", "--yes"], fake.clone(), make)
            .expect_err("rejected");
        let said = err.ctx.hint.clone().unwrap_or_default();
        assert!(said.contains("the local branch backport-42-release-1 is kept"), "{said}");
        assert!(said.contains("git branch -D backport-42-release-1"), "{said}");
        testing::assert_pasteable(&said);
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls").is_empty());
    }

    /// Bug this prevents: a kept backport whose cherry-pick was aborted, so its branch has
    /// nothing beyond the target, ending `--continue` with "nothing to backport" and no way out;
    /// a fresh run then met the same kept branch. The error says how to drop it and start again.
    #[test]
    fn a_kept_branch_with_nothing_on_it_says_how_to_start_again() {
        let fake = server();
        let make = || {
            FakeGit::repo()
                .with_branch("backport-42-release-1")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.backport-42-release-1.gea-backport", "42")
                .with_config("branch.backport-42-release-1.gea-backport-target", "release/1")
                .with_config("branch.backport-42-release-1.gea-backport-onto", "onto")
                .with_config("branch.backport-42-release-1.gea-backport-state", "picked")
                .with_config("branch.backport-42-release-1.gea-backport-repo", "o/r")
                .with_config("branch.backport-42-release-1.gea-backport-host", "forge.test")
                .with_response(out("")) // rev-list onto..branch: the pick was aborted
        };
        let err = testing::run_argv(&["pr", "backport", "--continue", "--yes"], fake.clone(), make)
            .expect_err("nothing on it");
        let said = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(said.contains("git branch -D backport-42-release-1"), "{said}");
        assert!(
            said.contains("gea pr backport 42 --host forge.test -R o/r --to release/1"),
            "{said}"
        );
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls").is_empty());
    }

    /// A branch kept in a fork's clone, for `o/r`'s pull request: `origin` is the fork, and the
    /// repository the checkout resolves on its own is the fork's.
    fn on_kept_branch_in_a_fork() -> FakeGit {
        FakeGit::repo()
            .with_branch("backport-42-release-1")
            .with_remote("origin", "https://forge.test/me/r.git")
            .with_remote("upstream", "https://forge.test/o/r.git")
            .with_config("branch.backport-42-release-1.gea-backport", "42")
            .with_config("branch.backport-42-release-1.gea-backport-target", "release/1")
            .with_config("branch.backport-42-release-1.gea-backport-onto", "onto")
            .with_config("branch.backport-42-release-1.gea-backport-state", "picked")
            .with_config("branch.backport-42-release-1.gea-backport-repo", "o/r")
            .with_config("branch.backport-42-release-1.gea-backport-host", "forge.test")
            .with_response(out("picked")) // rev-list onto..branch
    }

    /// Bug this prevents: `gea pr backport 42 -R o/r --keep` in a fork's clone, then a bare
    /// `--continue`, reading #42 in the fork (another pull request, or none) and opening the
    /// backport there. The repository `--keep` recorded is the one read and written.
    #[test]
    fn continue_in_a_fork_reaches_the_recorded_repository() {
        let fake = server();
        let (result, printed) = testing::run_captured(
            &["pr", "backport", "--continue", "--yes"],
            fake.clone(),
            on_kept_branch_in_a_fork,
        );
        result.unwrap();
        assert_eq!(printed, "https://forge.test/o/r/pulls/43\n");
        assert_eq!(testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls/42").len(), 1);
        assert!(testing::calls(&fake, "GET", "/api/v1/repos/me/r/pulls/42").is_empty());
        let sent = testing::body(&fake, "POST", "/api/v1/repos/o/r/pulls");
        assert_eq!(sent["head"], "backport-42-release-1");
    }

    /// A `-R` naming another repository than the one recorded is refused, naming the command that
    /// reaches the recorded one, rather than read there.
    #[test]
    fn continue_refuses_a_repo_flag_for_another_repository() {
        let fake = server();
        let err = testing::run_argv(
            &["pr", "backport", "--continue", "--yes", "-R", "me/r"],
            fake.clone(),
            on_kept_branch_in_a_fork,
        )
        .expect_err("another repository");
        assert_eq!(err.exit_code(), 2);
        assert!(
            err.to_string().contains("gea pr backport --continue --host forge.test -R o/r"),
            "{err}"
        );
        assert_eq!(fake.call_count(), 0);
    }

    /// A clone whose `origin` has `main` and #42's head, and no target branch at all.
    fn clone_without_targets() -> FakeGit {
        FakeGit::repo()
            .with_branch("main")
            .with_remote("origin", "https://forge.test/o/r.git")
            .with_advertised("refs/heads/main", "b")
            .with_rev("b^{commit}")
            .with_advertised("refs/pull/42/head", "h1")
            .with_rev("h1^{commit}")
            .with_response(out("m1 b1 h1")) // the merge commit's parents
            .with_response(out("c1")) // what it landed
    }

    /// Bug this prevents: one target failing came back as a generic conflict (exit 1), its own
    /// kind, exit code and hint lost. With one target the target's error is the command's. With
    /// several, the combined error exits as every other several-target command does: the code
    /// they share, a usage refusal being 1 once anything was attempted.
    #[test]
    fn one_targets_failure_is_the_commands_own_error() {
        let argv = ["pr", "backport", "42", "--to", "release/1", "--yes"];
        let err = testing::run_argv(&argv, server(), clone_without_targets).expect_err("no target");
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(matches!(err.kind(), ErrorKind::Usage { .. }), "{:?}", err.kind());
        assert!(err.to_string().contains("refs/heads/release/1"), "{err}");

        let argv = ["pr", "backport", "42", "--to", "release/1", "--to", "release/2", "--yes"];
        let err = testing::run_argv(&argv, server(), clone_without_targets).expect_err("neither");
        assert!(matches!(err.kind(), ErrorKind::TargetsFailed { .. }), "{:?}", err.kind());
        assert_eq!(err.exit_code(), 1, "{err}");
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

    /// Bug this prevents: `--to release/1 --to release/1` backporting to the same branch twice,
    /// the second run meeting the first one's backport branch. Refused before anything is asked.
    #[test]
    fn a_repeated_target_is_refused() {
        let fake = Arc::new(testing::transport());
        let argv = ["pr", "backport", "42", "--to", "release/1", "--to", "b", "--to", "release/1"];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).expect_err("twice");
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("release/1"), "{err}");
        assert_eq!(fake.call_count(), 0);
    }

    /// Bug this prevents: every unfinished backport said "finish it with --continue", though one
    /// still `picking` has conflicts to resolve first, where `--continue` only refuses. The
    /// headline and the advice follow the recorded state.
    #[test]
    fn an_unfinished_backport_is_worded_by_its_state() {
        let finish = resume_cmd().flag_value("--branch", "b");
        let picking = already_unfinished("b", BackportState::Picking, &finish);
        assert!(
            picking.contains("conflicts") && picking.contains("cherry-pick --continue"),
            "{picking}"
        );
        assert!(picking.contains(&finish.to_string()), "{picking}");
        let picked = already_unfinished("b", BackportState::Picked, &finish);
        assert!(!picked.contains("conflicts") && picked.contains("not open yet"), "{picked}");
        assert!(picked.contains(&finish.to_string()), "{picked}");
    }

    /// Bug this prevents: `--to release/1.2 --to release-1.2` making both backports on one
    /// branch, `backport-42-release-1.2`, the second meeting the first. Refused before anything
    /// is asked (the number is not known yet), naming both targets.
    #[test]
    fn targets_whose_default_branches_collide_are_refused() {
        let fake = Arc::new(testing::transport());
        let argv = ["pr", "backport", "42", "--to", "release/1.2", "--to", "release-1.2"];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).expect_err("collide");
        assert_eq!(err.exit_code(), 2, "{err}");
        let said = err.to_string();
        assert!(said.contains("release/1.2") && said.contains("release-1.2"), "{said}");
        assert!(said.contains("backport-<number>-release-1.2"), "{said}");
        assert_eq!(fake.call_count(), 0);
    }

    /// A title is the author's text: the opened pull request's URL line is defanged, and so is a
    /// conflict naming a hostile file.
    #[test]
    fn hostile_file_names_are_defanged() {
        let said = conflict("release/1", "b", &["a\u{1b}]0;x\u{7}".to_owned()], None);
        assert!(!said.contains('\u{1b}'), "{said:?}");
    }

    /// Bug this prevents: the placeholder for a recorded repository holding an address that may
    /// hide a password quoted, as though it were the repository recorded.
    #[test]
    fn a_withheld_recorded_repository_is_not_quoted() {
        let said = not_owner_name("//u:s3cret@h/o").to_string();
        assert!(said.contains(gitea_core::types::WITHHELD_VALUE) && !said.contains('"'), "{said}");
        assert!(not_owner_name("a/b/c").to_string().contains("\"a/b/c\""));
    }
}
