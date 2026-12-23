//! `gea ci` — CI status, logs and reruns for a pull request, branch or commit.
//!
//! The *context* layer over `gea run`: where `gea run` addresses one run precisely, `gea ci`
//! answers "what is CI doing for this pull request / branch / commit / where I am" and goes from
//! there to logs, watch and rerun without the user ever typing an id. The commit SHA is the join
//! key throughout — a target resolves to a SHA, and runs are listed with the server-side
//! `head_sha` filter, which (unlike `--branch`) finds `pull_request` runs, whose `head_branch`
//! Gitea leaves empty. [`target`] is that resolution.
//!
//! # Built for a reader who is a script as often as a person
//!
//! * **No pickers.** An ambiguous `--job` is refused with every candidate listed, labelled with
//!   its workflow, never guessed and never prompted for.
//! * **The exit code is the verdict.** `gea ci` exits 1 (`ErrorKind::CiFailed`) when a selected
//!   run failed, 8 (`ErrorKind::CiPending`) while one is unfinished — or, for `gea ci watch`,
//!   when no run ever appeared (`ErrorKind::CiNoRuns`) — 0 otherwise — under
//!   `--json` too, as `gea pr checks` does — so `case $?` is all a script needs.
//! * **Every human view ends with the next command**, on stdout so an agent reading the output
//!   sees it: `next: gea ci logs 2626` when something failed, `next: gea ci watch 2626` while
//!   something is running.
//!
//! # Superseded runs are hidden
//!
//! One commit collects several runs of one workflow: a re-push, a manual rerun, a cancelled
//! duplicate. Only the newest says anything about the commit now, so every subcommand works on
//! [`target::latest_per_workflow`]'s selection; `gea ci status --all` shows the rest, marked
//! superseded, without letting them into the exit code.
//!
//! See `docs/superpowers/specs/2026-10-09-ci-porcelain-design.md`.

mod logs;
pub(crate) mod target;
mod view;
mod watch;

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_core::error::{Error, ErrorKind, FailedRun, Result, StepFailure, TargetsPhase};
use gitea_core::types::{RepoRef, RepoSlug};
use gitea_model::ActionWorkflowRun;

use crate::args::actions::unreadable_reason;
use crate::args::{ActionsOutcome, Verdict};
use crate::cmd::run::{RUN_FIELDS, Rerun, request_rerun, warn_if_actions_disabled, workflow_file};
use crate::cmd::run_ref::JobRef;
use crate::cmd::support;
use crate::cmd::support::{Emit, FieldTable, Interval, Prepared};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

use target::{Resolved, Target, latest_per_workflow, sort_for_display};

/// `gea ci --help`. Set on the `Porcelain::Ci` variant, because a variant's doc comment
/// overrides a `long_about` on the struct it wraps.
pub const LONG_ABOUT: &str = "\
CI status, logs and reruns for a pull request, branch or commit.

TARGET is one of:
  (nothing)        the branch you are on, as the server has it
  42, #42, a URL   a pull request
  f36d1a7          a commit (7-64 hex characters, at least one a letter)
  anything else    a branch; its open pull request when it has one

Every target becomes one commit, and gea ci shows the Actions runs for that commit,
including pull_request runs, which Gitea files under no branch. Only the newest run of
each workflow is shown; a run it superseded is hidden (`gea ci status --all` shows it,
marked superseded; it never changes the exit code).

`gea ci [TARGET]` is `gea ci status [TARGET]`. A branch named like a subcommand needs
the explicit form: `gea ci status logs`.

Exit codes: 0 when every run passed (success, skipped or neutral), 1 when a run failed
or finished with no conclusion or one gea does not know (a note on stderr names it), 8
while a run has not finished; `gea run view --exit-status` judges a run by the same
rule. The same under --json. A commit with no runs at all is 0 for `gea ci status` (an
empty listing is not an error); to gate on CI, use `gea ci watch`, which exits 8 when
no run appears within --appear-timeout.

  gea ci                     # CI for the branch you are on
  gea ci 2626                # CI for pull request #2626
  gea ci logs 2626           # the logs of its failed jobs
  gea ci watch && gea pr merge
  gea ci --json id,status,conclusion";

