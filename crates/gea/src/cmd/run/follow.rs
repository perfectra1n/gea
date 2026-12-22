//! The one loop that tails job logs: `run logs --follow` and `workflow run --follow` both
//! print through [`follow_jobs`].
//!
//! Gitea has no streaming log route, only `GET …/jobs/{id}/logs`, which answers with the whole log
//! so far. So each poll downloads the log again and prints only the bytes past what was already
//! printed. Three rules keep that honest:
//!
//! * **Offset-exact.** What was printed is remembered, and a later snapshot must start with it.
//!   One that is shorter, or starts differently, is a log that was replaced (a rerun of the job
//!   in place): the loop stops and says so, rather than printing a second log's middle as the
//!   first one's tail.
//! * **Whole lines.** A snapshot can end mid-line, and mid-character. The partial line is held
//!   until its newline arrives (or the job ends), so stamps are stripped from whole lines and a
//!   multi-byte character is never split across two prints.
//! * **It never spins.** Polls are paced by a [`Ticker`] (`--interval`, at least a second, and
//!   `--timeout`); no `SIGINT` handler is installed, so Ctrl-C ends it at once.
//!
//! Jobs are followed one after another, in the order given: each to its end before the next. A
//! later job that ran meanwhile has its log so far printed in one piece when it is reached. With
//! several jobs, every line is prefixed `name\t`, so the output stays greppable by job.

use gitea_client::Api;
use gitea_core::context::RepoContext;
use gitea_core::error::Result;
use gitea_core::types::ids::{JobId, RunId};
use gitea_model::ActionWorkflowJob;

use super::log_shape::split_stamp;
use crate::args::ActionsOutcome;
use crate::cmd::support::{self, Interval, Outage, Resume, Tick, Ticker, Timeout};
use crate::output::table::defang_line;

/// What [`follow_jobs`] follows.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tail<'a> {
    pub api: &'a Api,
    /// The repository, and the instance a command that starts again must name.
    pub here: &'a RepoContext,
    /// The run the jobs belong to, for the error that names how to start again.
    pub run: RunId,
    /// Keep each line's timestamp (`--timestamps`).
    pub stamps: bool,
    /// The lines go to a terminal: show each as the job's terminal did (see [`LineBuf`]).
    pub overprint: bool,
    /// The poll interval and the deadline the follow was given, repeated by [`Tail::resume`].
    pub interval: Interval,
    pub timeout: Timeout,
}

impl Tail<'_> {
    /// `gea run logs <run> --follow` that follows again as this one did: `job` (or every job),
    /// with the same timestamps, interval and deadline, on this repository and instance.
    pub(crate) fn resume(&self, job: Option<JobId>) -> gitea_core::error::render::Command {
        Resume::new(&["run", "logs", &self.run.to_string()])
            .switch("--follow", true)
            .opt_if("--job", job)
            .switch("--timestamps", self.stamps)
            .interval(self.interval, "3")
            .opt("--timeout", self.timeout)
            .on(self.here)
    }
}

/// How a follow ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Followed {
    /// Every job finished and its whole log was printed.
    Done,
    /// The ticker's deadline came first.
    TimedOut,
}

/// Follow `jobs` one after another until each finishes, giving `out` only text not given before.
///
/// `out` receives whole lines, shaped (stamps stripped unless kept, prefixed `name\t` when
/// several jobs are followed); `note` receives what a person watching wants to know on stderr
/// ("build: waiting for it to start…").
pub(crate) async fn follow_jobs(
    tail: &Tail<'_>,
    jobs: &[ActionWorkflowJob],
    ticker: &mut Ticker,
    out: &mut dyn FnMut(&str) -> Result<()>,
    note: &dyn Fn(&str),
) -> Result<Followed> {
    let prefixed = jobs.len() > 1;
    for job in jobs {
        let prefix = if prefixed { format!("{}\t", defang_line(&job.name)) } else { String::new() };
        let mut lines = LineBuf::new(prefix, tail.stamps).overprinted(tail.overprint);
        if follow_one(tail, job, ticker, &mut lines, out, note).await? == Followed::TimedOut {
            return Ok(Followed::TimedOut);
        }
    }
    Ok(Followed::Done)
}

