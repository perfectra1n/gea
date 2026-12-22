//! A commit's status checks: read, rendered, and turned into an exit code.
//!
//! Shared by `gea pr checks` (the checks on a pull request's head) and `gea commit status` (the
//! checks on any commit), so the two cannot disagree about what "passed" means, how the table
//! looks, or which exit code a script sees. Everything here is about a [`CombinedStatus`]; what
//! it was asked about travels as a [`CheckSubject`].
//!
//! # The exit-code contract
//!
//! `gh pr checks` exits **0** when everything passed, **1** when something failed, and **8** when
//! checks are still running. That third code is the whole reason the command is scriptable:
//!
//! ```sh
//! gea pr checks; case $? in 0) merge;; 8) sleep 60;; *) investigate;; esac
//! ```
//!
//! | exit | when | how |
//! | --- | --- | --- |
//! | 0 | every check passed (`success`, `skipped`), or none reported | `Ok(())`, with a `no checks` note on a terminal |
//! | 1 | at least one check is `failure`, `error` or `warning`; a failure outranks a pending sibling | [`ErrorKind::ChecksFailed`] |
//! | 8 | nothing failed and at least one check is pending or queued | [`ErrorKind::ChecksPending`] |
//!
//! `--json` gets the same exit code; its stdout is the [`CombinedStatus`] document alone.
//!
//! Both errors go through the taxonomy rather than around it: exit codes come from
//! [`ErrorKind::exit_code`] and from nowhere else, so the one table cannot drift from
//! `docs/output.md`. `ChecksPending` renders "nothing has failed — the checks simply have not
//! finished", with the still-running check names as facts. `ChecksFailed` used to be the last
//! `std::process::exit` in the tree, for want of a variant: `ChecksPending` is deliberately *not*
//! a flavour of "checks failed", and every other exit-1 variant would print advice about
//! something that did not happen — `Conflict` and `StateConflict` announce a server refusal that
//! never came, and `RunFailed` points at `gea run view <run>`, which is wrong for any check
//! posted through the commit-status API by external CI. `ChecksFailed` adds no prose the table
//! did not already print; its whole job is that the exit code comes from
//! [`ErrorKind::exit_code`] like every other status, where a test can observe it without
//! spawning a process.
//!
//! # A commit with no CI at all
//!
//! There is a standing complaint that fetching a pull request's status errors out on repositories
//! with no CI. `GET /repos/{owner}/{repo}/commits/{sha}/status` on such a commit answers with an
//! object whose `state` is the empty string and whose `statuses` list is empty — which is not an
//! error, and must not be reported as a decode failure or as "checks failed". Here it is reported as
//! *no checks*, with exit 0, because a repository that runs no CI has not failed anything.
//!
//! # Using it
//!
//! A leaf resolves its subject to a commit and calls [`show`], which reads, prints and exits.
//! A view that only summarises (`pr status`) calls [`combined`] and [`summary`]. A leaf that
//! filters or waits first reads with [`combined`], narrows with [`Required`], waits with
//! [`watch`], and prints and exits with [`present`].
//!
//! # Required checks
//!
//! [`Required`] is what the base branch's protection makes a merge wait for, read from
//! `GET /branches/{base}` (which needs no admin rights, unlike `/branch_protections`). A required
//! pattern that no check has reported yet is shown as a pending row named after the pattern, so
//! `--required` exits 8 until it reports, exactly as the server keeps the merge button disabled.

use crate::output::table::Cell;
use std::io::Write;
use std::ops::ControlFlow;
use std::time::Duration;

use crate::cmd::support::glob::{Dialect, Glob};
use gitea_client::Api;
use gitea_core::config::HostKey;
use gitea_core::error::{CheckSubject, FailedCheck};
use gitea_core::types::{CommitSha, RepoRef, RepoSlug};
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::{Branch, CombinedStatus, CommitStatus, CommitStatusState};

use crate::cmd::run_ref::parse_run_url;
use crate::cmd::support::poll::{Observation, Outage, Tick, Ticker, changes};
use crate::cmd::support::render::Blank;
use crate::cmd::support::{self, Emit};
use crate::output::Term;
use crate::output::table::{Table, defang_line};
use crate::runtime::Runtime;

/// `gh`'s exit code for "the checks have not finished yet".
pub const EXIT_PENDING: i32 = 8;

/// `gh`'s exit code for "a check failed".
pub const EXIT_FAILED: i32 = 1;

/// What the checks add up to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// No check reported at all.
    None,
    /// Every check passed (or was skipped).
    Passed,
    /// Nothing failed, and at least one check has not finished.
    Pending,
    /// At least one check failed.
    Failed,
}

impl Verdict {
    /// The verdict as one word: `none`, `passed`, `pending`, `failed`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Passed => "passed",
            Self::Pending => "pending",
            Self::Failed => "failed",
        }
    }
}

/// How one check counts towards the verdict and the summary line.
///
/// The one reading of a check's state: `failure`/`error`/`warning` failed, `pending` or empty
/// (queued) is pending, `skipped` is skipped, and everything else — `success`, and any state a
/// newer server invents — passed.
///
/// `warning` is a failure because Gitea makes it one, required or not: `CommitStatusStates.Combine`
/// (`modules/commitstatus/commit_status.go`, Gitea 28.4) folds `error`, `failure` *and*
/// `warning` into `failure`. That is the combined `state` the status API itself reports for every
/// context (`services/convert/status.go`, through `CalcCommitStatus`), and what
/// `services/pull/commit_status.go` merges on: over the required contexts when there are some,
/// over every status when the protection names none. So gea reads it the same everywhere, in the
/// exit code and in `--watch`; counting it as passed would let `gea pr checks && gea pr merge`
/// walk into a merge the server refuses, and disagree with the server's own combined state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tally {
    Passed,
    Failed,
    Pending,
    Skipped,
}

/// How one check counts. An empty status is Gitea's "queued but not started", so it is pending.
pub(crate) fn tally(check: &CommitStatus) -> Tally {
    match &check.status {
        CommitStatusState::Failure | CommitStatusState::Error | CommitStatusState::Warning => {
            Tally::Failed
        }
        CommitStatusState::Pending => Tally::Pending,
        CommitStatusState::Unknown(s) if s.is_empty() => Tally::Pending,
        CommitStatusState::Skipped => Tally::Skipped,
        _ => Tally::Passed,
    }
}

/// Decide from the individual statuses, not from `state`.
///
/// `CombinedStatus.state` is one value, and on a repository with no CI it is the empty string, which
/// no enum arm means. Reading the statuses list is unambiguous: nothing there is `None`, any failure
/// is `Failed` (a failure outranks a pending sibling, because waiting for a run that already failed
/// is a wasted loop), any pending is `Pending`, otherwise `Passed`.
pub fn verdict(status: &CombinedStatus) -> Verdict {
    if status.statuses.is_empty() {
        return Verdict::None;
    }
    let mut pending = false;
    for check in &status.statuses {
        match tally(check) {
            Tally::Failed => return Verdict::Failed,
            Tally::Pending => pending = true,
            Tally::Passed | Tally::Skipped => {}
        }
    }
    if pending { Verdict::Pending } else { Verdict::Passed }
}