#[derive(Debug, ClapArgs)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<Cmd>,
    // Bare `gea ci [TARGET]` is `gea ci status [TARGET]`.
    #[command(flatten)]
    pub status: StatusArgs,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Show the CI runs for a target, failed jobs first (the default)
    #[command(long_about = "\
Show the CI runs for a target: each workflow's newest run, failed first, with the jobs
that failed under it and why a waiting job is waiting. Ends with the next command to run.

Exit codes: 0 passed, 1 failed, 8 still running. The same under --json. No runs at all
is 0 (an empty listing is not an error); gate on `gea ci watch` instead, which exits 8.
--all only adds the superseded runs to what is shown; the exit code and the next command
still come from each workflow's newest run. Actions runs have no `warning` state; a
commit status of `warning` from external CI counts as failed in `gea commit status` and
`gea pr checks`, as in Gitea's combined state.

  gea ci status
  gea ci status 2626 --workflow ci.yml
  gea ci status main --all --json id,status,conclusion")]
    Status(StatusArgs),
    /// Print the logs of the failed jobs
    #[command(long_about = "\
Print job logs for a target's runs, each under a `==> workflow / job (run, job) <==`
header. By default only the jobs that failed; --all prints every job, --job one.

When nothing failed: exit 8 if something is still running, else 0.

  gea ci logs
  gea ci logs 2626 --job \"Fast Checks\"
  gea ci logs main --all --workflow ci.yml")]
    // Boxed: inline, its log-shaping flags make `ci` the largest command, and the CLI enum
    // lopsided.
    Logs(Box<LogsArgs>),
    /// Wait for a target's CI to finish, then show it
    #[command(long_about = "\
Poll a target's runs until every one has finished, printing each status change to
stderr, then print `gea ci status` and exit as it does (--exit-status is implied: 0
passed, 1 failed). When no run exists yet, keep polling up to --appear-timeout; if none
appears, exit 8 (no CI result yet) rather than 0, so `gea ci watch && gea pr merge` never
merges a commit CI did not look at.

Ctrl-C stops it at once.

  gea ci watch
  gea ci watch 2626 --interval 10
  gea ci watch && gea pr merge")]
    Watch(WatchArgs),
    /// Rerun the failed jobs of every failed run
    #[command(long_about = "\
For each of a target's runs that failed, rerun its failed jobs (and the jobs that depend
on them) — the route `gea run rerun --failed` takes. Runs that passed are not touched.

  gea ci rerun
  gea ci rerun 2626 --workflow ci.yml")]
    Rerun(RerunArgs),
}

// No doc comment on purpose: it would become the `about` of whatever flattens this struct, and
// bare `gea ci` flattens it.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct StatusArgs {
    /// A pull request (42, #42, URL), a branch, or a commit. Defaults to the branch you are on
    #[arg(value_name = "TARGET")]
    pub target: Option<Target>,
    /// Also show runs a newer run of the same workflow superseded (display only: the exit code
    /// still comes from each workflow's newest run)
    #[arg(long)]
    pub all: bool,
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(short = 'W', long, value_name = "FILE", value_parser = crate::cmd::workflow::workflow_file_arg)]
    pub workflow: Option<String>,
}

#[derive(Debug, Clone, Default, ClapArgs)]
pub struct LogsArgs {
    /// A pull request (42, #42, URL), a branch, or a commit. Defaults to the branch you are on
    #[arg(value_name = "TARGET")]
    pub target: Option<Target>,
    /// Every job's log, not only the failed ones
    #[arg(long, conflicts_with = "job")]
    pub all: bool,
    /// Only this job: an id, or a name matched across every run
    #[arg(short = 'j', long, value_name = "ID|NAME")]
    pub job: Option<JobRef>,
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(short = 'W', long, value_name = "FILE", value_parser = crate::cmd::workflow::workflow_file_arg)]
    pub workflow: Option<String>,
    #[command(flatten)]
    pub shape: crate::cmd::run::LogShape,
}