/// One job, to its end or the deadline.
async fn follow_one(
    tail: &Tail<'_>,
    job: &ActionWorkflowJob,
    ticker: &mut Ticker,
    lines: &mut LineBuf,
    out: &mut dyn FnMut(&str) -> Result<()>,
    note: &dyn Fn(&str),
) -> Result<Followed> {
    let mut seen: Vec<u8> = Vec::new();
    let mut announced = false;
    let mut vanished = 0u32;
    // One grace per route: a status route that keeps failing must not be excused by log reads
    // that succeed in between, nor the reverse.
    let (mut status_outage, mut log_outage) = (Outage::default(), Outage::default());
    // The job as last seen finished. Its log is complete only when read *after* that, so the
    // follow ends on the first whole log read once this is set, however many tries that takes
    // (within the outage grace): the tail is never dropped.
    let mut finished: Option<ActionWorkflowJob> = None;
    let name = defang_line(&job.name);
    loop {
        if finished.is_none()
            && let Some(now) = status_outage.record(job_now(tail, job.id).await)?
            && now.run_status().is_finished()
        {
            finished = Some(now);
        }
        let read = log_outage.record(log_so_far(tail, job.id).await)?;
        // A log that printed and then reads as missing may be one moving to storage as its job
        // ends, and so may the log of a job that ran and finished before its first read: read
        // again a few times before calling it replaced, or empty.
        let may_come = !seen.is_empty() || finished.as_ref().is_some_and(ran);
        let read = match read {
            Some(log) if log.is_empty() && may_come && vanished < VANISHED_POLLS => {
                vanished += 1;
                None
            }
            other => other,
        };
        if let Some(log) = read {
            vanished = 0;
            if !log.starts_with(&seen) {
                let again = tail.resume(Some(job.id));
                return Err(support::usage(format!(
                    "the log of job {} changed while it was followed (was it rerun?); run \
                     `{again}` again",
                    job.id
                )));
            }
            out(&lines.push(&log[seen.len()..]))?;
            seen = log;
            if let Some(done) = &finished {
                out(&lines.finish())?;
                if seen.is_empty() {
                    let outcome = defang_line(super::outcome(&done.status, &done.conclusion));
                    note(&if ran(done) {
                        format!("{name}: finished ({outcome}), but its log could not be read")
                    } else {
                        format!("{name}: never started ({outcome})")
                    });
                }
                return Ok(Followed::Done);
            }
        }
        if finished.is_none() && seen.is_empty() && !announced {
            note(&format!("{name}: waiting for it to start…"));
            announced = true;
        }
        if ticker.next().await == Tick::TimedOut {
            out(&lines.finish())?;
            return Ok(Followed::TimedOut);
        }
    }
}

/// Whether a runner took the job: it has a start time or steps. Decided by the job, never by an
/// empty log, which a job that ran can have for a moment as its log moves to storage.
fn ran(job: &ActionWorkflowJob) -> bool {
    job.started_at.is_some() || !job.steps.is_empty()
}

/// How many polls in a row a log that has printed may read as missing before the follow stops.
const VANISHED_POLLS: u32 = 3;

/// The job as the server has it now.
async fn job_now(tail: &Tail<'_>, job: JobId) -> Result<ActionWorkflowJob> {
    tail.api.job().view(&tail.here.slug.owner, &tail.here.slug.name, &job.to_string()).await
}

/// The job's log so far, as bytes. A job that has not started has no log yet, which Gitea
/// answers with a 404: that is an empty log, not an error.
async fn log_so_far(tail: &Tail<'_>, job: JobId) -> Result<Vec<u8>> {
    match super::logs::job_log_bytes(tail.api, &tail.here.slug, job).await {
        Err(e) if e.answered_not_found() => Ok(Vec::new()),
        other => other,
    }
}

/// Bytes in, whole shaped lines out: a partial line is held until its newline arrives.
#[derive(Debug)]
pub(crate) struct LineBuf {
    prefix: String,
    stamps: bool,
    /// The lines are for a terminal: overprint each line's log text, before the prefix and the
    /// timestamp go in front of it ([`super::log_shape::overprint_content`]).
    overprint: bool,
    held: Vec<u8>,
}

