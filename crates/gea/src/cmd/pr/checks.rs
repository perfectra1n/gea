//! `gea pr checks` and `gea pr status`.
//!
//! The checks themselves — reading them, the table, the summary and `next:` lines, and the exit
//! codes 0/1/8 — are [`crate::cmd::status_checks`], shared with `gea commit status`. This module
//! is the pull-request glue: which commit is the pull request's head, and the `pr status` view.

use crate::output::table::Cell;
use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::config::HostKey;
use gitea_core::error::{CheckSubject, Resource};
use gitea_core::types::{CommitSha, RepoSlug};
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::{CombinedStatus, PullRequest, StateType};

use super::common;
use crate::args::PrSelector;
use crate::cmd::status_checks::{self, Checked, Ended, Observed, Required};
use crate::cmd::support::poll::{Interval, Ticker, Timeout};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::table::Table;
use crate::runtime::Runtime;

/// `gea pr checks --help`. On the variant in `cmd::pr`: a doc comment there overrides a
/// `long_about` on this struct.
pub const LONG_ABOUT: &str = "\
Show CI checks for a pull request.

Exit codes: 0 for passed or no checks, 1 for failed checks, 8 for pending checks.
A `warning` counts as failed, as in Gitea's combined state, which folds it into `failure`;
Gitea will not merge on one.

--required keeps only the checks the base branch's protection requires, and shows a
required check that has not reported yet as pending. When the base branch requires no
checks, it says so and exits 0: nothing stands in the merge's way.

--watch polls until every check has finished, stopping at the first failure, and follows
the pull request's head when someone pushes. It exits 8 if --timeout comes first.
It waits while no check has reported, because CI registers a moment after a push, so
on a repository with no CI it waits until --timeout: run it without --watch there.
When the checks pass it names the head commit they passed on: merge that commit, and
nothing pushed after it, with `gea pr merge --match-head-commit SHA`. A pull request
closed without merging while checks are still to come ends the watch: the checks are
shown as they stand, and it exits 1 saying the pull request was closed, not that a check
failed. A merged one's checks are watched to their end.

  gea pr checks
  gea pr checks 42
  gea pr checks --json state,statuses
  sha=$(gea pr checks 42 --watch --required --json sha --jq .sha) &&
    gea pr merge 42 --match-head-commit \"$sha\"
  gea pr checks; case $? in 0) echo green;; 8) echo waiting;; *) echo red;; esac";

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Open the pull request's checks in a browser
    #[arg(short = 'w', long)]
    pub web: bool,

    /// Wait until every check has finished, stopping at the first failure
    #[arg(long, conflicts_with = "web")]
    pub watch: bool,

    /// Seconds between polls (or 30s, 1m)
    #[arg(short = 'i', long, value_name = "SECONDS", default_value = "5", requires = "watch")]
    pub interval: Interval,

    /// Give up after this long and exit 8 (seconds, or 10m, 1h); 0 waits forever
    #[arg(long, value_name = "SECONDS", default_value = "3600", requires = "watch")]
    pub timeout: Timeout,

    /// Only the checks the base branch's protection requires, including ones not reported yet
    #[arg(long, conflicts_with = "web")]
    pub required: bool,
}

/// `gea pr status --help`, on the variant in `cmd::pr` (see [`LONG_ABOUT`]).
pub const STATUS_LONG_ABOUT: &str = "\
Show a pull request's state, checks, and merge status.

Without an argument, uses the pull request for the current branch. Its checks read as
`gea pr checks` reads them: a `warning` counts as failed, as in Gitea's combined state.

  gea pr status
  gea pr status 42";