#[derive(Debug, Clone, ClapArgs)]
pub struct WatchArgs {
    /// A pull request (42, #42, URL), a branch, or a commit. Defaults to the branch you are on
    #[arg(value_name = "TARGET")]
    pub target: Option<Target>,
    /// Seconds between polls
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = "5")]
    pub interval: Interval,
    /// Seconds to wait for a first run to appear before giving up
    #[arg(long = "appear-timeout", value_name = "SECONDS", default_value_t = 60,
          value_parser = clap::value_parser!(u64).range(0..=86400))]
    pub appear_timeout: u64,
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(short = 'W', long, value_name = "FILE", value_parser = crate::cmd::workflow::workflow_file_arg)]
    pub workflow: Option<String>,
}

#[derive(Debug, Clone, Default, ClapArgs)]
pub struct RerunArgs {
    /// A pull request (42, #42, URL), a branch, or a commit. Defaults to the branch you are on
    #[arg(value_name = "TARGET")]
    pub target: Option<Target>,
    /// Only runs of this workflow file, e.g. `ci.yml`
    #[arg(short = 'W', long, value_name = "FILE", value_parser = crate::cmd::workflow::workflow_file_arg)]
    pub workflow: Option<String>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so `gea ci --json` needs no host, no token and no network.
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(args.command.as_ref()))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            None => status(rt, emit, globals, &api, &args.status).await,
            Some(Cmd::Status(a)) => status(rt, emit, globals, &api, a).await,
            Some(Cmd::Logs(a)) => logs::run(rt, emit, globals, &api, a).await,
            Some(Cmd::Watch(a)) => watch::run(rt, emit, globals, &api, a).await,
            Some(Cmd::Rerun(a)) => rerun(rt, emit, globals, &api, a).await,
        }
    })
}

/// Which generated field table `--json` validates against. Only `status` prints a document;
/// `logs` is a text pump and `watch`/`rerun` end in `status`'s human view.
fn fields_for(cmd: Option<&Cmd>) -> FieldTable {
    match cmd {
        None | Some(Cmd::Status(_)) => RUN_FIELDS,
        Some(Cmd::Logs(_)) => FieldTable::Prose(crate::cmd::run::LOGS_ARE_TEXT),
        // It ends in `status`'s view, whose document `--jq` can still reach.
        Some(Cmd::Watch(_)) => {
            FieldTable::None("`ci watch` takes no field list (`gea ci status --json` does)")
        }
        Some(Cmd::Rerun(_)) => {
            FieldTable::Prose("`ci rerun` prints the next command, not a document")
        }
    }
}

/// The runs a subcommand works on: the newest per workflow (or all of them), optionally one
/// workflow's, in the order that puts what needs attention first.
pub(crate) fn select<'a>(
    runs: &'a [ActionWorkflowRun],
    all: bool,
    workflow: Option<&str>,
) -> Vec<&'a ActionWorkflowRun> {
    let mut picked = if all {
        let mut every: Vec<&ActionWorkflowRun> = runs.iter().collect();
        sort_for_display(&mut every);
        every
    } else {
        latest_per_workflow(runs)
    };
    if let Some(w) = workflow {
        // `.gitea/workflows/ci.yml` and `ci.yml` both mean the file Gitea reports as `ci.yml`.
        let want = w.rsplit('/').next().unwrap_or(w);
        picked.retain(|r| workflow_file(&r.path) == want);
    }
    picked
}

/// `gea ci <verb> [target]`, the command a hint names, always on this instance (`--host`, as
/// saved).
///
/// `-R` is added exactly when [`repo_flag`] says so, the same rule the advice of a
/// `CiFailed`/`CiPending`/`CiNoRuns` error follows, and that advice names the instance the
/// command ran against too, so the `next:` line and the error under it never name two different
/// commands.
///
/// Built by the same [`ci_command`](gitea_core::error::render::ci_command) as that advice, so it
/// is as pasteable: no credentials, and shell-quoted.
pub(crate) fn hint(verb: &str, resolved: &Resolved, globals: &GlobalOpts) -> String {
    command(verb, resolved, repo_flag(resolved, globals, FollowUp::Ci).as_ref()).to_string()
}