/// The combined status of `sha`, treating "this repository has no CI" as an empty result.
///
/// A 404 on the status endpoint means the *commit* is not known to the instance — which happens for
/// an AGit pull request whose commits have been garbage-collected, and for a fork whose objects were
/// never mirrored. Neither is a check failure, so both come back as an empty status rather than as an
/// error the user cannot act on. A caller that needs the commit to exist checks that first.
///
/// That reading, a bare 404 included (the client classifies one under `/repos/{owner}/{repo}` as
/// a missing repository, unprobed), is only sound once the repository is known to exist: every
/// caller has read something in it first (`pr checks` and `pr status` the pull request, `pr
/// list --local` the pull request list, `commit status` the commit itself), so a repository
/// that is not there fails there, never here as "no checks". A new caller must do the same.
///
/// Every page of `statuses` is read: the route pages them, and a verdict over the first page alone
/// passes a commit whose failed check is on the second. The walk ends on an empty page, a page
/// with nothing new (a server that ignores `page`), or once the route's `x-total-count` statuses
/// were read. A short page is never the end, even after a full one, as the shared paginator has
/// it: an instance whose `max_response_items` is below the page size asked for clamps every page
/// without saying so, and a route may filter a page after cutting it. With no `x-total-count`,
/// the body's `total_count` ends the walk once reached only when it is larger than its page and
/// that page holds no more than the limit asked for: Gitea's counts the page it came with
/// (`ToCombinedStatus`), which cannot end the walk. When more than one page held statuses, the
/// `state` and `total_count` are recomputed over all of them ([`combined_state`]).
pub async fn combined(api: &Api, slug: &RepoSlug, sha: &CommitSha) -> Result<CombinedStatus> {
    let mut first: Option<CombinedStatus> = None;
    let mut statuses: Vec<CommitStatus> = Vec::new();
    let mut pages = 0_u32;
    let walked = support::envelope(
        None,
        async |page| {
            let query = gitea_client::query::RepoGetCombinedStatusByRefQuery::default()
                .with_limit(support::PAGE_SIZE)
                .with_page(page);
            let (mut got, info) =
                api.combined_status_page(&slug.owner, &slug.name, sha.as_str(), &query).await?;
            let items = std::mem::take(&mut got.statuses);
            // The route's `x-total-count`, else the body's `total_count` when it is larger
            // than the page it came with and that page holds no more than a full page asked
            // for. Gitea fills it with the length of the page it sends
            // (`services/convert/status.go`, `ToCombinedStatus`: `TotalCount: len(statuses)`),
            // which cannot end a walk, and a page past the limit (a server ignoring it) proves
            // nothing; read on to the empty page.
            let on_page = i64::try_from(items.len()).unwrap_or(i64::MAX);
            let honoured = on_page <= i64::from(support::PAGE_SIZE);
            let body_total = Some(got.total_count).filter(|&n| honoured && n > on_page);
            first.get_or_insert(got);
            let total = info
                .total_count
                .and_then(|n| i64::try_from(n).ok())
                .or(body_total)
                .unwrap_or(i64::MAX);
            Ok((items, total))
        },
        |items| {
            let before = statuses.len();
            for item in items {
                if !statuses.iter().any(|s| s.id == item.id) {
                    statuses.push(item);
                }
            }
            if statuses.len() == before {
                return ControlFlow::Break(());
            }
            pages += 1;
            // A short page is not the last, even after a full one (a route may filter a page
            // after cutting it): an empty page, or the route's total, ends the walk.
            ControlFlow::Continue(())
        },
    )
    .await;
    let none = || CombinedStatus { sha: sha.to_string(), ..CombinedStatus::default() };
    match walked {
        Ok(_) => Ok(match first {
            Some(mut status) => {
                if status.sha.is_empty() {
                    // A commit with no CI is answered with a zero-valued document.
                    status.sha = sha.to_string();
                }
                status.statuses = statuses;
                if pages > 1 {
                    if let Some(state) = combined_state(&status) {
                        status.state = state;
                    }
                    status.total_count = i64::try_from(status.statuses.len()).unwrap_or(i64::MAX);
                }
                status
            }
            None => none(),
        }),
        // Only an unknown commit: a 404 on a later page must not throw away what was read. A
        // bare 404 under `/repos/{owner}/{repo}` is classified as a missing repository
        // (unprobed); `answered_not_found` reads either shape as "no such commit here".
        Err(e) if (e.is_not_found() || e.answered_not_found()) && first.is_none() => Ok(none()),
        Err(e) => Err(e),
    }
}

/// The combined state of statuses read over several pages, by the precedence Gitea combines one
/// page's with, so the answer does not depend on how many pages the statuses took: `error`, then
/// `failure`, `warning`, `pending` (Gitea's empty "queued" state too, as [`tally`] reads it),
/// `success`, `skipped`. `None` with no statuses.
fn combined_state(status: &CombinedStatus) -> Option<CommitStatusState> {
    let strongest = status.statuses.iter().map(|c| &c.status).min_by_key(|s| precedence(s))?;
    Some(match strongest {
        // Queued is pending, and says so.
        CommitStatusState::Unknown(s) if s.is_empty() => CommitStatusState::Pending,
        other => other.clone(),
    })
}

/// How strongly one state colours the combined one, strongest first. A state this build does
/// not know ranks last.
fn precedence(state: &CommitStatusState) -> u8 {
    match state {
        CommitStatusState::Error => 0,
        CommitStatusState::Failure => 1,
        CommitStatusState::Warning => 2,
        CommitStatusState::Pending => 3,
        CommitStatusState::Unknown(s) if s.is_empty() => 3,
        CommitStatusState::Success => 4,
        CommitStatusState::Skipped => 5,
        // The enum is open and non-exhaustive: any other state ranks last.
        _ => 6,
    }
}

/// Where a set of checks lives and what it was asked about: everything [`show`], [`report`] and
/// [`finish`] need besides the status itself.
#[derive(Debug, Clone)]
pub struct Checked<'a> {
    /// The instance the command talks to: a run on any other is not one `gea ci` can follow,
    /// and the hint and the advice name it with `--host`.
    pub host: &'a HostKey,
    /// The repository the commit lives in.
    pub slug: &'a RepoSlug,
    /// The commit whose checks these are.
    pub sha: &'a CommitSha,
    /// What the user asked about; the error's headline and advice name it.
    pub subject: CheckSubject,
}

impl Checked<'_> {
    /// The repository on its instance, as the hint and the advice name it: `--host <saved name>
    /// -R owner/name`, always, so either reaches these checks from wherever it is pasted.
    fn repo(&self) -> RepoRef {
        RepoRef { host: Some(self.host.to_string()), slug: self.slug.clone() }
    }
}

/// The whole read-print-exit path of a checks leaf: fetch the combined status of `at.sha`, print
/// it (the document under `--json`, the table, summary and hint otherwise), and turn the
/// [`Verdict`] into the exit-code contract the module docs describe.
pub async fn show(rt: &Runtime, emit: &mut Emit, api: &Api, at: Checked<'_>) -> Result<()> {
    let status = combined(api, at.slug, at.sha).await?;
    present(rt, emit, &status, at)
}

/// The print-and-exit half of [`show`], for a status already read (and perhaps narrowed by
/// [`Required`] or waited on by [`watch`]).
pub fn present(
    rt: &Runtime,
    emit: &mut Emit,
    status: &CombinedStatus,
    at: Checked<'_>,
) -> Result<()> {
    if emit.machine() {
        emit.json(status)?;
    } else {
        let (out, err) = report(status, emit.term(), &at);
        emit.text(&out)?;
        if !err.is_empty() {
            let mut stderr = std::io::stderr().lock();
            stderr.write_all(err.as_bytes())?;
            stderr.flush()?;
        }
        if status.statuses.is_empty() {
            support::empty_note(rt.term(), "checks");
        }
    }
    let repo = at.repo();
    finish(verdict(status), &repo, at.subject, status)
}

/// What a checks leaf prints for a human, as `(stdout, stderr)`: the table, the summary line and
/// the `next:` hint.
///
/// The summary and the hint are human output only: under `--json` the command emits the combined
/// status alone, so a script parsing it sees exactly the document it always did.
///
/// Where the summary and hint go depends on the layout, the same switch that makes the table TSV:
/// on a terminal they follow the table on stdout; piped, stdout stays pure TSV (`gea pr checks |
/// cut -f2` keeps working, as it does with `gh`) and they go to stderr instead, which an agent
/// capturing both streams still reads.
pub fn report(status: &CombinedStatus, term: &Term, at: &Checked<'_>) -> (String, String) {
    let mut out = table(status, term);
    let footer = footer(status, at);
    if term.tty {
        out.push_str(&footer);
        (out, String::new())
    } else {
        // No blank separator line on stderr: there is no table above it to set the summary off from.
        (out, footer.trim_start_matches('\n').to_owned())
    }
}