#[derive(Debug, ClapArgs)]
pub struct StatusArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;

    if args.web {
        return support::Interact::of(rt)
            .open(&support::WebUrl::from_server(&found.pr.html_url).segment("checks")?);
    }

    let Some(sha) = head_sha(&found.pr) else {
        return emit.empty(&format!(
            "#{} has no head commit, so there is nothing to check",
            found.pr.number
        ));
    };
    let subject = || CheckSubject::PullRequest { index: found.pr.number.to_string() };
    if !args.watch && !args.required {
        let at = Checked { host: rt.host(), slug: &found.slug, sha: &sha, subject: subject() };
        return status_checks::show(rt, emit, &api, at).await;
    }

    let required = if args.required {
        let Some(required) = required(&api, &found).await? else {
            return nothing_required(rt, emit, &found, &sha);
        };
        Some(required)
    } else {
        None
    };
    // Closed unmerged when first read, before the watch began: how its stop is worded.
    let already = closed_unmerged(&found.pr);
    // What a watch saw last before it stopped on a pull request closed unmerged, and it.
    let stopped: std::cell::RefCell<Option<(Observed, PullRequest)>> = Default::default();
    // The pull request as the last poll read it: whether a merge is still there to advise.
    let last_read: std::cell::RefCell<Option<PullRequest>> = Default::default();
    let observe = async || {
        let now = current(&api, &found).await?;
        *last_read.borrow_mut() = Some(now.clone());
        let sha = head_sha(&now).unwrap_or_else(|| sha.clone());
        let mut status =
            narrowed(required.as_ref(), status_checks::combined(&api, &found.slug, &sha).await?);
        // The commit these checks are on, whatever the server filled in: what `--json sha`
        // names for a merge pinned to it.
        status.sha = sha.to_string();
        // Closed unmerged with checks still to come: nothing will finish them for this pull
        // request, so a watch stops rather than wait for its timeout, keeping what it saw last
        // to show. Without `--watch` the checks are shown as they are.
        let observed = Observed { sha, status };
        // Merged, its head's checks still run (they belong to the commit): watched to their end.
        if args.watch && closed_unmerged(&now) && !status_checks::settled(&observed.status) {
            let e = gone(&now, already);
            *stopped.borrow_mut() = Some((observed, now));
            return Err(e);
        }
        Ok(observed)
    };
    let watched = if args.watch {
        let ticker = Ticker::start(args.interval, args.timeout)?;
        status_checks::watch(ticker, observe, |line| support::note(rt.term(), line)).await
    } else {
        observe().await.map(|last| (last, Ended::Settled))
    };
    let (last, ended) = match watched {
        Ok(watched) => watched,
        Err(e) => {
            let Some((last, pr)) = stopped.take() else { return Err(e) };
            // The checks as they stand, then the end of the watch, not their pending verdict.
            let at =
                Checked { host: rt.host(), slug: &found.slug, sha: &last.sha, subject: subject() };
            let shown = status_checks::present(rt, emit, &last.status, at);
            return match shown {
                Err(e) if e.exit_code() != status_checks::EXIT_PENDING => Err(e),
                _ => Err(gone(&pr, already)),
            };
        }
    };
    let at = Checked { host: rt.host(), slug: &found.slug, sha: &last.sha, subject: subject() };
    let shown = status_checks::present(rt, emit, &last.status, at);
    if args.watch
        && shown.is_ok()
        && ended == Ended::Settled
        && let Some(now) = last_read.borrow().as_ref()
        && let Some(said) = passed_on(&found, rt.host(), &last.sha, now)
    {
        support::note(rt.term(), &said);
    }
    after_watch(shown, ended, || timed_out(args, &found, rt.host(), waited_of(ended)))
}

/// What a watch whose checks passed says: the head commit they passed on, which may not be the
/// head by the time anyone merges, and the merge of exactly that commit. A merge without it takes
/// whatever was pushed since, which no check has seen.
/// `None` when the pull request, as last read (`now`), is merged or closed: there is no merge to
/// advise.
fn passed_on(
    found: &common::Found,
    host: &HostKey,
    sha: &CommitSha,
    now: &PullRequest,
) -> Option<String> {
    if now.merged || now.state != StateType::Open {
        return None;
    }
    let n = found.pr.number;
    let merge = found.command(host, &format!("pr merge {n} --match-head-commit {sha}"));
    Some(format!(
        "the checks passed on {}; merge that commit, and nothing pushed after it, with `{merge}`",
        sha.short()
    ))
}