/// [`hint`], with the `-R` decision ([`repo_flag`]) already made, kept in parts for an error to
/// carry.
fn command(
    verb: &str,
    resolved: &Resolved,
    repo: Option<&RepoRef>,
) -> gitea_core::error::render::Command {
    gitea_core::error::render::ci_command(
        verb,
        resolved.selector.as_deref(),
        Some(&resolved.host.to_string()),
        repo.map(|r| &r.slug),
    )
}

/// The command a hint or an error's advice names next, for [`repo_flag`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FollowUp {
    /// `gea ci <verb> [target]`: a target written as a URL names its repository itself.
    Ci,
    /// `gea run view <id>`: a run id names no repository.
    Run,
}

/// The repository a follow-up command must name with `-R`, or `None` when it reaches the same
/// one without.
///
/// `-R` is carried over when the user gave it, or `--host`, so the command runs as printed from
/// wherever the user is — one that only works inside the checkout is not "the exact next
/// command", and one that drops `--host` reaches the checkout's host there. With neither, the
/// repository came from the checkout, where a `gea ci` command will run again; a target written
/// as a URL names its repository, so a `gea ci` command leaves `-R` off, while a `gea run`
/// command, whose run id names none, carries the repository the URL named.
///
/// The value always names the instance, as saved ([`Resolved::host`]), and is printed as
/// `--host <saved name> -R owner/name` ([`command`](gitea_core::error::render::command)): a
/// bare `-R owner/name` reaches whichever host the place it is run from does, which need not be
/// this one, and no guess about where that is is worth a command that reaches another instance.
///
/// The one source of this decision. [`hint`] prints it; the `gea ci` error variants carry it as
/// their `repo`, which `gitea-core` renders as `-R` whenever it is set.
pub(crate) fn repo_flag(
    resolved: &Resolved,
    globals: &GlobalOpts,
    follow_up: FollowUp,
) -> Option<RepoRef> {
    let is_url = resolved.selector.as_deref().is_some_and(gitea_core::types::written_as_address);
    let named = globals.repo.is_some() || globals.host.is_some();
    let carried = match follow_up {
        FollowUp::Ci => named && !is_url,
        FollowUp::Run => named || is_url,
    };
    carried.then(|| RepoRef { host: Some(resolved.host.to_string()), slug: resolved.slug.clone() })
}

/// The error `gea ci watch` ends with when no run appeared for the commit in time.
pub(crate) fn no_runs_error(
    resolved: &Resolved,
    globals: &GlobalOpts,
    workflow: Option<&str>,
) -> Error {
    Error::new(ErrorKind::CiNoRuns {
        repo: repo_flag(resolved, globals, FollowUp::Ci),
        target: resolved.selector.clone(),
        sha: resolved.sha.clone(),
        workflow: workflow.map(str::to_owned),
        note: resolved.note.clone(),
    })
}

/// The stderr note for a commit with nothing selected, and a check for the usual reason.
///
/// A `--workflow` that names no file, at the commit or on the default branch, is refused
/// instead: no run of a mistyped workflow says nothing about the commit, and must not pass.
pub(crate) async fn no_runs(
    rt: &Runtime,
    api: &Api,
    resolved: &Resolved,
    runs: &[ActionWorkflowRun],
    workflow: Option<&str>,
) -> Result<()> {
    if let Some(w) = workflow {
        crate::cmd::workflow::must_exist(api, &resolved.slug, w, &resolved.sha).await?;
    }
    note_no_runs(rt, api, resolved, runs, workflow).await;
    Ok(())
}

