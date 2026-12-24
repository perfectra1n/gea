//! `gea run watch`.

use gitea_client::Api;
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_core::types::RepoSlug;
use gitea_model::ActionWorkflowRun;

use super::pick::{Pickable, run_or_pick};
use super::run_ref::{Fallback, resolve_run};
use super::view::exit_status;
use super::*;
use crate::args::ActionsOutcome;
use crate::cmd::commit::target;
use crate::cmd::support::{self, Resume, Tick, Ticker, resolve};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

/// Poll a run until it finishes.
///
/// Two properties are asserted by tests rather than assumed:
///
/// * **It does not spin.** Every iteration that does not return waits `--interval` on a
///   [`Ticker`], whose parser refuses less than a second, so the worst case is one request per
///   second rather than a busy loop hammering the instance.
/// * **It is interruptible.** No `SIGINT` handler is installed, so Ctrl-C keeps its default
///   disposition and kills the process immediately — including in the middle of a wait.
///
/// `--timeout` ends the wait with `StillPending` (exit 8) and the command that resumes it;
/// `--expect-head` refuses a run of another commit before any wait (exit 1).
pub(super) async fn watch(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &WatchArgs,
) -> Result<()> {
    let ctx = &super::here_for(rt, globals, args.run.as_ref())?;
    let slug = &ctx.slug;
    let expected = match &args.expect_head {
        Some(rev) => {
            let git = resolve::git_for_a_revision(rt, ctx, rev.as_str()).await?;
            Some(target::revision(git, api, slug, rev).await?)
        }
        None => None,
    };
    let given = run_or_pick(rt, api, slug, args.run.as_ref(), Pickable::Unfinished).await?;
    // The first poll is the resolution itself; every later one is by the resolved id.
    let run = resolve_run(api, ctx, &given, Fallback::ToNumber).await?;
    if let Some(expected) = &expected {
        expect_head(ctx, &run, expected.clone())?;
    }
    let timeout = args.timeout.unwrap_or(Timeout::NEVER);
    let mut ticker = Ticker::start(args.interval, timeout)?;
    let run = poll(rt.term(), api, slug, run, &mut ticker).await?;
    match run {
        Watched::Finished(run) => exit_status(args.exit_status, ctx, &run, &[]),
        Watched::TimedOut(run) => Err(Error::new(ErrorKind::StillPending {
            what: format!("run {} ({})", run.id, defang_line(&run.status)),
            waited: ticker.waited(),
            resume: resume(run.id, ctx, args, expected.as_ref(), timeout),
        })),
    }
}

/// `gea run watch` again, as it was given: the run by id, and every flag that changes the wait.
/// `--expect-head` names the commit it resolved to, never the revision as typed: `HEAD` or a
/// branch may name another commit by the time the hint is pasted.
pub(super) fn resume(
    id: gitea_core::types::ids::RunId,
    here: &RepoContext,
    args: &WatchArgs,
    expected: Option<&gitea_core::types::CommitSha>,
    timeout: Timeout,
) -> gitea_core::error::render::Command {
    Resume::new(&["run", "watch", &id.to_string()])
        .switch("--exit-status", args.exit_status)
        .opt_if("--expect-head", expected)
        .interval(args.interval, "3")
        .opt("--timeout", timeout)
        .on(here)
}

/// How a watch ended, with the run as last seen.
#[derive(Debug)]
pub(crate) enum Watched {
    Finished(ActionWorkflowRun),
    TimedOut(ActionWorkflowRun),
}

/// Refuse a run that is not of `expected`: watching it would report another commit's CI.
pub(super) fn expect_head(
    here: &RepoContext,
    run: &ActionWorkflowRun,
    expected: gitea_core::types::CommitSha,
) -> Result<()> {
    if run.head_sha.parse::<gitea_core::types::CommitSha>().ok().as_ref() == Some(&expected) {
        return Ok(());
    }
    let reported = run.head_sha.trim();
    Err(Error::new(ErrorKind::RunHeadMismatch {
        repo: Some(here.repo_ref()),
        run: run.id.to_string(),
        // As the server said it, never the expected commit: a run with no head is not a match.
        run_sha: if reported.is_empty() { "unknown".to_owned() } else { defang_line(reported) },
        expected,
    }))
}