impl LineBuf {
    pub(crate) fn new(prefix: String, stamps: bool) -> Self {
        Self { prefix, stamps, overprint: false, held: Vec::new() }
    }

    /// [`LineBuf::overprint`]: set for output going to a terminal.
    pub(crate) fn overprinted(mut self, on: bool) -> Self {
        self.overprint = on;
        self
    }

    /// The whole lines `bytes` completes, shaped; the rest is held.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> String {
        self.held.extend_from_slice(bytes);
        let Some(end) = self.held.iter().rposition(|b| *b == b'\n') else {
            return String::new();
        };
        let whole: Vec<u8> = self.held.drain(..=end).collect();
        self.shape(&String::from_utf8_lossy(&whole))
    }

    /// Whatever is held, as a last line of its own: the job ended without a final newline.
    pub(crate) fn finish(&mut self) -> String {
        if self.held.is_empty() {
            return String::new();
        }
        let rest = std::mem::take(&mut self.held);
        let mut text = String::from_utf8_lossy(&rest).into_owned();
        text.push('\n');
        self.shape(&text)
    }

    fn shape(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len() + self.prefix.len());
        for line in text.split_inclusive('\n') {
            out.push_str(&self.prefix);
            let line = if self.stamps { line } else { split_stamp(line).1 };
            if self.overprint {
                out.push_str(&super::log_shape::overprint_content(line));
            } else {
                out.push_str(line);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::time::Duration;

    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing;

    const JOB_11: &str = "/api/v1/repos/o/r/actions/jobs/11";
    const LOG_11: &str = "/api/v1/repos/o/r/actions/jobs/11/logs";

    fn job(id: i64, name: &str) -> ActionWorkflowJob {
        ActionWorkflowJob { id: JobId::new(id), name: name.into(), ..Default::default() }
    }

    fn status(s: &str) -> Canned {
        let conclusion = if s == "completed" { "success" } else { "" };
        Canned::json(200, format!(r#"{{"id":11,"status":"{s}","conclusion":"{conclusion}"}}"#))
    }

    fn ticker(timeout: &str) -> Ticker {
        Ticker::start("1".parse::<Interval>().unwrap(), timeout.parse::<Timeout>().unwrap())
            .unwrap()
    }

    /// Follow `jobs` over `fake`; what reached `out`, the notes, and how it ended.
    async fn follow(
        fake: FakeTransport,
        jobs: &[ActionWorkflowJob],
        timeout: &str,
        stamps: bool,
    ) -> (Result<Followed>, String, Vec<String>) {
        let api = testing::api(Arc::new(fake));
        let here = testing::here("o", "r");
        let tail = Tail {
            api: &api,
            here: &here,
            run: RunId::new(7),
            stamps,
            overprint: false,
            interval: "5".parse().unwrap(),
            timeout: "10m".parse().unwrap(),
        };
        let mut printed = String::new();
        let notes = RefCell::new(Vec::new());
        let mut ticks = ticker(timeout);
        let got = follow_jobs(
            &tail,
            jobs,
            &mut ticks,
            &mut |s| {
                printed.push_str(s);
                Ok(())
            },
            &|n| notes.borrow_mut().push(n.to_owned()),
        )
        .await;
        (got, printed, notes.into_inner())
    }

    #[tokio::test(start_paused = true)]
    async fn emits_only_new_bytes_across_three_polls() {
        let fake = FakeTransport::new()
            .on_sequence(
                testing::method("GET"),
                JOB_11,
                vec![status("in_progress"), status("in_progress"), status("completed")],
            )
            .on_sequence(
                testing::method("GET"),
                LOG_11,
                vec![
                    Canned::text(200, "a\n"),
                    Canned::text(200, "a\nb\n"),
                    Canned::text(200, "a\nb\nc"),
                ],
            );
        let (got, out, _) = follow(fake, &[job(11, "build")], "0", true).await;
        assert_eq!(got.unwrap(), Followed::Done);
        assert_eq!(out, "a\nb\nc\n");
    }

    /// Bug this prevents: a followed job's progress line overprinting the job's name in front
    /// of it (`build\t` with `10%\r100%` showed `100%d\t10%`). On a terminal only the log text
    /// is overprinted, and the prefix and timestamp go in front of what it shows; a pipe gets
    /// every byte.
    #[test]
    fn only_the_log_text_is_overprinted() {
        let mut lines = LineBuf::new("build\t".to_owned(), true).overprinted(true);
        assert_eq!(
            lines.push(b"2026-09-10T12:00:00Z    \rok\n"),
            "build\t2026-09-10T12:00:00Z ok \n"
        );
        let mut piped = LineBuf::new("build\t".to_owned(), false);
        assert_eq!(piped.push(b"10%\r100%\n"), "build\t10%\r100%\n");
    }

    /// A snapshot that ends mid-line, and mid-character, prints nothing of that line yet.
    #[test]
    fn a_partial_line_is_held_until_its_newline() {
        let mut lines = LineBuf::new(String::new(), true);
        let word = "héllo\n".as_bytes();
        assert_eq!(lines.push(&word[..2]), "");
        assert_eq!(lines.push(&word[2..]), "héllo\n");
        assert_eq!(lines.push(b"tail"), "");
        assert_eq!(lines.finish(), "tail\n");
        assert_eq!(lines.finish(), "");
    }

    #[tokio::test(start_paused = true)]
    async fn a_shrunk_log_is_an_error_naming_the_rerun() {
        let fake = FakeTransport::new()
            .on(testing::method("GET"), JOB_11, status("in_progress"))
            .on_sequence(
                testing::method("GET"),
                LOG_11,
                vec![Canned::text(200, "first attempt\n"), Canned::text(200, "second\n")],
            );
        let (got, out, _) = follow(fake, &[job(11, "build")], "0", true).await;
        let err = got.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        // Bug this prevents: the hint dropping the flags the follow was given, so a pasted
        // follow lost its timestamps and its deadline.
        let again = format!(
            "gea run logs 7 --host {} -R o/r --follow --job 11 --timestamps -i 5s --timeout 10m",
            testing::here("o", "r").host
        );
        assert!(err.to_string().contains(&again), "{err}");
        assert_eq!(out, "first attempt\n");
    }

    /// Bug this prevents: one 404 of a log that had printed (moving to storage as the job ends)
    /// ending the follow with "was it rerun?".
    #[tokio::test(start_paused = true)]
    async fn a_log_missing_for_a_poll_is_read_again() {
        let missing = Canned::json(
            404,
            r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
        );
        let fake = FakeTransport::new()
            .on_sequence(
                testing::method("GET"),
                JOB_11,
                vec![status("in_progress"), status("in_progress"), status("completed")],
            )
            .on_sequence(
                testing::method("GET"),
                LOG_11,
                vec![Canned::text(200, "one\n"), missing, Canned::text(200, "one\ntwo\n")],
            );
        let (got, out, _) = follow(fake, &[job(11, "build")], "0", true).await;
        assert_eq!(got.unwrap(), Followed::Done);
        assert_eq!(out, "one\ntwo\n");
    }

    #[tokio::test(start_paused = true)]
    async fn two_jobs_are_prefixed_and_followed_in_order() {
        let fake = FakeTransport::new()
            .on(testing::method("GET"), JOB_11, status("completed"))
            .on(testing::method("GET"), LOG_11, Canned::text(200, "one\n"))
            .on(
                testing::method("GET"),
                "/api/v1/repos/o/r/actions/jobs/12",
                Canned::json(200, r#"{"id":12,"status":"completed","conclusion":"failure"}"#),
            )
            .on(
                testing::method("GET"),
                "/api/v1/repos/o/r/actions/jobs/12/logs",
                Canned::text(200, "two\nthree\n"),
            );
        let (got, out, _) = follow(fake, &[job(11, "build"), job(12, "test")], "0", true).await;
        assert_eq!(got.unwrap(), Followed::Done);
        assert_eq!(out, "build\tone\ntest\ttwo\ntest\tthree\n");
    }

    /// A job that never starts: one note, then the deadline, with no real wait.
    #[tokio::test(start_paused = true)]
    async fn the_deadline_returns_timed_out() {
        let fake = FakeTransport::new().on(testing::method("GET"), JOB_11, status("queued")).on(
            testing::method("GET"),
            LOG_11,
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let started = tokio::time::Instant::now();
        let (got, out, notes) = follow(fake, &[job(11, "build")], "5s", true).await;
        assert_eq!(got.unwrap(), Followed::TimedOut);
        assert_eq!(out, "");
        assert_eq!(notes, ["build: waiting for it to start…"]);
        assert_eq!(started.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn stamps_are_stripped_unless_kept() {
        let log = "2026-09-10T12:00:00.0000000Z hello\n";
        let fake = || {
            FakeTransport::new().on(testing::method("GET"), JOB_11, status("completed")).on(
                testing::method("GET"),
                LOG_11,
                Canned::text(200, log),
            )
        };
        assert_eq!(follow(fake(), &[job(11, "b")], "0", false).await.1, "hello\n");
        assert_eq!(follow(fake(), &[job(11, "b")], "0", true).await.1, log);
    }

    /// Bug this prevents: the job finishing while its log read failed, and the follow returning
    /// with the last lines never printed. The log is read again until a read succeeds.
    #[tokio::test(start_paused = true)]
    async fn the_tail_after_the_job_finished_is_never_dropped() {
        let fake = FakeTransport::new()
            .on_sequence(
                testing::method("GET"),
                JOB_11,
                vec![status("in_progress"), status("completed")],
            )
            .on_sequence(
                testing::method("GET"),
                LOG_11,
                vec![
                    Canned::text(200, "a\n"),
                    Canned::json(502, r#"{"message":"bad gateway"}"#),
                    Canned::text(200, "a\nb\nlast"),
                ],
            );
        let (got, out, _) = follow(fake, &[job(11, "build")], "0", true).await;
        assert_eq!(got.unwrap(), Followed::Done);
        assert_eq!(out, "a\nb\nlast\n");
    }

    /// A job that ran and finished, as the server reports it.
    fn ran_and_finished() -> Canned {
        Canned::json(
            200,
            r#"{"id":11,"status":"completed","conclusion":"success","started_at":"2026-12-20T10:00:00Z"}"#,
        )
    }

    /// Bug this prevents: a job that ran, whose log was not readable yet on the first read after
    /// it finished (a 404 while it moves to storage), noted as "never started" with its whole log
    /// unprinted. The log is read again with the grace a vanished log gets.
    #[tokio::test(start_paused = true)]
    async fn a_finished_jobs_first_missing_log_is_read_again() {
        let missing = || {
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            )
        };
        let fake = FakeTransport::new()
            .on(testing::method("GET"), JOB_11, ran_and_finished())
            .on_sequence(
                testing::method("GET"),
                LOG_11,
                vec![missing(), missing(), Canned::text(200, "built\n")],
            );
        let (got, out, notes) = follow(fake, &[job(11, "build")], "0", true).await;
        assert_eq!(got.unwrap(), Followed::Done);
        assert_eq!(out, "built\n");
        assert!(notes.is_empty(), "{notes:?}");
    }

    /// A job that ran but whose log never became readable is not one that "never started".
    #[tokio::test(start_paused = true)]
    async fn a_job_that_ran_without_a_readable_log_does_not_read_as_never_started() {
        let fake = FakeTransport::new().on(testing::method("GET"), JOB_11, ran_and_finished()).on(
            testing::method("GET"),
            LOG_11,
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let (got, out, notes) = follow(fake, &[job(11, "build")], "0", true).await;
        assert_eq!(got.unwrap(), Followed::Done);
        assert_eq!(out, "");
        assert_eq!(notes, ["build: finished (success), but its log could not be read"]);
    }

    /// A job cancelled before a runner took it: nothing to print, and the note says why.
    #[tokio::test(start_paused = true)]
    async fn a_job_that_never_started_is_noted_and_skipped() {
        let fake = FakeTransport::new()
            .on(
                testing::method("GET"),
                JOB_11,
                Canned::json(200, r#"{"id":11,"status":"completed","conclusion":"cancelled"}"#),
            )
            .on(
                testing::method("GET"),
                LOG_11,
                Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            );
        let (got, out, notes) = follow(fake, &[job(11, "build")], "0", true).await;
        assert_eq!(got.unwrap(), Followed::Done);
        assert_eq!(out, "");
        assert_eq!(notes, ["build: never started (cancelled)"]);
    }
}