/// [`no_runs`]'s note alone, for a caller that checked the workflow before printing anything.
async fn note_no_runs(
    rt: &Runtime,
    api: &Api,
    resolved: &Resolved,
    runs: &[ActionWorkflowRun],
    workflow: Option<&str>,
) {
    support::warn(&no_runs_message(resolved, runs, workflow));
    if runs.is_empty() {
        warn_if_actions_disabled(rt, api, &resolved.slug).await;
    }
}

fn no_runs_message(
    resolved: &Resolved,
    runs: &[ActionWorkflowRun],
    workflow: Option<&str>,
) -> String {
    let at = format!("{} ({})", resolved.sha.short(), resolved.label);
    match workflow {
        Some(w) if !runs.is_empty() => {
            let mut have: Vec<&str> = runs.iter().map(|r| workflow_file(&r.path)).collect();
            have.sort_unstable();
            have.dedup();
            format!("no run of {w} for {at}; its runs are of: {}", have.join(", "))
        }
        _ => format!(
            "no Actions runs for {at}. The workflows' `on:` filters may not match, Actions may \
             be disabled, or the push has not been processed yet."
        ),
    }
}

// ----------------------------------------------------------------------------------- status

async fn status(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &StatusArgs,
) -> Result<()> {
    let resolved = target::resolve_target(rt, globals, api, args.target.as_ref()).await?;
    let runs = target::runs_for_sha(api, &resolved.slug, &resolved.sha).await?;
    let selected = select(&runs, args.all, args.workflow.as_deref());
    let shown = Shown {
        resolved: &resolved,
        runs: &runs,
        selected: &selected,
        workflow: args.workflow.as_deref(),
    };
    report(rt, emit, globals, api, &shown).await
}

/// The runs a commit has, and which of them a status view shows.
pub(crate) struct Shown<'a> {
    /// The commit the runs belong to.
    pub resolved: &'a Resolved,
    /// Every run of that commit.
    pub runs: &'a [ActionWorkflowRun],
    /// The ones to show: a subset of `runs`.
    pub selected: &'a [&'a ActionWorkflowRun],
    /// The `--workflow` filter, when one was given.
    pub workflow: Option<&'a str>,
}

/// Print the status view (or `--json`) for `selected`, and turn it into the exit code.
///
/// Shared by `status` and `watch`, which ends by printing exactly what `status` would.
///
/// `selected` is what to *show*; the verdict and the `next:` line always come from the newest
/// run of each workflow, so `--all` — a display flag — can never change the exit code. A run in
/// `selected` that a newer one superseded is marked as such in the human view and ignored by
/// both. An empty `selected` is success: a listing with nothing in it is not an error, and
/// gating on "CI looked at this commit" is `gea ci watch`'s job.
pub(crate) async fn report(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    shown: &Shown<'_>,
) -> Result<()> {
    let Shown { resolved, runs, selected, workflow } = *shown;
    // Before anything is printed: a workflow that is not there is refused, not shown as empty.
    if selected.is_empty()
        && let Some(w) = workflow
    {
        crate::cmd::workflow::must_exist(api, &resolved.slug, w, &resolved.sha).await?;
    }
    let machine = emit.machine();
    // The waiting diagnosis costs requests and only the human view prints it.
    let mut views = view::gather(api, &resolved.slug, selected, !machine).await?;
    view::mark_superseded(&mut views, runs, workflow);
    if machine {
        emit.json(selected)?;
    } else {
        let next = view::next_verb(&views).map(|verb| hint(verb, resolved, globals));
        let drawn = *emit.term();
        emit.text(&view::render(resolved, &views, &drawn, next.as_deref()))?;
    }
    if selected.is_empty() {
        note_no_runs(rt, api, resolved, runs, workflow).await;
    }
    view::verdict(resolved, &views, repo_flag(resolved, globals, FollowUp::Ci))
}

// ------------------------------------------------------------------------------------ rerun