/// How long a watch that `ended` waited (zero when it settled).
fn waited_of(ended: Ended) -> std::time::Duration {
    match ended {
        Ended::TimedOut(waited) => waited,
        Ended::Settled => std::time::Duration::ZERO,
    }
}

/// The answer once the last state is `shown`: as it is when the watch settled; when it timed
/// out, the timeout, which replaces the pending verdict a timeout leaves, but never a failure
/// to show the state (stdout gone, say), which comes through as it is.
fn after_watch(
    shown: Result<()>,
    ended: Ended,
    timed_out: impl FnOnce() -> gitea_core::Error,
) -> Result<()> {
    match (ended, shown) {
        (Ended::Settled, shown) => shown,
        (Ended::TimedOut(_), Err(e)) if e.exit_code() != status_checks::EXIT_PENDING => Err(e),
        (Ended::TimedOut(_), _) => Err(timed_out()),
    }
}

/// What the base branch's protection requires, or `None` when it requires no checks.
async fn required(api: &Api, found: &common::Found) -> Result<Option<Required>> {
    let base = found.pr.base.as_ref().map(|b| b.r#ref.as_str()).unwrap_or_default();
    let slug = &found.slug;
    let branch = api
        .repo()
        .get_branch(&slug.owner, &slug.name, base)
        .await
        .map_err(|e| e.retarget_not_found(Resource::Branch, base, Some(slug)))?;
    Ok(Required::from_branch(&branch))
}

/// `--required` on a base branch that requires no checks: a note, exit 0, and (for `--json`)
/// an empty status, because the server would merge now.
fn nothing_required(
    rt: &Runtime,
    emit: &mut Emit,
    found: &common::Found,
    sha: &CommitSha,
) -> Result<()> {
    let base = found.pr.base.as_ref().map(|b| b.r#ref.as_str()).unwrap_or_default();
    support::note(rt.term(), &format!("{base} requires no status checks; nothing to wait for"));
    if emit.machine() {
        // Nothing stands in the merge's way: a pass, as the exit code says, not the default
        // (pending) state.
        return emit.json(&CombinedStatus {
            sha: sha.to_string(),
            state: gitea_model::CommitStatusState::Success,
            statuses: Vec::new(),
            total_count: 0,
            ..CombinedStatus::default()
        });
    }
    Ok(())
}

/// The pull request as of now: its head moves when someone pushes during a watch, and it may be
/// closed or merged meanwhile.
async fn current(api: &Api, found: &common::Found) -> Result<PullRequest> {
    let slug: &RepoSlug = &found.slug;
    api.repo().get_pull_request(&slug.owner, &slug.name, found.index()).await
}

/// Whether `pr` is closed without being merged: what ends a watch early. A merged one's head
/// still has its checks running, and they are watched to their end.
fn closed_unmerged(pr: &PullRequest) -> bool {
    pr.state == StateType::Closed && !pr.merged
}

/// The end of a watch on `pr`, closed without merging with checks still to come: exit 1, as a
/// pull request that cannot be merged, said as that and never as a failed check. `already` when
/// it was so before the watch began (the first read found it closed), rather than closed while it
/// ran.
fn gone(pr: &PullRequest, already: bool) -> Error {
    let when = if already {
        format!("#{} is closed and checks on it are still to come", pr.number)
    } else {
        format!("#{} was closed while checks on it were still to come", pr.number)
    };
    Error::new(ErrorKind::StateConflict {
        resource: Some(format!("pull request #{}", pr.number)),
        state: Some("closed".to_owned()),
        server_message: format!(
            "{when}, so the watch stopped: no check failed, but there is nothing left to wait for"
        ),
    })
}

fn narrowed(required: Option<&Required>, status: CombinedStatus) -> CombinedStatus {
    match required {
        Some(required) => required.apply(status),
        None => status,
    }
}

/// `-i`'s default, as `default_value = "5"` spells it.
const DEFAULT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// `--watch` reached `--timeout`: exit 8, with the command that waits again.
fn timed_out(
    args: &Args,
    found: &common::Found,
    host: &HostKey,
    waited: std::time::Duration,
) -> Error {
    let n = found.pr.number;
    let required = if args.required { " --required" } else { "" };
    // `-i` only when it is not the default, so the resumed watch polls as this one did.
    let interval = if args.interval.get() == DEFAULT_INTERVAL {
        String::new()
    } else {
        format!(" -i {}", args.interval)
    };
    // `--host`, as saved, with `-R`, as the checks view's own `next:` hint carries them.
    let resume = gitea_core::error::render::command_with(
        &format!("pr checks {n} --watch{required}{interval} --timeout {}", args.timeout),
        &[],
        Some(&host.to_string()),
        Some(&found.slug),
    );
    Error::new(ErrorKind::StillPending { what: format!("the checks on #{n}"), waited, resume })
}

pub async fn run_status(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &StatusArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;

    let checks = status_for(&api, &found, !emit.machine()).await;

    emit.one_text(&found.pr, |term| {
        let mut view = common::detail(&found.pr, term, false);
        let mut table = Table::new(term);
        table.row([
            Cell::name("mergeable".to_owned()),
            Cell::name(if found.pr.merged {
                "already merged".to_owned()
            } else if found.pr.mergeable {
                "yes".to_owned()
            } else {
                "no (conflict or merge rule)".to_owned()
            }),
        ]);
        table.row([
            Cell::name("checks".to_owned()),
            Cell::prose(match &checks {
                Some(s) if s.statuses.is_empty() => "none configured".to_owned(),
                Some(s) => status_checks::summary(s),
                None => "unknown".to_owned(),
            }),
        ]);
        table.row([Cell::name("comments".to_owned()), Cell::name(found.pr.comments.to_string())]);
        table.row([
            Cell::name("review comments".to_owned()),
            Cell::name(found.pr.review_comments.to_string()),
        ]);
        view.push('\n');
        view.push_str(&table.render_to_string());
        view
    })
}

/// The combined status, but only when something is going to print it.
///
/// Two rules, both load-bearing:
///
/// * Best-effort. `pr status` is a summary, and a repository whose status endpoint is unavailable
///   should still get the pull request's state and mergeability rather than an error — which is
///   why this answers `Option` and not `Result`.
/// * Bug this prevents: `gea pr status --json state` paying for a status request that only the
///   human table reads. The machine path renders the pull request alone on the machine path, and
///   `pr status --json` is precisely the shape a script polls in a loop, so that wasted call was
///   being made once a second.
///
/// Takes a bare [`Api`] rather than the [`Runtime`] it comes from, so a `FakeTransport` test can
/// assert the request this does *not* make without a network or a config file.
async fn status_for(api: &Api, found: &common::Found, wanted: bool) -> Option<CombinedStatus> {
    if !wanted {
        return None;
    }
    let sha = head_sha(&found.pr)?;
    status_checks::combined(api, &found.slug, &sha).await.ok()
}

/// The commit the checks are attached to. A head the server reports without a well-formed id has
/// nothing to look checks up for.
fn head_sha(pr: &gitea_model::PullRequest) -> Option<CommitSha> {
    pr.head.as_ref().and_then(|h| h.sha.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use gitea_core::types::RepoSlug;

    /// Bug this prevents: a pull request with no head commit leaving an earlier run's checks in
    /// `--output`'s file, read by a script as this pull request's.
    #[test]
    fn a_pull_request_with_no_head_replaces_an_old_output_file() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            gitea_core::http::transport::Canned::json(200, r#"{"number":5}"#),
        );
        let argv = ["pr", "checks", "5", "-R", "o/r"];
        let saved = testing::saved_over_stale(&argv, &std::sync::Arc::new(fake), testing::checkout);
        assert_eq!(saved, "");
    }

    const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";

    /// Bug this prevents — the reported one. `gea pr status --json state` fetched the combined
    /// commit status and then threw it away: the machine path prints the pull request alone on the
    /// machine path, and the status only ever reaches the human table. `pr status --json` is
    /// exactly the shape a script polls in a loop, so that was a wasted request once a second.
    #[tokio::test]
    async fn the_machine_path_does_not_fetch_checks_it_will_not_print() {
        let head = gitea_model::PrBranchInfo {
            sha: SHA.to_owned(),
            ..gitea_model::PrBranchInfo::default()
        };
        let found = common::Found {
            slug: RepoSlug::new("them", "proj"),
            pr: gitea_model::PullRequest {
                number: gitea_core::types::ids::IssueIndex::new(42),
                head: Some(head),
                ..gitea_model::PullRequest::default()
            },
        };
        let fake = std::sync::Arc::new(testing::on(
            testing::transport(),
            "GET",
            &format!("/api/v1/repos/them/proj/commits/{SHA}/status"),
            gitea_core::http::transport::Canned::json(
                200,
                format!(r#"{{"sha":"{SHA}","statuses":[]}}"#),
            ),
        ));
        let api = testing::api_at(testing::EXAMPLE, fake.clone());

        assert!(status_for(&api, &found, false).await.is_none());
        assert_eq!(fake.call_count(), 0, "--json must not pay for checks: {:?}", fake.calls());

        // ...and the human table still gets them, in one request.
        assert!(status_for(&api, &found, true).await.is_some());
        assert_eq!(fake.call_count(), 1);
        assert_eq!(fake.calls()[0].path, format!("/api/v1/repos/them/proj/commits/{SHA}/status"));
    }

    /// A fake with pull request 7 (head `SHA`, base `main`), `main`'s protection as `branch`,
    /// and `checks` reported on the head.
    fn forge(branch: &str, checks: &str) -> std::sync::Arc<gitea_core::http::FakeTransport> {
        use gitea_core::http::transport::Canned;
        let pr = format!(
            r#"{{"number":7,"state":"open","html_url":"https://forge.test/o/r/pulls/7",
                "head":{{"ref":"feature","sha":"{SHA}"}},"base":{{"ref":"main"}}}}"#
        );
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        let fake =
            testing::on(fake, "GET", "/api/v1/repos/o/r/branches/main", Canned::json(200, branch));
        std::sync::Arc::new(testing::on(
            fake,
            "GET",
            &format!("/api/v1/repos/o/r/commits/{SHA}/status"),
            Canned::json(200, format!(r#"{{"sha":"{SHA}","statuses":{checks}}}"#)),
        ))
    }

    /// Bug this prevents: the documented `pr checks --watch && pr merge` merging whatever was
    /// pushed after the checks passed, which no check had seen. The watch names the commit the
    /// checks passed on (`--json sha` for a script), and the merge pinned to it.
    #[test]
    fn a_watch_that_passed_names_the_commit_and_the_merge_pinned_to_it() {
        let fake = forge(
            r#"{"name":"main","enable_status_check":false}"#,
            r#"[{"context":"ci/build","status":"success"}]"#,
        );
        let (result, out) = testing::run_captured(
            &["pr", "checks", "7", "-R", "o/r", "--watch", "--json", "sha", "--jq", ".sha"],
            fake,
            testing::checkout,
        );
        result.expect("passed");
        assert_eq!(out.trim(), SHA);
        let found = common::Found {
            slug: RepoSlug::new("o", "r"),
            pr: gitea_model::PullRequest { number: 7.into(), ..Default::default() },
        };
        let host = HostKey::parse("forge.test").unwrap();
        let open = gitea_model::PullRequest { state: StateType::Open, ..Default::default() };
        let said = passed_on(&found, &host, &SHA.parse().unwrap(), &open).expect("open");
        // Bug this prevents: a merge advised for a pull request merged or closed by the time its
        // checks passed, which can only be refused.
        for gone in [
            gitea_model::PullRequest {
                state: StateType::Closed,
                merged: true,
                ..Default::default()
            },
            gitea_model::PullRequest { state: StateType::Closed, ..Default::default() },
        ] {
            assert_eq!(passed_on(&found, &host, &SHA.parse().unwrap(), &gone), None);
        }
        assert!(
            said.contains(&format!(
                "`gea pr merge 7 --match-head-commit {SHA} --host forge.test -R o/r`"
            )),
            "{said}"
        );
        testing::assert_pasteable(&said);
    }

    /// Bug this prevents: `pr checks --watch` on a pull request closed or merged meanwhile
    /// waiting out its timeout (an hour by default) for checks nothing will now run. It stops at
    /// once, saying so.
    #[test]
    fn a_watch_stops_when_the_pull_request_is_closed_unmerged() {
        use gitea_core::http::transport::Canned;
        let (state, merged, said) = ("closed", false, "closed");
        let pr = format!(
            r#"{{"number":7,"state":"{state}","merged":{merged},"html_url":"https://forge.test/o/r/pulls/7",
                "head":{{"ref":"feature","sha":"{SHA}"}},"base":{{"ref":"main"}}}}"#
        );
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        let fake = std::sync::Arc::new(testing::on(
            fake,
            "GET",
            &format!("/api/v1/repos/o/r/commits/{SHA}/status"),
            Canned::json(
                200,
                format!(r#"{{"sha":"{SHA}","statuses":[{{"context":"ci","status":"pending"}}]}}"#),
            ),
        ));
        let (result, out) = testing::run_captured(
            &["pr", "checks", "7", "-R", "o/r", "--watch", "-i", "1", "--timeout", "2"],
            fake,
            testing::checkout,
        );
        let err = result.expect_err("nothing to wait for");
        assert_eq!(err.exit_code(), 1, "{state}/{merged}: {err}");
        assert!(err.to_string().contains(said), "{err}");
        assert!(!matches!(err.kind(), ErrorKind::ChecksFailed { .. }), "{err:?}");
        assert!(out.contains("ci") && out.contains("pending"), "the checks shown: {out}");
        // Closed or merged before the watch began: said as it is, never "while".
        let shown =
            gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        let joined = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(joined.contains(&format!("#7 is {said} and checks on it")), "{joined}");
        // Bug this prevents: a merged pull request's watch stopped as if nothing were left to wait
        // for, though its head's checks go on (they belong to the commit, merged or not). It
        // watches them to their end, and exits with what they say.
        let merged = format!(
            r#"{{"number":7,"state":"closed","merged":true,"html_url":"https://forge.test/o/r/pulls/7",
                "head":{{"ref":"feature","sha":"{SHA}"}},"base":{{"ref":"main"}}}}"#
        );
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, merged),
        );
        let polls = std::sync::atomic::AtomicUsize::new(0);
        let fake = std::sync::Arc::new(testing::on_fn(
            fake,
            "GET",
            &format!("/api/v1/repos/o/r/commits/{SHA}/status"),
            move |_| {
                let n = polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let state = if n == 0 { "pending" } else { "success" };
                Canned::json(
                    200,
                    format!(
                        r#"{{"sha":"{SHA}","statuses":[{{"context":"ci","status":"{state}"}}]}}"#
                    ),
                )
            },
        ));
        let (result, _) = testing::run_captured(
            &["pr", "checks", "7", "-R", "o/r", "--watch", "-i", "1", "--timeout", "10"],
            fake,
            testing::checkout,
        );
        result.expect("its checks passed");

        // Open when the watch began, closed by a later poll: "was closed while".
        let open = format!(
            r#"{{"number":7,"state":"open","html_url":"https://forge.test/o/r/pulls/7",
                "head":{{"ref":"feature","sha":"{SHA}"}},"base":{{"ref":"main"}}}}"#
        );
        let closed = open.replace(r#""state":"open""#, r#""state":"closed""#);
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls/7", move |_| {
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Canned::json(200, if n < 2 { open.clone() } else { closed.clone() })
            });
        let fake = std::sync::Arc::new(testing::on(
            fake,
            "GET",
            &format!("/api/v1/repos/o/r/commits/{SHA}/status"),
            Canned::json(
                200,
                format!(r#"{{"sha":"{SHA}","statuses":[{{"context":"ci","status":"pending"}}]}}"#),
            ),
        ));
        let (result, _) = testing::run_captured(
            &["pr", "checks", "7", "-R", "o/r", "--watch", "-i", "1", "--timeout", "5"],
            fake,
            testing::checkout,
        );
        let err = result.expect_err("closed meanwhile");
        let shown =
            gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        let joined = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(joined.contains("#7 was closed while checks on it"), "{joined}");
    }

    /// Without `--watch`, a closed pull request's checks are shown as they are, with their own
    /// exit codes: only a watch has anything to stop.
    #[test]
    fn a_closed_pull_requests_checks_without_watch_keep_their_exit_code() {
        let pr = format!(
            r#"{{"number":7,"state":"closed","html_url":"https://forge.test/o/r/pulls/7",
                "head":{{"ref":"feature","sha":"{SHA}"}},"base":{{"ref":"main"}}}}"#
        );
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            gitea_core::http::transport::Canned::json(200, pr),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/branches/main",
            gitea_core::http::transport::Canned::json(
                200,
                r#"{"name":"main","enable_status_check":true,"status_check_contexts":["ci"]}"#,
            ),
        );
        let fake = std::sync::Arc::new(testing::on(
            fake,
            "GET",
            &format!("/api/v1/repos/o/r/commits/{SHA}/status"),
            gitea_core::http::transport::Canned::json(
                200,
                format!(r#"{{"sha":"{SHA}","statuses":[{{"context":"ci","status":"pending"}}]}}"#),
            ),
        ));
        let (result, out) = testing::run_captured(
            &["pr", "checks", "7", "-R", "o/r", "--required"],
            fake,
            testing::checkout,
        );
        assert_eq!(result.unwrap_err().exit_code(), 8, "pending, as ever");
        assert!(out.contains("pending"), "{out}");
    }

    /// E5: a base branch that requires nothing has nothing to wait for, so `--required` exits 0
    /// without reading the checks: `gea pr checks --required && gea pr merge` stays correct.
    #[test]
    fn required_with_status_check_off_notes_and_exits_zero() {
        let fake = forge(r#"{"name":"main","enable_status_check":false}"#, "[]");
        let (result, out) = testing::run_captured(
            &["pr", "checks", "7", "-R", "o/r", "--required"],
            fake.clone(),
            testing::checkout,
        );
        result.expect("nothing required is a pass");
        assert_eq!(out, "");
        assert!(
            testing::calls(&fake, "GET", &format!("/api/v1/repos/o/r/commits/{SHA}/status"))
                .is_empty(),
            "no checks are read when none is required"
        );
    }

    /// Bug this prevents: a watch that timed out returning "still pending" even when showing
    /// the last state failed for another reason (stdout gone, say), which was then lost. A
    /// failure to show comes through; only the pending verdict a timeout expects is replaced
    /// by the timeout.
    #[test]
    fn a_timed_out_watch_keeps_a_failure_to_show() {
        use gitea_core::ErrorKind;
        let waited = std::time::Duration::from_secs(60);
        let timeout = || gitea_core::Error::new(ErrorKind::Cancelled);
        let broken = gitea_core::error::usage("could not write");
        let e = after_watch(Err(broken), Ended::TimedOut(waited), timeout).unwrap_err();
        assert!(e.to_string().contains("could not write"), "{e}");
        let e = after_watch(Ok(()), Ended::TimedOut(waited), timeout).unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Cancelled), "the timeout: {e:?}");
        assert!(after_watch(Ok(()), Ended::Settled, timeout).is_ok());
    }

    /// Bug this prevents: `pr checks --required --json` on a base that requires nothing printing
    /// an empty state beside exit 0, so a script reading the JSON saw something other than a
    /// pass. It says `success`, with no statuses and a count of 0.
    #[test]
    fn nothing_required_says_success_in_json_too() {
        let fake = forge(r#"{"name":"main","enable_status_check":false}"#, "[]");
        let (result, out) = testing::run_captured(
            &[
                "pr",
                "checks",
                "7",
                "-R",
                "o/r",
                "--required",
                "--json",
                "state,statuses,total_count",
            ],
            fake,
            testing::checkout,
        );
        result.expect("nothing required is a pass");
        let doc: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(doc, serde_json::json!({"state": "success", "statuses": [], "total_count": 0}));
    }

    /// A required pattern that has not reported keeps the merge waiting, so it is pending (exit
    /// 8), and a check the protection does not name is left out of the table.
    #[test]
    fn required_shows_an_unreported_pattern_as_pending_and_exits_eight() {
        let fake = forge(
            r#"{"name":"main","enable_status_check":true,"status_check_contexts":["ci/*"]}"#,
            r#"[{"context":"lint","status":"success"}]"#,
        );
        let (result, out) = testing::run_captured(
            &["pr", "checks", "7", "-R", "o/r", "--required"],
            fake,
            testing::checkout,
        );
        let err = result.expect_err("ci/* has not reported");
        assert_eq!(err.exit_code(), 8, "{err}");
        assert!(out.contains("ci/*") && out.contains("pending"), "{out}");
        assert!(!out.contains("lint"), "{out}");
    }

    /// `--watch` that times out exits 8 with the command that waits again. (The loop's timing is
    /// `status_checks::watch`'s, tested there on paused time; this is the error it ends in.)
    #[test]
    fn watch_timeout_is_still_pending_with_a_resume_command() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let parse = |words: &[&str]| <Harness as clap::Parser>::try_parse_from(words).unwrap().args;
        let found = common::Found {
            slug: RepoSlug::new("o", "r"),
            pr: gitea_model::PullRequest {
                number: gitea_core::types::ids::IssueIndex::new(7),
                ..gitea_model::PullRequest::default()
            },
        };
        let args = parse(&["x", "--watch", "--timeout", "90", "--required"]);
        let host = HostKey::parse("gitea.example.org").unwrap();
        let err = timed_out(&args, &found, &host, std::time::Duration::from_secs(90));
        assert_eq!(err.exit_code(), 8);
        let ErrorKind::StillPending { what, resume, .. } = err.kind() else {
            panic!("a timed-out watch is StillPending: {:?}", err.kind())
        };
        assert_eq!(what, "the checks on #7");
        // The command names the host, as saved, and `-R`, like the checks view's `next:`.
        assert_eq!(
            resume.to_string(),
            "gea pr checks 7 --watch --required --timeout 1m30s --host gitea.example.org -R o/r"
        );
        let args = parse(&["x", "--watch"]);
        let err = timed_out(&args, &found, &host, std::time::Duration::from_secs(3600));
        let ErrorKind::StillPending { resume, .. } = err.kind() else { panic!() };
        assert_eq!(
            resume.to_string(),
            "gea pr checks 7 --watch --timeout 1h --host gitea.example.org -R o/r"
        );
        // A non-default interval is carried over too.
        let args = parse(&["x", "--watch", "-i", "30"]);
        let err = timed_out(&args, &found, &host, std::time::Duration::from_secs(3600));
        let ErrorKind::StillPending { resume, .. } = err.kind() else { panic!() };
        assert_eq!(
            resume.to_string(),
            "gea pr checks 7 --watch -i 30s --timeout 1h --host gitea.example.org -R o/r"
        );
    }

    /// `-i` and `--timeout` only mean something while watching.
    #[test]
    fn interval_without_watch_is_a_usage_error() {
        for flags in [&["-i", "3"][..], &["--timeout", "60"][..]] {
            let mut argv = vec!["gea", "pr", "checks", "7"];
            argv.extend_from_slice(flags);
            let err = crate::cli::command().try_get_matches_from(&argv).expect_err("needs --watch");
            assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument, "{argv:?}");
        }
        crate::cli::command()
            .try_get_matches_from(["gea", "pr", "checks", "7", "--watch", "-i", "3"])
            .expect("with --watch it parses");
    }
}