/// Turn a verdict into the command's result.
///
/// Pending is an `Err(ChecksPending)`, which exits 8 through [`ErrorKind::exit_code`] like every
/// other status in the tool, and carries the names of the checks still running so the message
/// can say what is being waited on.
///
/// Failed is an `Err(ChecksFailed)`, which exits 1 the same way, and carries the checks that
/// failed with their own `target_url`s — the only remedy a status check can offer, since anything
/// holding a token can post one and there is no run id to point at.
///
/// Neither arm prints anything itself. The table rendered directly above already names every
/// check; the error's job is that the exit code comes from the one table in
/// [`ErrorKind::exit_code`], where a unit test can read it without spawning a process.
pub fn finish(
    verdict: Verdict,
    repo: &RepoRef,
    subject: CheckSubject,
    status: &CombinedStatus,
) -> Result<()> {
    match verdict {
        // Nothing to wait for and nothing broken.
        Verdict::None | Verdict::Passed => Ok(()),
        Verdict::Pending => Err(Error::new(ErrorKind::ChecksPending {
            repo: Some(repo.clone()),
            subject,
            pending: pending_names(status),
        })),
        Verdict::Failed => Err(Error::new(ErrorKind::ChecksFailed {
            repo: Some(repo.clone()),
            subject,
            failed: failed_checks(status),
        })),
    }
}

/// The checks that failed, with their own URLs — what `ChecksFailed` prints.
fn failed_checks(status: &CombinedStatus) -> Vec<FailedCheck> {
    status
        .statuses
        .iter()
        .filter(|c| tally(c) == Tally::Failed)
        .map(|c| FailedCheck::new(defang_line(&display_name(c)), Some(defang_line(&c.target_url))))
        .collect()
}

/// The checks still running, by name — what `ChecksPending` prints under `still running`.
fn pending_names(status: &CombinedStatus) -> Vec<String> {
    status
        .statuses
        .iter()
        .filter(|c| tally(c) == Tally::Pending)
        .map(|c| defang_line(&display_name(c)))
        .collect()
}

/// The checks as a table: `CHECK STATE AGE DETAILS`, one row per check, or nothing at all when
/// no check reported (an empty table reads as a truncated one).
pub fn table(status: &CombinedStatus, term: &Term) -> String {
    if status.statuses.is_empty() {
        return String::new();
    }
    let mut t = Table::new(term);
    t.headers(["CHECK", "STATE", "AGE", "DETAILS"]);
    for check in &status.statuses {
        // Anything holding a token can post a status, so its name and URL are defanged; the
        // state cell is coloured on purpose and is a word this module chose.
        t.row([
            Cell::name(display_name(check)),
            support::render::state_cell(term, state_word(check)),
            Cell::name(support::render::ago(check.updated_at.as_ref(), Blank::Empty)),
            Cell::name(check.target_url.clone()),
        ]);
    }
    t.render_to_string()
}

/// Whether a check is a Gitea Actions run of `slug` on `host` — the only kind `gea ci` can
/// follow.
///
/// Parsed with the same function `RunRef` uses, so the checks view and `ci` cannot disagree about
/// which URLs are runs. A run of a *different* repository (a fork's, or a reusable workflow
/// elsewhere) is not this commit's CI as `gea ci` sees it, and neither is a run of the same
/// `owner/name` on another instance, which `gea ci` would look up here as some other run.
fn is_own_actions_run(check: &CommitStatus, host: &HostKey, slug: &RepoSlug) -> bool {
    parse_run_url(&check.target_url)
        .and_then(|u| u.on(host).ok())
        .is_some_and(|u| u.slug.same_repo(slug))
}

/// What the base branch's protection requires before a merge, read from `GET /branches/{base}`.
///
/// Gitea matches each required context as a glob over the whole context name with no
/// separators (`modules/glob`, compiled without any), so `*` crosses `/`: `ci/*` requires
/// `ci/a/b` too. A protection with status checks on and no patterns requires every reported
/// check to pass, and at least one to report.
#[derive(Debug, Clone)]
pub struct Required {
    /// Each pattern as typed in the protection, with its matcher.
    patterns: Vec<(String, Glob)>,
    /// Status checks are on with no patterns: every reported check counts.
    all: bool,
    /// The patterns the glob syntax cannot read. Gitea skips them, so they never match; when
    /// no other pattern is left, nothing can satisfy the protection.
    ///
    /// Only then do they become pending rows: `MergeRequiredContextsCommitStatus`
    /// (`services/pull/commit_status.go`, Gitea 28.4) logs and drops a pattern `glob.Compile`
    /// refuses, and decides over the readable ones alone (`allRequiredContextsMatched` is over
    /// the compiled set), so an unreadable pattern beside readable ones does not hold the merge.
    /// With none readable, no status is required-and-matched, which it answers as pending.
    unreadable: Vec<String>,
}

/// The description of a row [`Required::apply`] adds for a pattern nothing matched yet.
const NOT_REPORTED: &str = "waiting for this check to report";

/// The description of a row [`Required::apply`] adds for a pattern Gitea cannot read.
const UNREADABLE: &str = "not a pattern Gitea can read, so no check ever matches it";

impl Required {
    /// `None` when the branch's protection does not require status checks. A pattern the glob
    /// syntax cannot read is skipped, as Gitea skips it.
    pub fn from_branch(branch: &Branch) -> Option<Self> {
        if !branch.enable_status_check {
            return None;
        }
        let mut patterns = Vec::new();
        let mut unreadable = Vec::new();
        for raw in &branch.status_check_contexts {
            match Glob::new(raw) {
                Ok(glob) => patterns.push((raw.clone(), glob)),
                Err(_) => unreadable.push(raw.clone()),
            }
        }
        let all = branch.status_check_contexts.is_empty();
        Some(Self { patterns, all, unreadable })
    }

    /// The checks the protection requires: those a pattern matches, plus one pending row per
    /// pattern nothing has reported for yet (named after the pattern). With no patterns, every
    /// check; and when there is none at all, one pending row, because the server will not merge
    /// on no checks. `state` and `total_count` are recomputed for what is left.
    pub fn apply(&self, mut status: CombinedStatus) -> CombinedStatus {
        if self.all {
            if status.statuses.is_empty() {
                status.statuses.push(not_reported("*"));
            }
        } else {
            let matched = |c: &CommitStatus| {
                self.patterns.iter().any(|(_, g)| g.matches(&c.context, Dialect::CONTEXT))
            };
            status.statuses.retain(|c| matched(c));
            let missing: Vec<CommitStatus> = self
                .patterns
                .iter()
                .filter(|(_, g)| {
                    !status.statuses.iter().any(|c| g.matches(&c.context, Dialect::CONTEXT))
                })
                .map(|(raw, _)| not_reported(raw))
                .collect();
            status.statuses.extend(missing);
            if self.patterns.is_empty() {
                // Every pattern is unreadable: Gitea matches nothing and will not merge, so each
                // stays pending rather than the empty status reading as "no checks, go ahead".
                status.statuses.extend(self.unreadable.iter().map(|raw| CommitStatus {
                    description: UNREADABLE.to_owned(),
                    ..not_reported(raw)
                }));
            }
        }
        status.total_count = i64::try_from(status.statuses.len()).unwrap_or(i64::MAX);
        status.state = match verdict(&status) {
            Verdict::Failed => CommitStatusState::Failure,
            Verdict::Pending => CommitStatusState::Pending,
            Verdict::Passed => CommitStatusState::Success,
            Verdict::None => status.state,
        };
        status
    }
}

/// A pending row for a required pattern nothing has reported for.
fn not_reported(pattern: &str) -> CommitStatus {
    CommitStatus {
        context: pattern.to_owned(),
        status: CommitStatusState::Pending,
        description: NOT_REPORTED.to_owned(),
        ..CommitStatus::default()
    }
}

/// One read of the checks [`watch`] waits on: the head commit it was read for, and its status
/// (already narrowed, when the caller narrows).
#[derive(Debug, Clone)]
pub struct Observed {
    /// The commit the status belongs to. It moves when someone pushes to the pull request.
    pub sha: CommitSha,
    /// That commit's checks.
    pub status: CombinedStatus,
}