async fn rerun(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &RerunArgs,
) -> Result<()> {
    let resolved = target::resolve_target(rt, globals, api, args.target.as_ref()).await?;
    let runs = target::runs_for_sha(api, &resolved.slug, &resolved.sha).await?;
    let selected = select(&runs, false, args.workflow.as_deref());
    if selected.is_empty() {
        no_runs(rt, api, &resolved, &runs, args.workflow.as_deref()).await?;
        return emit.nothing();
    }
    let reruns = rerun_failed(api, &resolved.slug, &selected, support::warn).await;
    // The reruns that went through are worth watching even when another was refused, or the
    // token or the connection failed on a later one.
    if reruns.reran > 0 {
        emit.line(&format!("next: {}", hint("watch", &resolved, globals)))?;
        // The note about it on a line of its own, never on the command's.
        if let Some(note) = &resolved.note {
            emit.line(&format!("note: {note}"))?;
        }
    }
    if reruns.into_result(&resolved, repo_flag(&resolved, globals, FollowUp::Ci))? == 0 {
        // Nothing printed, but `--output`'s file must still hold this run's empty answer.
        emit.nothing()?;
        support::warn(&format!(
            "no run failed for {} ({}); there is nothing to rerun",
            resolved.sha.short(),
            resolved.label
        ));
    }
    Ok(())
}

/// What [`rerun_failed`] did: how many runs it reran, and what stopped the others.
#[derive(Debug)]
pub(crate) struct Reruns {
    /// The runs whose failed jobs were rerun.
    pub reran: usize,
    /// What stopped the loop: a failure no other run would fare better against
    /// ([`stops_the_reruns`]), after the reruns before it.
    stopped: Option<Error>,
    /// How many failed runs were tried.
    tried: usize,
    /// Each run the server refused to rerun, named, in order. Said nowhere as it happened: the
    /// error [`Reruns::into_result`] answers lists each, as the target executor lists a failed
    /// target.
    refused: Vec<(String, Error)>,
    /// The first rerun a dry run withheld, which is the command's answer when nothing failed.
    withheld: Option<Error>,
    /// The failed runs skipped because their conclusion cannot be read, so there is no failed job
    /// in them to rerun; each was reported as it was skipped.
    unreadable: Vec<FailedRun>,
}

impl Reruns {
    /// How many runs were rerun; or what stopped the loop; or, once every run was tried, the
    /// refusals: the only run tried refused is its own error, and otherwise they are
    /// [`ErrorKind::TargetsFailed`] (naming each run, under the exit code they share or 1,
    /// retried by `gea ci rerun` for the same target), as the target executor reports one target
    /// or several; or the dry run's withheld write.
    ///
    /// Nothing rerun while a run of `resolved` that cannot be read counts as failed is the
    /// [`ErrorKind::CiFailed`] `gea ci` reports for it (exit 1, `repo` as [`repo_flag`]): a
    /// failure is still there, and rerunning did nothing about it.
    pub(crate) fn into_result(self, resolved: &Resolved, repo: Option<RepoRef>) -> Result<usize> {
        if let Some(stopped) = self.stopped {
            return Err(stopped);
        }
        let mut refused = self.refused;
        match (refused.len(), self.withheld) {
            (0, Some(withheld)) => Err(withheld),
            (0, None) if self.reran == 0 && !self.unreadable.is_empty() => {
                Err(Error::new(ErrorKind::CiFailed {
                    repo,
                    target: resolved.selector.clone(),
                    sha: resolved.sha.clone(),
                    failed: self.unreadable,
                    note: resolved.note.clone(),
                }))
            }
            (0, None) => Ok(self.reran),
            (1, _) if self.tried == 1 => match refused.pop() {
                Some((_, only)) => Err(only),
                None => Ok(self.reran),
            },
            // The runs' labels are not arguments `gea ci rerun` takes; the command for the same
            // target is the retry, as it reruns whatever is still failed and leaves the rest.
            (_, _) => {
                let failed =
                    refused.into_iter().map(|(run, e)| (run, StepFailure::from(&e))).collect();
                Err(Error::new(ErrorKind::TargetsFailed {
                    phase: TargetsPhase::Act,
                    failed,
                    total: self.tried,
                    retry: Some(command("rerun", resolved, repo.as_ref())),
                    retry_note: resolved.note.clone(),
                }))
            }
        }
    }
}