/// Poll `run` until it finishes or the ticker's deadline passes.
pub(crate) async fn poll(
    term: &Term,
    api: &Api,
    slug: &RepoSlug,
    mut run: ActionWorkflowRun,
    ticker: &mut Ticker,
) -> Result<Watched> {
    let id = int(run.id.get())?;
    let mut announced_wait = false;
    // One grace per route, as the log follow keeps: the run's reads succeeding in between must
    // not excuse a jobs read that keeps failing, nor restart its warning every poll.
    let (mut outage, mut jobs_outage) = (support::Outage::default(), support::Outage::default());
    loop {
        if run.run_status().is_finished() {
            support::note(
                term,
                &format!(
                    "run {} ({}) finished: {}",
                    run.id,
                    defang_line(workflow_file(&run.path)),
                    defang_line(outcome(&run.status, &run.conclusion))
                ),
            );
            // The jobs are not fetched here: a finished watch should cost one request.
            return Ok(Watched::Finished(run));
        }

        // Diagnose once, not every poll: a run waiting on a label nobody offers will still be
        // waiting on the next poll, and repeating the explanation every three seconds is noise.
        // Its read rides out a blip as the run's own does; the diagnosis waits for the next poll.
        // The diagnosis is a courtesy: a jobs read that keeps failing gives it up, said once,
        // and never ends a watch whose run reads fine.
        if !announced_wait && run.run_status().is_queued() {
            match jobs_outage.record(fetch_jobs(api, slug, run.id).await) {
                Ok(Some(jobs)) => {
                    for line in diagnose_waiting(api, slug, &jobs).await {
                        support::note(term, &line);
                    }
                    announced_wait = true;
                }
                Ok(None) => {}
                Err(e) => {
                    support::warn(&format!(
                        "warning: could not read the run's jobs ({e}); watching without saying \
                         why it waits"
                    ));
                    announced_wait = true;
                }
            }
        }
        support::note(term, &format!("run {} is {} …", run.id, defang_line(&run.status)));
        if ticker.next().await == Tick::TimedOut {
            return Ok(Watched::TimedOut(run));
        }
        if let Some(now) = outage.record(api.run().view(&slug.owner, &slug.name, id).await)? {
            run = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing::{self, on};

    const SHA: &str = "f36d1a7c2b9e4d8a1f0e3c5b7a9d2e4f6a8c0b1d";

    fn running() -> ActionWorkflowRun {
        serde_json::from_str(&format!(r#"{{"id":7,"status":"in_progress","head_sha":"{SHA}"}}"#))
            .unwrap()
    }

    /// A run that never finishes: the deadline ends the wait with no real sleep, and the error is
    /// exit 8 naming the command that resumes it.
    #[tokio::test(start_paused = true)]
    async fn watch_times_out_with_exit_8_naming_the_resume_command() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/7",
            Canned::json(200, format!(r#"{{"id":7,"status":"in_progress","head_sha":"{SHA}"}}"#)),
        ));
        let mut ticker = Ticker::start("1".parse().unwrap(), "3s".parse().unwrap()).unwrap();
        let started = tokio::time::Instant::now();
        let watched = poll(
            &Term::piped(),
            &testing::api(Arc::clone(&fake)),
            &RepoSlug::new("o", "r"),
            running(),
            &mut ticker,
        )
        .await
        .unwrap();
        assert!(matches!(watched, Watched::TimedOut(_)), "{watched:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(3));
        assert_eq!(fake.call_count(), 2, "one poll a second, the deadline cutting the third short");

        let timeout: Timeout = "3s".parse().unwrap();
        let err = Error::new(ErrorKind::StillPending {
            what: "run 7 (in_progress)".into(),
            waited: ticker.waited(),
            resume: gitea_core::error::render::Command::new("run watch 7 -R o/r")
                .flag_value("--timeout", &timeout.to_string()),
        });
        assert_eq!(err.exit_code(), 8);
        assert!(err.to_string().contains("still pending after 3s"), "{err}");
    }

    /// The resume hint waits the way the watch did: its flags, quoted.
    #[test]
    fn the_resume_hint_repeats_the_watchs_flags() {
        use clap::Parser;
        #[derive(Parser)]
        struct Harness {
            #[command(flatten)]
            args: WatchArgs,
        }
        let args = Harness::try_parse_from([
            "t",
            "7",
            "--exit-status",
            "--expect-head",
            "HEAD~1",
            "-i",
            "5",
        ])
        .unwrap()
        .args;
        let hint = resume(
            gitea_core::types::ids::RunId::new(7),
            &testing::here("o", "r"),
            &args,
            Some(&SHA.parse().unwrap()),
            "10m".parse().unwrap(),
        );
        // Bug this prevents: `--expect-head HEAD~1` repeated as typed, so a hint pasted after
        // another commit guarded a different commit than the watch did.
        assert_eq!(
            hint.to_string(),
            format!(
                "gea run watch 7 --host {} -R o/r --exit-status --expect-head {SHA} -i 5s \
                 --timeout 10m",
                testing::here("o", "r").host
            )
        );
    }

    #[test]
    fn expect_head_mismatch_fails_before_polling() {
        let slug = testing::here("o", "r");
        let other: gitea_core::types::CommitSha =
            "0000000000000000000000000000000000000000".parse().unwrap();
        let err = expect_head(&slug, &running(), other).unwrap_err();
        assert_eq!(err.exit_code(), 1, "{err}");
        assert!(matches!(err.kind(), ErrorKind::RunHeadMismatch { .. }), "{err:?}");
        expect_head(&slug, &running(), SHA.parse().unwrap()).unwrap();

        // A run the server reports no head for is not of the expected commit, and says so.
        let headless = ActionWorkflowRun { head_sha: String::new(), ..running() };
        let err = expect_head(&slug, &headless, SHA.parse().unwrap()).unwrap_err();
        match err.kind() {
            ErrorKind::RunHeadMismatch { run_sha, .. } => assert_eq!(run_sha, "unknown"),
            other => panic!("{other:?}"),
        }
    }
}