/// How a [`watch`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// Something failed, or at least one check reported and every check passed.
    Settled,
    /// The deadline came first, after waiting this long.
    TimedOut(Duration),
}

/// Read the checks with `observe` until they settle — the first failure, or every check passed
/// with at least one reported — or until `ticker`'s deadline; answer the last read and which.
///
/// An empty status keeps waiting: right after a push no CI has registered yet, and "nothing
/// reported" is not "passed". A moved head is followed (and said once). Each check whose state
/// changes between polls is said once through `say` (`ci/build: pending → success`). The first
/// read must succeed; later reads ride out a short outage ([`Outage`]).
pub async fn watch(
    mut ticker: Ticker,
    mut observe: impl AsyncFnMut() -> Result<Observed>,
    mut say: impl FnMut(&str),
) -> Result<(Observed, Ended)> {
    let mut outage = Outage::default();
    let mut last = observe().await?;
    let mut seen = observations(&last.status);
    loop {
        if settled(&last.status) {
            return Ok((last, Ended::Settled));
        }
        if ticker.next().await == Tick::TimedOut {
            return Ok((last, Ended::TimedOut(ticker.waited())));
        }
        let Some(now) = outage.record(observe().await)? else { continue };
        let observed = observations(&now.status);
        let before = if now.sha == last.sha {
            seen.as_slice()
        } else {
            say(&format!("the head moved to {}; following it", now.sha.short()));
            &[]
        };
        for line in changes(before, &observed) {
            say(&line);
        }
        seen = observed;
        last = now;
    }
}

/// Whether a watch can stop: a failure, or a reported, all-passed set.
pub fn settled(status: &CombinedStatus) -> bool {
    matches!(verdict(status), Verdict::Failed | Verdict::Passed)
}

/// Each check as of one poll, keyed by its context. The name and outcome are printed as progress
/// lines, so they are defanged as the table's cells are: anything holding a token can post a
/// status.
fn observations(status: &CombinedStatus) -> Vec<Observation<String>> {
    status
        .statuses
        .iter()
        .map(|c| Observation {
            key: c.context.clone(),
            name: defang_line(&display_name(c)),
            outcome: defang_line(&state_word(c)),
        })
        .collect()
}

/// What the human view prints after the table: the summary line and, when `gea ci` can help,
/// one `next:` line pointing it at the subject's [`CheckSubject::ci_target`].
///
/// On a terminal this follows the table on stdout; piped, [`report`] sends it to stderr so
/// stdout stays pure TSV. Printed before [`finish`] turns the verdict into an error, so a pending
/// or failed run still shows it. Empty when there are no checks, which keeps that path's output
/// as it was.
///
/// The hint is only for checks posted by this repository's Actions. A failure from external CI
/// has nothing `gea ci logs` could print, and pointing at it would send someone to an empty page.
fn footer(status: &CombinedStatus, at: &Checked<'_>) -> String {
    if status.statuses.is_empty() {
        return String::new();
    }
    let (mut passed, mut failed, mut pending, mut skipped) = (0, 0, 0, 0);
    let (mut actions_failed, mut actions_pending) = (false, false);
    for check in &status.statuses {
        let t = tally(check);
        match t {
            Tally::Passed => passed += 1,
            Tally::Failed => failed += 1,
            Tally::Pending => pending += 1,
            Tally::Skipped => skipped += 1,
        }
        let own = is_own_actions_run(check, at.host, at.slug);
        actions_failed |= own && t == Tally::Failed;
        actions_pending |= own && t == Tally::Pending;
    }
    let mut out =
        format!("\n{passed} passed, {failed} failed, {pending} pending, {skipped} skipped\n");
    let verb = if actions_failed {
        "logs"
    } else if actions_pending {
        "watch"
    } else {
        return out;
    };
    // `--host`, as saved, and `-R`, always, as the `ChecksFailed`/`ChecksPending` advice under
    // it names them: one rule for both, and a command that reaches these checks from wherever
    // it is pasted.
    let next = gitea_core::error::render::ci_command(
        verb,
        Some(at.subject.ci_target()),
        Some(&at.host.to_string()),
        Some(at.slug),
    );
    // raw on purpose: a printed command, which `ci_command` defangs
    out.push_str(&format!("next: {next}\n"));
    out
}

/// The check's name, which is `context` — `description` is prose about the run.
fn display_name(check: &CommitStatus) -> String {
    if check.context.trim().is_empty() { check.description.clone() } else { check.context.clone() }
}

/// The state as a word `render::state_cell` colours.
fn state_word(check: &CommitStatus) -> String {
    match tally(check) {
        // An empty status is Gitea's "queued but not started", and printing nothing there makes
        // the row look truncated.
        Tally::Pending => CommitStatusState::Pending.to_string(),
        Tally::Passed | Tally::Failed | Tally::Skipped => check.status.to_string(),
    }
}