/// Whether a failed rerun stops the reruns after it: what stops any batch
/// ([`Error::stops_a_batch`]), and also a 403 and every 5xx.
///
/// Stricter than the target executor's rule on purpose. There a 403 or a 500 can be about the
/// one object a target named, so the next target is tried. Here every request is the same
/// rerun route on the same repository: the permission to rerun is the repository's, not one
/// run's, so a 403 for one run is a 403 for all of them, and a server failing to rerun one run
/// is failing on the route every other run would take.
fn stops_the_reruns(e: &Error) -> bool {
    e.stops_a_batch()
        || matches!(
            e.kind(),
            ErrorKind::Forbidden { .. }
                | ErrorKind::ServerError { .. }
                | ErrorKind::UnexpectedStatus { status: 403 | 500..=599, .. }
        )
}

/// Rerun the failed jobs of every failed run in `selected`, saying so for each as it goes.
///
/// Only a [`Verdict::Failed`] run is rerun. A run that passed or
/// is still going is not touched: rerunning a green workflow is not what "rerun CI" means, and
/// Gitea refuses one that has not finished. Nor is one whose conclusion cannot be read: it
/// counts as failed for the exit code, but there is no failed job in it to rerun, so it is
/// skipped with [`unreadable_reason`] said and kept for [`Reruns::into_result`]. A failure that
/// every run would meet alike ([`stops_the_reruns`]: a token refused or short of a scope,
/// a 403, the connection gone, the server failing, the rate limit) stops the loop and is [`Reruns::into_result`]'s answer,
/// with the reruns before it still counted, and the refusals before it and the runs not tried
/// said through `say` as the target executor says them; any other refusal is about that run, so
/// the next run is tried, and one refusal does not leave the rest unrerun. A refusal is not said
/// as it happens: [`Reruns::into_result`]'s error lists it, once.
pub(crate) async fn rerun_failed(
    api: &Api,
    slug: &RepoSlug,
    selected: &[&ActionWorkflowRun],
    mut say: impl FnMut(&str),
) -> Reruns {
    let mut reruns = Reruns {
        reran: 0,
        stopped: None,
        tried: 0,
        refused: Vec::new(),
        withheld: None,
        unreadable: vec![],
    };
    let failing: Vec<&ActionWorkflowRun> =
        selected.iter().copied().filter(|r| r.verdict().fails()).collect();
    let label = |run: &ActionWorkflowRun| format!("{} (run {})", workflow_file(&run.path), run.id);
    for (i, run) in failing.iter().enumerate() {
        let workflow = workflow_file(&run.path);
        if run.verdict() == Verdict::Unreadable {
            say(&format!(
                "skipped {workflow} (run {}): it {}; there is no failed job in it to rerun",
                run.id,
                unreadable_reason(&run.conclusion)
            ));
            reruns.unreadable.push(view::failed_run(run, Vec::new()));
            continue;
        }
        reruns.tried += 1;
        match request_rerun(api, slug, run.id, Rerun::Failed).await {
            Ok(_) => {
                say(&format!("reran failed jobs of {workflow} (run {})", run.id));
                reruns.reran += 1;
            }
            Err(e) if gitea_core::dry_run::withheld(&e) => {
                reruns.withheld = reruns.withheld.or(Some(e));
            }
            Err(e) if stops_the_reruns(&e) => {
                let before: Vec<(String, StepFailure)> =
                    reruns.refused.iter().map(|(l, e)| (l.clone(), StepFailure::from(e))).collect();
                let rest: Vec<String> = failing[i + 1..]
                    .iter()
                    .filter(|r| r.verdict() != Verdict::Unreadable)
                    .map(|r| label(r))
                    .collect();
                support::targets::say_stopped(&mut say, &before, &rest, &label(run));
                reruns.stopped = Some(e);
                break;
            }
            Err(e) => reruns.refused.push((label(run), e)),
        }
    }
    reruns
}

#[cfg(test)]
mod tests;