/// The checks in a few words, for a summary view: `all 5 passed`, `2 of 5 still running`,
/// `1 of 5 failed`, `none configured`.
pub fn summary(status: &CombinedStatus) -> String {
    let total = status.statuses.len();
    let failed = status.statuses.iter().filter(|c| tally(c) == Tally::Failed).count();
    let pending = status.statuses.iter().filter(|c| tally(c) == Tally::Pending).count();
    match verdict(status) {
        Verdict::None => "none configured".to_owned(),
        Verdict::Passed => format!("all {total} passed"),
        Verdict::Pending => format!("{pending} of {total} still running"),
        Verdict::Failed => format!("{failed} of {total} failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";

    fn check(context: &str, state: &str) -> CommitStatus {
        CommitStatus {
            context: context.to_owned(),
            status: CommitStatusState::from(state),
            target_url: format!("https://ci.example.org/{context}"),
            ..CommitStatus::default()
        }
    }

    fn status(checks: Vec<CommitStatus>) -> CombinedStatus {
        CombinedStatus {
            sha: "deadbeef".to_owned(),
            total_count: checks.len() as i64,
            statuses: checks,
            ..CombinedStatus::default()
        }
    }

    fn pr42() -> CheckSubject {
        CheckSubject::PullRequest { index: "42".into() }
    }

    fn sha() -> CommitSha {
        SHA.parse().expect("a full id")
    }

    fn on_main() -> CheckSubject {
        CheckSubject::Commit { rev: "main".into(), sha: sha() }
    }

    /// `them/proj` on [`host`], as `finish` is handed it.
    fn repo() -> RepoRef {
        RepoRef { host: Some(host().to_string()), slug: RepoSlug::new("them", "proj") }
    }

    /// Bug this prevents: a commit with more statuses than one page exiting 0 because the
    /// failed check was on page 2. Every page is read before the verdict.
    #[tokio::test]
    async fn every_page_of_statuses_is_read() {
        use crate::cmd::support::testing as t;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let id = sha.to_string();
        let fake = std::sync::Arc::new(t::on_fn(t::transport(), "GET", &path, move |c| {
            let page = c.query_param("page").and_then(|p| p.parse::<u32>().ok()).unwrap_or(1);
            // Gitea's body counts the page it came with, not the collection; a page past the end
            // is empty.
            let body = match page {
                1 => r#"[{"id":1,"context":"build","status":"success"}]"#,
                2 => r#"[{"id":2,"context":"lint","status":"failure"}]"#,
                _ => "[]",
            };
            let count = u32::from(page <= 2);
            gitea_core::http::transport::Canned::json(
                200,
                format!(
                    r#"{{"sha":"{id}","state":"success","total_count":{count},"statuses":{body}}}"#
                ),
            )
        }));
        let api = t::api_at(t::EXAMPLE, fake.clone());
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.statuses.len(), 2, "{got:?}");
        assert_eq!(verdict(&got), Verdict::Failed);
        assert_eq!((got.state, got.total_count), (CommitStatusState::Failure, 2), "--json agrees");
        assert_eq!(t::calls(&fake, "GET", &path).len(), 3, "until an empty page");
    }

    /// A page of `n` statuses with ids from `from`, as the status route's body for `sha`.
    fn statuses_page(sha: &str, from: usize, n: usize) -> String {
        let items: Vec<String> = (from..from + n)
            .map(|i| format!(r#"{{"id":{i},"context":"c{i}","status":"success"}}"#))
            .collect();
        format!(r#"{{"sha":"{sha}","state":"success","statuses":[{}]}}"#, items.join(","))
    }

    /// Bug this prevents: with no `x-total-count`, a walk reading an empty page after the body's
    /// own `total_count` said every status was read. A body total larger than its page is the
    /// collection's, and ends the walk once reached; one that only counts its page (Gitea's
    /// older form) cannot, and the walk reads on to the empty page.
    #[tokio::test]
    async fn the_body_total_ends_the_walk_when_it_is_the_collections() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let id = sha.to_string();
        let full = usize::try_from(support::PAGE_SIZE).expect("a page size");
        let total = full + 3;
        let fake = std::sync::Arc::new(t::on_fn(t::transport(), "GET", &path, move |c| {
            let page = c.query_param("page").and_then(|p| p.parse::<usize>().ok()).unwrap_or(1);
            let body = match page {
                1 => statuses_page(&id, 1, full),
                2 => statuses_page(&id, full + 1, 3),
                _ => statuses_page(&id, 0, 0),
            };
            let body = body.replacen('{', &format!(r#"{{"total_count":{total},"#), 1);
            Canned::json(200, body)
        }));
        let api = t::api_at(t::EXAMPLE, fake.clone());
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.statuses.len(), total);
        assert_eq!(t::calls(&fake, "GET", &path).len(), 2, "no empty page needed");
    }

    /// Bug this prevents: the body's `total_count` taken as the collection's when it only
    /// counts its page, as Gitea's does (`services/convert/status.go`, `ToCombinedStatus`:
    /// `TotalCount: len(statuses)`), or when the page itself is larger than the limit asked
    /// for (a server ignoring it). A body total is the collection's only when it is larger than
    /// its page and the page holds no more than a full page asked for.
    #[tokio::test]
    async fn a_body_total_is_trusted_only_beyond_a_page_that_honours_the_limit() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let full = usize::try_from(support::PAGE_SIZE).expect("a page size");
        let walk = |pages: Vec<(usize, usize, usize)>| {
            let id = sha.to_string();
            let path = path.clone();
            let fake = std::sync::Arc::new(t::on_fn(t::transport(), "GET", &path, move |c| {
                let page = c.query_param("page").and_then(|p| p.parse::<usize>().ok()).unwrap_or(1);
                let (from, n, total) = pages.get(page - 1).copied().unwrap_or((0, 0, 0));
                let body = statuses_page(&id, from, n);
                Canned::json(200, body.replacen('{', &format!(r#"{{"total_count":{total},"#), 1))
            }));
            (fake.clone(), t::api_at(t::EXAMPLE, fake))
        };
        // Gitea's form: each body counts its own page, so the walk reads on to the empty page.
        let (fake, api) = walk(vec![(1, 5, 5), (6, 5, 5), (11, 3, 3)]);
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.statuses.len(), 13);
        assert_eq!(t::calls(&fake, "GET", &path).len(), 4);
        // A page past the limit (the server ignored it): its body total proves nothing.
        let (fake, api) = walk(vec![(1, full + 5, full + 4)]);
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.statuses.len(), full + 5);
        assert_eq!(t::calls(&fake, "GET", &path).len(), 2, "on to the empty page");
        // A collection's total, beyond pages that honour the limit: it ends the walk.
        let (fake, api) = walk(vec![(1, 5, 8), (6, 3, 8)]);
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.statuses.len(), 8);
        assert_eq!(t::calls(&fake, "GET", &path).len(), 2);
    }

    /// Bug this prevents: every commit costing two requests, the second only to find an empty
    /// page. The route's `x-total-count` says when every status was read.
    #[tokio::test]
    async fn the_total_ends_the_walk_without_an_empty_page() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let body = statuses_page(sha.as_str(), 1, 2);
        let fake = std::sync::Arc::new(t::on(
            t::transport(),
            "GET",
            &path,
            Canned::json(200, body).with_header("x-total-count", "2"),
        ));
        let api = t::api_at(t::EXAMPLE, fake.clone());
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.statuses.len(), 2);
        assert_eq!(t::calls(&fake, "GET", &path).len(), 1);
    }

    /// Bug this prevents: a short page after a full one taken as the last, as the shared
    /// paginator no longer does: a route that filters a page after cutting it returns a short
    /// page that is not the last. Without a total, the empty page after it ends the walk, and a
    /// status on a later page is read.
    #[tokio::test]
    async fn a_short_page_after_a_full_one_does_not_end_the_walk() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let id = sha.to_string();
        let full = usize::try_from(support::PAGE_SIZE).expect("a page size");
        let fake = std::sync::Arc::new(t::on_fn(t::transport(), "GET", &path, move |c| {
            let page = c.query_param("page").and_then(|p| p.parse::<usize>().ok()).unwrap_or(1);
            let body = match page {
                1 => statuses_page(&id, 1, full),
                2 => statuses_page(&id, full + 1, 3),
                3 => statuses_page(&id, full + 4, 2),
                _ => statuses_page(&id, 0, 0),
            };
            Canned::json(200, body)
        }));
        let api = t::api_at(t::EXAMPLE, fake.clone());
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.statuses.len(), full + 5);
        assert_eq!(t::calls(&fake, "GET", &path).len(), 4, "on to the empty page");
    }

    /// Bug this prevents: a 404 on page 2 read as "this commit has no checks", throwing away the
    /// failure page 1 held and exiting 0.
    #[tokio::test]
    async fn a_404_after_the_first_page_is_an_error_not_no_checks() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let id = sha.to_string();
        let fake = std::sync::Arc::new(t::on_fn(t::transport(), "GET", &path, move |c| {
            match c.query_param("page") {
                Some("1") | None => Canned::json(
                    200,
                    format!(
                        r#"{{"sha":"{id}","statuses":[{{"id":1,"context":"ci","status":"failure"}}]}}"#
                    ),
                ),
                Some(_) => Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            }
        }));
        let api = t::api_at(t::EXAMPLE, fake);
        assert!(combined(&api, &RepoSlug::new("them", "proj"), &sha).await.is_err());
    }

    /// Several pages combine by Gitea's precedence, with the empty "queued" state as pending, so
    /// `--json state` agrees with the exit code and with what one page would have said.
    #[test]
    fn several_pages_combine_by_gitea_precedence() {
        let state = |checks: Vec<CommitStatus>| combined_state(&status(checks));
        assert_eq!(
            state(vec![check("a", "success"), check("b", "")]),
            Some(CommitStatusState::Pending)
        );
        assert_eq!(
            state(vec![check("a", "warning"), check("b", "success")]),
            Some(CommitStatusState::Warning)
        );
        assert_eq!(
            state(vec![check("a", "skipped"), check("b", "skipped")]),
            Some(CommitStatusState::Skipped)
        );
        assert_eq!(
            state(vec![check("a", "failure"), check("b", "error")]),
            Some(CommitStatusState::Error)
        );
        assert_eq!(state(Vec::new()), None);
    }

    /// A commit with no CI, which Gitea answers with a zero-valued document, still names its
    /// commit, and costs one request: an empty page ends the walk.
    #[tokio::test]
    async fn an_empty_answer_keeps_the_sha_and_ends_the_walk() {
        use crate::cmd::support::testing as t;
        use gitea_core::http::transport::Canned;
        let sha = sha();
        let path = format!("/api/v1/repos/them/proj/commits/{sha}/status");
        let settings = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = std::sync::Arc::new(t::on(
            settings,
            "GET",
            &path,
            Canned::json(200, r#"{"sha":"","state":"","total_count":0,"statuses":[]}"#),
        ));
        let api = t::api_at(t::EXAMPLE, fake.clone());
        let got = combined(&api, &RepoSlug::new("them", "proj"), &sha).await.expect("a status");
        assert_eq!(got.sha, sha.to_string());
        assert_eq!(verdict(&got), Verdict::None);
        assert_eq!(t::calls(&fake, "GET", &path).len(), 1);
    }

    /// **The exit-code test.** `gh pr checks` exits 8 while checks are running, and every wrapper
    /// script written against `gh` branches on it. This asserts the whole path end to end —
    /// verdict, error variant, and the code `crate::exit` would produce from it — because the
    /// value scripts depend on is the *process status*, not the enum.
    #[test]
    fn pending_checks_map_to_exit_eight() {
        let pending = status(vec![check("build", "pending"), check("test", "success")]);
        assert_eq!(verdict(&pending), Verdict::Pending);

        let err = finish(Verdict::Pending, &repo(), pr42(), &pending)
            .expect_err("pending checks are not a success");
        assert_eq!(err.exit_code(), 8, "gh's code for `still running`");
        assert_eq!(EXIT_PENDING, 8, "and the constant this module documents agrees");

        let ErrorKind::ChecksPending { repo: named, subject, pending } = err.kind() else {
            panic!("pending checks must not be reported as a rate limit: {:?}", err.kind())
        };
        assert_eq!(named.as_ref(), Some(&repo()));
        assert_eq!(subject, &pr42());
        // Only the ones actually still running: naming a check that already passed would send
        // someone looking at the wrong job.
        assert_eq!(pending, &["build"]);

        // A failure outranks a pending sibling: waiting for a run that already failed is a loop
        // that will never go green.
        let mixed = status(vec![check("build", "pending"), check("test", "failure")]);
        assert_eq!(verdict(&mixed), Verdict::Failed);
    }

    /// The bug this exists to prevent, now that a variant exists: a failed check leaving through
    /// `std::process::exit`, where the exit code is a second source of truth for
    /// `ErrorKind::exit_code`'s table and no unit test can see it at all. The names and URLs the
    /// error carries are the ones the table printed, so the two cannot disagree.
    #[test]
    fn failed_checks_map_to_exit_one() {
        assert_eq!(verdict(&status(vec![check("build", "success")])), Verdict::Passed);
        let red = status(vec![check("build", "success"), check("test", "error")]);
        assert_eq!(verdict(&red), Verdict::Failed);

        let err = finish(Verdict::Failed, &repo(), pr42(), &red)
            .expect_err("a failed check is not a success");
        assert_eq!(err.exit_code(), EXIT_FAILED, "gh exits 1 for a failed check");
        let ErrorKind::ChecksFailed { repo: named, subject, failed } = &*err.kind else {
            panic!("a failed check must be ChecksFailed, not {:?}", err.kind())
        };
        assert_eq!(named.as_ref(), Some(&repo()));
        assert_eq!(subject, &pr42());
        // Only the ones that actually failed: naming a check that passed sends someone to the
        // wrong job, exactly as it would for `ChecksPending`.
        assert_eq!(failed.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["test"]);
    }

    /// Bug this prevents: `gea commit status main` pending, and the advice telling the reader to
    /// run `gea pr checks main` (a branch's pull request, maybe none) or to enable an automatic
    /// merge of a pull request that does not exist.
    #[test]
    fn commit_subject_advises_commit_status_not_pr_checks() {
        let pending = status(vec![check("build", "pending")]);
        let err = finish(Verdict::Pending, &repo(), on_main(), &pending).expect_err("pending");
        assert_eq!(err.exit_code(), EXIT_PENDING);
        let text = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(text.contains("checks are pending on commit main"), "{text}");
        assert!(
            text.contains("gea commit status main --host gitea.example.org -R them/proj"),
            "{text}"
        );
        assert!(!text.contains("--auto") && !text.contains("gea pr"), "{text}");
    }

    /// Bug this prevents — the one there is an open upstream complaint about. A repository with no CI
    /// answers with an empty `statuses` list and an empty `state`, and reading `state` would produce
    /// either a decode error or a bogus "pending" that never resolves. It is exit 0: nothing failed.
    #[test]
    fn a_pull_request_with_no_ci_is_not_a_failure_and_not_pending() {
        let none = status(Vec::new());
        assert_eq!(verdict(&none), Verdict::None);
        let repo = repo();
        assert!(finish(Verdict::None, &repo, pr42(), &none).is_ok(), "no checks must exit 0");
        assert!(
            finish(Verdict::Passed, &repo, pr42(), &status(vec![check("build", "success")]))
                .is_ok(),
            "and neither is a green run"
        );
        assert_eq!(table(&none, &Term::tty(80)), "", "and print no empty table");
        assert_eq!(summary(&none), "none configured");
    }

    /// Bug this prevents: `gea pr checks && gea pr merge` passing the gate on a `warning`, and the
    /// merge then refused, because Gitea folds `warning` into `failure` when it decides whether
    /// the required checks passed (see [`tally`]).
    #[test]
    fn warning_counts_as_failed_because_gitea_blocks_the_merge_on_it() {
        let warned = status(vec![check("build", "success"), check("style", "warning")]);
        assert_eq!(verdict(&warned), Verdict::Failed);
        assert_eq!(summary(&warned), "1 of 2 failed");
        let err = finish(verdict(&warned), &repo(), pr42(), &warned)
            .expect_err("a warning blocks the merge");
        assert_eq!(err.exit_code(), EXIT_FAILED);
    }

    /// A `warning` outside any required context is failed as well, as Gitea's own combined state
    /// says (see [`tally`]): `--watch` stops on it rather than waiting for it to change.
    #[tokio::test(start_paused = true)]
    async fn watch_stops_at_a_warning_as_at_a_failure() {
        let ((last, ended), polls, _) = watched(
            vec![
                (1, vec![check("lint", "pending"), check("build", "pending")]),
                (1, vec![check("lint", "warning"), check("build", "pending")]),
                (1, vec![check("lint", "warning"), check("build", "success")]),
            ],
            "1h",
        )
        .await;
        assert_eq!((ended, polls), (Ended::Settled, 2));
        assert_eq!(verdict(&last.status), Verdict::Failed);
    }

    /// Every command that reads commit statuses says a `warning` counts as failed, as Gitea's
    /// combined state does; `gea ci`, which reads Actions runs, says where that applies.
    #[test]
    fn the_checks_help_says_a_warning_counts_as_failed() {
        use clap::CommandFactory;
        let root = crate::cli::Cli::command();
        for path in [["pr", "checks"], ["pr", "status"], ["commit", "status"], ["ci", "status"]] {
            let leaf = root
                .find_subcommand(path[0])
                .and_then(|c| c.find_subcommand(path[1]))
                .unwrap_or_else(|| panic!("{path:?}"));
            let help = leaf.get_long_about().map(ToString::to_string).unwrap_or_default();
            assert!(help.contains("`warning`") && help.contains("failed"), "{path:?}: {help}");
        }
    }

    /// A queued check arrives with an *empty* state rather than `pending`. Rendering that as a blank
    /// cell makes the row look truncated, and counting it as passed would be wrong.
    #[test]
    fn an_empty_state_is_treated_and_shown_as_pending() {
        let queued = status(vec![check("build", "")]);
        assert_eq!(verdict(&queued), Verdict::Pending);
        assert_eq!(state_word(&check("build", "")), "pending");
    }

    #[test]
    fn check_table_snapshots_for_a_terminal_and_a_pipe() {
        let s = status(vec![
            check("build", "success"),
            check("test", "failure"),
            check("lint", "pending"),
        ]);
        let mut report = String::from("== tty\n");
        report.push_str(&table(&s, &Term::tty(90)));
        report.push_str("== piped\n");
        report.push_str(&table(&s, &Term::piped()));
        insta::assert_snapshot!(report);
    }

    #[test]
    fn the_summary_line_counts_what_matters() {
        assert_eq!(
            summary(&status(vec![check("a", "success"), check("b", "success")])),
            "all 2 passed"
        );
        assert_eq!(
            summary(&status(vec![check("a", "success"), check("b", "pending")])),
            "1 of 2 still running"
        );
        assert_eq!(
            summary(&status(vec![check("a", "failure"), check("b", "success")])),
            "1 of 2 failed"
        );
    }

    /// The name column is `context`, not `description`: `description` is prose about the run
    /// ("Build finished in 4m") and makes a useless column header value.
    #[test]
    fn the_name_column_is_the_check_context() {
        let mut c = check("build / linux", "success");
        c.description = "finished in 4m".to_owned();
        assert_eq!(display_name(&c), "build / linux");
        // ...unless there is no context at all, in which case anything beats an empty cell.
        c.context = String::new();
        assert_eq!(display_name(&c), "finished in 4m");
    }

    /// A check posted by this repository's own Actions for a job of run `run` — with the
    /// path-only `target_url` Gitea 1.27 really posts (`/owner/name/actions/runs/<id>/jobs/<id>`).
    /// The fixture used to carry a full URL, which no Actions status has, and so hid that the
    /// parser required a scheme and recognised no real check.
    fn actions(context: &str, state: &str, run: i64) -> CommitStatus {
        CommitStatus {
            target_url: format!("/them/proj/actions/runs/{run}/jobs/{}", run * 10 + 1),
            ..check(context, state)
        }
    }

    /// The human view exactly as `pr checks 42` writes it to a terminal (no colour): stdout, and
    /// stderr, which must stay empty there.
    fn human(s: &CombinedStatus) -> String {
        let (out, err) = streams(s, &Term::tty(120));
        assert_eq!(err, "", "on a terminal the summary and hint belong on stdout");
        out
    }

    /// `(stdout, stderr)` of the human path under `term`, for pull request 42 of `them/proj`.
    fn streams(s: &CombinedStatus, term: &Term) -> (String, String) {
        let slug = RepoSlug::new("them", "proj");
        let sha = sha();
        report(s, term, &Checked { host: &host(), slug: &slug, sha: &sha, subject: pr42() })
    }

    /// The instance the checks are on.
    fn host() -> HostKey {
        HostKey::parse("gitea.example.org").expect("a host")
    }

    /// Bug this prevents: `gea pr checks | cut -f2` choking on a summary line that is not TSV.
    /// Piped, stdout is exactly the table it was before the summary existed, and the summary and
    /// hint move to stderr, where an agent capturing both streams still finds them.
    #[test]
    fn piped_stdout_stays_pure_tsv_and_the_footer_goes_to_stderr() {
        let s = status(vec![
            actions("ci / build", "success", 6441),
            actions("ci / test", "failure", 6442),
            check("lint", "pending"),
        ]);
        let (out, err) = streams(&s, &Term::piped());
        assert_eq!(
            out,
            table(&s, &Term::piped()),
            "stdout must be the pre-change TSV, byte for byte"
        );
        assert!(
            out.lines().all(|l| l.split('\t').count() == 4),
            "every stdout line is a row: {out:?}"
        );
        insta::assert_snapshot!(format!("== stdout\n{out}== stderr\n{err}"));
    }

    /// Piped with nothing to hint at: the summary alone, still on stderr.
    #[test]
    fn piped_all_green_puts_only_the_summary_on_stderr() {
        let s = status(vec![check("lint", "success")]);
        let (out, err) = streams(&s, &Term::piped());
        assert_eq!(out, table(&s, &Term::piped()));
        assert_eq!(err, "1 passed, 0 failed, 0 pending, 0 skipped\n");
    }

    /// A failed Actions job is something `gea ci logs` can print, so the output says so — on
    /// stdout, after the table, where an agent reading the result will see it.
    #[test]
    fn a_failed_actions_check_points_at_ci_logs() {
        let s = status(vec![
            actions("ci / build", "success", 6441),
            actions("ci / test", "failure", 6442),
            check("external", "pending"),
            check("docs", "skipped"),
        ]);
        insta::assert_snapshot!(human(&s));
    }

    #[test]
    fn a_pending_actions_check_points_at_ci_watch() {
        let s = status(vec![
            actions("ci / build", "success", 6441),
            actions("ci / test", "pending", 6442),
            actions("ci / queued", "", 6443),
        ]);
        insta::assert_snapshot!(human(&s));
    }

    /// Bug this prevents: `next: gea ci logs main` for a commit asked about as `main`, which
    /// `gea ci` reads as the branch's open pull request — a different commit. A commit's hint
    /// names the commit.
    #[test]
    fn a_commit_hint_names_the_commit_not_the_branch() {
        let s = status(vec![actions("ci / test", "failure", 6442)]);
        let slug = RepoSlug::new("them", "proj");
        let sha = sha();
        let at = Checked { host: &host(), slug: &slug, sha: &sha, subject: on_main() };
        let (out, _) = report(&s, &Term::tty(120), &at);
        assert!(
            out.ends_with(&format!(
                "next: gea ci logs {SHA} --host gitea.example.org -R them/proj\n"
            )),
            "{out}"
        );
    }

    /// Bug this prevents: `next: gea ci logs 42` for a failure posted by external CI, which has
    /// no Actions run — `gea ci logs` would find nothing failed and the hint would be a dead end.
    /// The same goes for a run URL of some *other* repository.
    #[test]
    fn an_external_failure_gets_a_summary_but_no_hint() {
        let mut elsewhere = actions("fork / test", "failure", 7);
        elsewhere.target_url = "https://gitea.example.org/someone/fork/actions/runs/7".to_owned();
        let s = status(vec![check("jenkins", "failure"), elsewhere, check("lint", "success")]);
        let out = human(&s);
        assert!(!out.contains("next:"), "external CI has nothing for gea ci to show: {out}");
        insta::assert_snapshot!(out);
    }

    /// Bug this prevents: a failed run of `them/proj` on another instance read as a run of this
    /// pull request's `them/proj`, and a `next: gea ci logs` hint that would look its id up
    /// here, where it is some other run. A full URL on this instance is still this one's run.
    #[test]
    fn a_run_on_another_instance_is_not_this_pull_requests_ci() {
        for (url, own) in [
            ("https://other.example/them/proj/actions/runs/7", false),
            ("//other.example/them/proj/actions/runs/7", false),
            ("https://gitea.example.org:3000/them/proj/actions/runs/7", false),
            ("https://GITEA.example.org:443/them/proj/actions/runs/7", true),
            ("/them/proj/actions/runs/7", true),
        ] {
            let mut c = actions("ci / test", "failure", 7);
            c.target_url = url.to_owned();
            assert_eq!(
                is_own_actions_run(&c, &host(), &RepoSlug::new("them", "proj")),
                own,
                "{url}"
            );
            let out = human(&status(vec![c]));
            assert_eq!(out.contains("next: gea ci logs 42"), own, "{url}: {out}");
        }
    }

    #[test]
    fn an_all_green_run_gets_a_summary_and_no_hint() {
        let s = status(vec![
            actions("ci / build", "success", 6441),
            check("lint", "success"),
            check("style", "skipped"),
        ]);
        let out = human(&s);
        assert!(!out.contains("next:"));
        insta::assert_snapshot!(out);
    }

    /// A failure outranks a pending sibling, as it does in [`verdict`]: watching a run whose
    /// sibling already failed is a wait that ends red. The hint carries `-R` with the host, as
    /// saved, or it reaches whichever host the place it is pasted in does.
    #[test]
    fn logs_outranks_watch_and_the_hint_carries_the_repo() {
        let s = status(vec![actions("a", "pending", 1), actions("b", "error", 2)]);
        let out = human(&s);
        assert!(
            out.ends_with("next: gea ci logs 42 --host gitea.example.org -R them/proj\n"),
            "{out}"
        );
    }

    /// Bug this prevents: inside the checkout, `next: gea ci logs 42` above a failure whose
    /// advice says `gea ci logs 42 --host gitea.example.org -R them/proj` — two rules for one
    /// command, and the bare one reaches whichever repository the place it is pasted in names.
    /// The `next:` line always carries `--host` and `-R`, as the advice under it does.
    #[test]
    fn the_hint_and_the_failure_under_it_name_the_same_command() {
        let s = status(vec![actions("ci / test", "failure", 6442)]);
        let out = human(&s);
        let next = out.lines().find_map(|l| l.strip_prefix("next: ")).expect("a next: line");
        assert_eq!(next, "gea ci logs 42 --host gitea.example.org -R them/proj");
        let err = finish(verdict(&s), &repo(), pr42(), &s).unwrap_err();
        let advice =
            gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(advice.lines().any(|l| l.trim() == next), "{advice}");
    }

    /// `--json` is a contract with scripts: the summary line and the hint are human output, and
    /// the machine bytes are exactly the selected document.
    #[test]
    fn json_output_carries_no_summary_and_no_hint() {
        let s = status(vec![actions("ci / test", "failure", 6442), check("lint", "pending")]);
        let table = support::FieldTable::Model(gitea_client::fields::FIELDS_COMBINED_STATUS);
        let text = support::testing::as_json(table, "state,statuses", &s);
        let document: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(document["state"], serde_json::json!(s.state));
        assert!(!text.contains("passed,") && !text.contains("next:"), "{text}");
    }

    /// No checks keeps printing nothing on stdout: the "no checks" note is stderr's job.
    #[test]
    fn no_checks_prints_no_summary() {
        assert_eq!(human(&status(Vec::new())), "");
        assert_eq!(streams(&status(Vec::new()), &Term::piped()), (String::new(), String::new()));
    }

    fn branch(on: bool, contexts: &[&str]) -> Branch {
        Branch {
            name: "main".to_owned(),
            enable_status_check: on,
            status_check_contexts: contexts.iter().map(|c| (*c).to_owned()).collect(),
            ..Branch::default()
        }
    }

    fn contexts(status: &CombinedStatus) -> Vec<(String, String)> {
        status.statuses.iter().map(|c| (c.context.clone(), state_word(c))).collect()
    }

    /// Gitea's protection globs have no separator, so `ci/*` covers `ci/a/b`; a pattern nothing
    /// reported for is a pending row under its own name, and a check no pattern names is dropped.
    #[test]
    fn required_keeps_matching_contexts_and_adds_pending_for_unreported_patterns() {
        let required = Required::from_branch(&branch(true, &["ci/*", "lint"])).expect("on");
        let s = required.apply(status(vec![
            check("ci/a/b", "success"),
            check("ci/c", "success"),
            check("docs", "failure"),
        ]));
        assert_eq!(
            contexts(&s),
            [
                ("ci/a/b".to_owned(), "success".to_owned()),
                ("ci/c".to_owned(), "success".to_owned()),
                ("lint".to_owned(), "pending".to_owned()),
            ]
        );
        assert_eq!(s.statuses[2].description, NOT_REPORTED);
        assert_eq!(verdict(&s), Verdict::Pending, "an unreported required check is pending");
        assert_eq!(s.total_count, 3);
        assert_eq!(s.state, CommitStatusState::Pending);
    }

    /// E5: a branch whose protection requires no checks has nothing to narrow to.
    #[test]
    fn required_with_status_check_off_is_none() {
        assert!(Required::from_branch(&branch(false, &["ci/*"])).is_none());
    }

    /// Status checks on with no patterns: every check counts, and no check at all is pending,
    /// because the server will not merge on nothing.
    #[test]
    fn required_with_no_patterns_keeps_every_status() {
        let required = Required::from_branch(&branch(true, &[])).expect("on");
        let s = required.apply(status(vec![check("a", "success"), check("b", "failure")]));
        assert_eq!(s.statuses.len(), 2);
        assert_eq!(s.state, CommitStatusState::Failure);
        let none = required.apply(status(Vec::new()));
        assert_eq!(verdict(&none), Verdict::Pending);
    }

    /// Bug this prevents: a protection whose every pattern is unreadable read as "no checks"
    /// (exit 0) while Gitea matches nothing and refuses the merge. One unreadable pattern beside
    /// a readable one is skipped, as Gitea skips it.
    #[test]
    fn required_with_only_unreadable_patterns_stays_pending() {
        let required = Required::from_branch(&branch(true, &["ci/[build"])).expect("on");
        let s = required.apply(status(vec![check("ci/build", "success")]));
        assert_eq!(contexts(&s), [("ci/[build".to_owned(), "pending".to_owned())]);
        assert_eq!(s.statuses[0].description, UNREADABLE);
        assert_eq!(verdict(&s), Verdict::Pending);
        let mixed = Required::from_branch(&branch(true, &["ci/[build", "ci/*"])).expect("on");
        let s = mixed.apply(status(vec![check("ci/build", "success")]));
        assert_eq!(verdict(&s), Verdict::Passed);
    }

    fn sha_n(n: u8) -> CommitSha {
        format!("{n:x}").repeat(40).parse().expect("a full id")
    }

    fn ticker(interval: &str, timeout: &str) -> Ticker {
        Ticker::start(interval.parse().expect("interval"), timeout.parse().expect("timeout"))
            .expect("not a dry run")
    }

    /// Feed `watch` one canned observation per poll (the last one repeats), and count the polls.
    async fn watched(
        polls: Vec<(u8, Vec<CommitStatus>)>,
        timeout: &str,
    ) -> ((Observed, Ended), usize, Vec<String>) {
        let polls: Vec<Observed> =
            polls.into_iter().map(|(n, c)| Observed { sha: sha_n(n), status: status(c) }).collect();
        let mut count = 0usize;
        let mut said = Vec::new();
        let result = watch(
            ticker("1", timeout),
            async || {
                let i = count.min(polls.len() - 1);
                count += 1;
                Ok(polls[i].clone())
            },
            |line| said.push(line.to_owned()),
        )
        .await
        .expect("no error");
        (result, count, said)
    }

    #[tokio::test(start_paused = true)]
    async fn watch_stops_at_the_first_failure() {
        let ((last, ended), polls, said) = watched(
            vec![
                (1, vec![check("build", "pending"), check("test", "pending")]),
                (1, vec![check("build", "failure"), check("test", "pending")]),
                (1, vec![check("build", "failure"), check("test", "success")]),
            ],
            "1h",
        )
        .await;
        assert_eq!(ended, Ended::Settled);
        assert_eq!(polls, 2, "the failure ends the wait, before test finishes");
        assert_eq!(verdict(&last.status), Verdict::Failed);
        assert_eq!(said, ["build: pending → failure"]);
    }

    /// Anything holding a token can post a status, so the progress lines are defanged as the
    /// table is: an escape sequence in a context or a state must not reach the terminal.
    #[tokio::test(start_paused = true)]
    async fn watch_progress_lines_are_defanged() {
        let evil = "build\x1b]8;;https://evil.example\x07";
        let (_, _, said) = watched(
            vec![(1, vec![check(evil, "pending")]), (1, vec![check(evil, "failure")])],
            "1h",
        )
        .await;
        assert!(!said.is_empty());
        for line in &said {
            assert!(
                !line.contains('\x1b') && !line.contains('\x07'),
                "raw control bytes: {line:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn watch_follows_a_moved_head() {
        let ((last, ended), polls, said) = watched(
            vec![
                (1, vec![check("build", "pending")]),
                (2, vec![check("build", "pending")]),
                (2, vec![check("build", "success")]),
            ],
            "1h",
        )
        .await;
        assert_eq!((ended, polls), (Ended::Settled, 3));
        assert_eq!(last.sha, sha_n(2));
        assert_eq!(
            said,
            [
                format!("the head moved to {}; following it", sha_n(2).short()),
                "build: pending".to_owned(),
                "build: pending → success".to_owned(),
            ]
        );
    }

    /// Right after a push no CI has registered: no checks is not "passed".
    #[tokio::test(start_paused = true)]
    async fn watch_keeps_waiting_on_an_empty_status() {
        let ((_, ended), polls, _) =
            watched(vec![(1, vec![]), (1, vec![]), (1, vec![check("build", "success")])], "1h")
                .await;
        assert_eq!((ended, polls), (Ended::Settled, 3));
    }

    /// The deadline is time on tokio's clock, paused here: five one-second intervals and the
    /// sixth wait is cut short, with no real sleep.
    #[tokio::test(start_paused = true)]
    async fn watch_times_out_in_slept_intervals() {
        let ((last, ended), polls, _) =
            watched(vec![(1, vec![check("lint", "pending")])], "5").await;
        assert_eq!(ended, Ended::TimedOut(Duration::from_secs(5)));
        assert_eq!(polls, 5, "the first read, then one per interval before the deadline");
        assert_eq!(verdict(&last.status), Verdict::Pending);
    }
}
