//! How a user names an Actions run, and one of its jobs.
//!
//! # Two numbers, and a URL
//!
//! Every Actions run has two integers, and `gea run list` prints both: `ID` (the database row,
//! 6442) and `NUMBER` (the per-repository counter the web UI used to show, 3623). The API path
//! wants the id. Before this module, `gea run view 3623` was a bare 404 that never said "that is a
//! run number", and a pasted `…/actions/runs/6442` was rejected as "not a number" — the two most
//! natural things to type were both dead ends.
//!
//! So a run reference is one of three shapes, parsed by [`RunRef`]'s `FromStr` (which is what
//! clap's `value_parser!` uses):
//!
//! | you type | means |
//! | --- | --- |
//! | `6442` | an id — and, for a read-only command and only if no run has that id, the run whose number it is |
//! | `#3623` | explicitly the run number |
//! | `https://host/o/r/actions/runs/6442[/jobs/33898]` | the id in the URL (Gitea 1.27's `html_url` carries the id), and optionally a job by its id; never a number |
//!
//! The bare-number fallback is deliberately **one-way and loud**: the id is tried first, because
//! that is what every `gea` output prints and what the API means; the number is consulted only on
//! a 404, and when it is used a note says so. Guessing silently would be worse than the 404 it
//! replaces — an id and a number that are both valid name two *different* runs.
//!
//! Two places get no fallback at all, and the caller says which by passing [`Fallback`]:
//!
//! * **Commands that change something** (`run delete`, `run rerun`). A guess that reads the wrong
//!   run costs a confused look; a guess that deletes it costs the run. `gea run delete 6442 --yes`
//!   after 6442 is already gone must not go on to delete the unrelated run numbered #6442, so a
//!   404 there is the 404, with a hint to type `#6442` if the number was meant.
//! * **URLs**, always. The run segment of a Gitea URL is an id by construction, never a number,
//!   so a 404 for it means the run is gone — retrying it as a number could only find a stranger.
//!
//! # Jobs, by name
//!
//! `--job` used to take only a numeric job id, which nobody knows. A [`JobRef`] is an id when it
//! is all digits and a name otherwise. Names follow the rule `gea milestone` and `gea project`
//! already set (see `docs/porcelain-conventions.md`): an exact match wins, a unique substring is
//! accepted, and an **ambiguous** name is refused with the candidates listed — never guessed,
//! because a matrix build's `build (linux)` and `build (macos)` are both "build".

use std::ops::ControlFlow;
use std::str::FromStr;

use gitea_client::{Api, query};
use gitea_core::context::RepoContext;
use gitea_core::error::{Error, ErrorKind, Result};
use gitea_core::types::ids::{JobId, RunId, RunNumber};
use gitea_core::types::{InstanceUrl, OnInstance, RepoSlug};
use gitea_model::{ActionWorkflowJob, ActionWorkflowRun};

use crate::args::Refusal;
use crate::cmd::run::int;
use crate::cmd::support;
use crate::cmd::support::resolve::{Matching, Miss, pick};
use crate::output::table::defang_line;

/// The accepted forms, as one clause. Shared by the parse error and the not-found hint, so the
/// two cannot come to describe different syntaxes.
pub(crate) const RUN_FORMS: &str =
    "expected a run id (`6442`), a run number (`#3623`), or a run URL";

/// How many pages of runs a run-number lookup reads before giving up.
///
/// There is no server-side `run_number` filter, so finding `#N` means paging the runs newest
/// first. The scan stops early as soon as a page's oldest run is numbered below `N` (numbers are
/// monotonic per repository, so `N` cannot be further back), which makes the cap matter only for
/// a run that is very old — and for those the id, which costs no scan at all, is the better
/// handle. The cap turns "read the repository's entire history" into a message saying so.
const NUMBER_SCAN_PAGES: i32 = 20;

/// Runs per page during a run-number scan. Gitea clamps `limit` to `max_response_items`
/// (default 50) without saying so; the scan reads whatever each page holds, so a clamp only
/// costs extra pages and never a wrong answer.
const NUMBER_SCAN_PAGE_SIZE: i32 = 50;

/// A run, as the user named it. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunRef {
    /// `6442`: an id, falling back to the run number on a 404 when [`Fallback::ToNumber`].
    Bare(RunId),
    /// `#3623`: explicitly the per-repository run number.
    Number(RunNumber),
    /// A run's web URL, whose run segment is an id and only an id: it never falls back to a
    /// run number. Its repository is **not** used to switch repository (`-R` does that): it
    /// must be the one the command resolved, and its instance the one the command talks to,
    /// which [`InstanceUrl::on`] checks before the ids can be read.
    Url(InstanceUrl<RunPage>),
}

/// What a run URL names after its repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunPage {
    /// The run segment of the URL.
    pub run: RunId,
    /// `…/jobs/<n>`: the job with that **id**. Gitea 1.27 puts the job's id there, not its
    /// position (measured: a run whose jobs are ids 3 and 4 links them as `jobs/3` and
    /// `jobs/4`), and so do the `target_url`s of the commit statuses Actions posts.
    pub job: Option<JobId>,
}

impl RunRef {
    /// The URL's job id, when the reference was a job URL in `here`; see [`RunRef::url_page`].
    pub(crate) fn url_job(&self, here: &RepoContext) -> Result<Option<JobId>> {
        Ok(self.url_page(here)?.and_then(|page| page.job))
    }

    /// What the URL names, when the reference is one: provided it is a run of `here`'s
    /// repository on `here`'s instance. A URL naming another instance or another repository is
    /// a usage error, before any request: acting on the run with its id in the repository the
    /// command resolved instead would act on a run the URL is not about.
    pub(crate) fn url_page(&self, here: &RepoContext) -> Result<Option<RunPage>> {
        match self {
            RunRef::Url(url) => page_in(url, here).map(Some),
            RunRef::Bare(_) | RunRef::Number(_) => Ok(None),
        }
    }
}

impl std::fmt::Display for RunRef {
    /// The reference as the user could type it back — what an error or a hint should quote.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunRef::Bare(id) => write!(f, "{id}"),
            RunRef::Number(n) => write!(f, "#{n}"),
            RunRef::Url(url) => write!(f, "{url}"),
        }
    }
}

impl crate::args::NamesATarget for RunRef {
    fn named_host(&self) -> Option<String> {
        match self {
            Self::Url(url) => url.site().map(str::to_owned),
            Self::Bare(_) | Self::Number(_) => None,
        }
    }
}

impl FromStr for RunRef {
    type Err = Refusal;

    /// The refusal names every accepted form, which is the fix for the old "is not a number".
    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        let s = raw.trim();
        if let Some(n) = s.strip_prefix('#') {
            return positive(n)
                .map(|n| RunRef::Number(RunNumber::new(n)))
                .ok_or_else(|| reject(raw));
        }
        if let Some(n) = positive(s) {
            return Ok(RunRef::Bare(RunId::new(n)));
        }
        if let Some(url) = parse_run_url(s) {
            return Ok(RunRef::Url(url));
        }
        Err(reject(raw))
    }
}

fn reject(raw: &str) -> Refusal {
    Refusal::new(format!("{:?} is not a run: {RUN_FORMS}", gitea_core::http::redact::typed(raw)))
}

/// A strictly positive decimal integer, and nothing else — no sign, no whitespace, no `0x`.
///
/// Stricter than `str::parse::<i64>`, which accepts `+42`: a run reference that parses in a way
/// the user cannot predict is a reference to the wrong run.
fn positive(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok().filter(|n| *n > 0)
}

/// `https://host[/subpath]/owner/name/actions/runs/6442[/jobs/33898|/attempts/3][/][?…][#…]`,
/// or the same without scheme and host (`/owner/name/actions/runs/6442/jobs/33898`).
///
/// The path-only form is not a nicety: it is what Gitea 1.27 puts in the `target_url` of every
/// commit status its Actions post, so a parser that insisted on `://` recognised no real check
/// as an Actions run, and `gea pr checks` never pointed at `gea ci`. Anything after the
/// recognised segments is ignored rather than refused, so a link copied from a deeper page still
/// names its run.
pub(crate) fn parse_run_url(raw: &str) -> Option<InstanceUrl<RunPage>> {
    InstanceUrl::parse(raw, &["actions/runs"], |rest| {
        let mut segs = rest.split('/').filter(|s| !s.is_empty());
        let run = RunId::new(positive(segs.next()?)?);
        let job = match segs.next() {
            Some("jobs") => Some(JobId::new(positive(segs.next()?)?)),
            _ => None,
        };
        Some(RunPage { run, job })
    })
}

/// What `url` names, provided it is a run of `here`'s repository on `here`'s instance; see
/// [`RunRef::url_page`].
pub(crate) fn page_in(url: &InstanceUrl<RunPage>, here: &RepoContext) -> Result<RunPage> {
    let OnInstance { slug: named, page, .. } = url.clone().on(&here.host)?;
    if !named.same_repo(&here.slug) {
        return Err(support::usage(format!(
            "{url} is a run of {named}, but this command is working in {} (from {}); they must \
             agree: pass -R {named} to act on the URL's run",
            here.slug, here.source
        )));
    }
    Ok(page)
}

/// Whether a bare number that is not a run id may be retried as a run number. See the module
/// docs for why the answer differs by command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fallback {
    /// Read-only commands (`view`, `logs`, `watch`, `jobs`, `artifacts`): a bare id that 404s is
    /// retried as `#N`, loudly. The worst a wrong guess does is show the wrong run, and the note
    /// says which one it showed.
    ToNumber,
    /// Commands that change something (`delete`, `rerun`): a bare id that 404s is the 404. The
    /// user can still name a number, by typing `#N`.
    Never,
}

/// Turn a [`RunRef`] into the run it names, in `slug`.
///
/// * [`RunRef::Bare`]: `GET …/actions/runs/{n}`. With [`Fallback::ToNumber`], on a 404 **only**,
///   the run whose `run_number` is `n` is used instead, with one note on stderr saying so; if
///   there is none, the original 404 is returned after a note naming both forms. With
///   [`Fallback::Never`] the 404 is returned as it is, after a note suggesting `#n`. Any other
///   error — a 403, a 5xx, a network failure — propagates unchanged in either mode: it says
///   nothing about whether `n` was the wrong kind of number, and retrying it as one would only
///   hide it.
/// * [`RunRef::Url`]: `GET …/actions/runs/{n}` and nothing else, whatever `fallback` says — the
///   segment is an id. A usage error, before any request, when the URL names a different
///   repository or a different instance from `here`'s.
/// * [`RunRef::Number`]: the run with that number, or `ResourceNotFound`.
///
/// The notes go through `support::warn` (stderr, always): a script that typed one thing and got
/// another run, or a 404 it could have avoided, needs to be told even with nobody watching.
pub(crate) async fn resolve_run(
    api: &Api,
    here: &RepoContext,
    r: &RunRef,
    fallback: Fallback,
) -> Result<ActionWorkflowRun> {
    let slug = &here.slug;
    let id = match r {
        RunRef::Number(n) => {
            return run_by_number(api, slug, *n).await?.ok_or_else(|| number_not_found(slug, *n));
        }
        RunRef::Bare(id) => *id,
        RunRef::Url(url) => {
            // One client speaks to one host, about one repository: a run URL on another
            // instance, or of another repository, is refused rather than its id looked up here.
            let page = page_in(url, here)?;
            return api.run().view(&slug.owner, &slug.name, int(page.run.get())?).await;
        }
    };

    let miss = match api.run().view(&slug.owner, &slug.name, int(id.get())?).await {
        Ok(run) => return Ok(run),
        Err(e) if e.answered_not_found() => e,
        Err(e) => return Err(e),
    };
    if fallback == Fallback::Never {
        support::warn(&format!("note: no run has id {id}; if {id} is a run number, pass #{id}"));
        return Err(miss);
    }
    // A failed scan is not reported in place of the 404: the 404 is the answer to what was
    // asked, and the scan was only ever a courtesy on top of it. The same digits, read as the
    // other kind of number.
    if let Ok(Some(run)) = run_by_number(api, slug, RunNumber::new(id.get())).await {
        support::warn(&format!("note: no run has id {id}; using run #{id} (id {})", run.id));
        return Ok(run);
    }
    support::warn(&format!(
        "note: {slug} has no run with id {id} and no run numbered #{id}. `gea run list` \
             prints both: pass an ID as it is, or a NUMBER as #N."
    ));
    Err(miss)
}

fn number_not_found(slug: &RepoSlug, n: RunNumber) -> Error {
    support::not_found(gitea_core::error::Resource::WorkflowRun, format!("#{n}"), slug)
}

/// The run numbered `n`, scanning newest first. `Ok(None)` when it provably does not exist.
///
/// Stops at the first of: a match; a page whose oldest run is numbered below `n` (it would have
/// been on this page or an earlier one); an empty page or the collection's end. Past
/// [`NUMBER_SCAN_PAGES`] it fails with a usage error suggesting the id, rather than reading the
/// whole history of a busy repository one page at a time.
async fn run_by_number(
    api: &Api,
    slug: &RepoSlug,
    n: RunNumber,
) -> Result<Option<ActionWorkflowRun>> {
    let mut found = None;
    let walked = support::envelope(
        Some(NUMBER_SCAN_PAGES),
        async |page| {
            let q = query::GetWorkflowRunsQuery {
                page: Some(page),
                limit: Some(NUMBER_SCAN_PAGE_SIZE),
                ..Default::default()
            };
            let resp = api.run().list(&slug.owner, &slug.name, &q).await?;
            Ok((resp.workflow_runs, resp.total_count))
        },
        |runs| {
            let oldest = runs.iter().map(|r| r.run_number).min();
            found = runs.into_iter().find(|r| r.run_number == n.get());
            if found.is_some() || oldest.is_some_and(|o| o < n.get()) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    )
    .await?;
    if walked != support::Walked::Capped {
        return Ok(found);
    }
    Err(support::usage(format!(
        "run #{n} is not among the newest {} runs of {slug}, and finding a run number means \
         reading them one page at a time; pass the run's id instead (the ID column of \
         `gea run list`, or the number in the run's URL)",
        i64::from(NUMBER_SCAN_PAGES) * i64::from(NUMBER_SCAN_PAGE_SIZE)
    )))
}

// --------------------------------------------------------------------------------------- jobs

/// A job, as the user named it: `--job 33898` or `--job "Fast Checks"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobRef {
    /// All digits: a job id.
    Id(JobId),
    /// Anything else: matched against job names, see [`pick_job`].
    Name(String),
}

impl std::fmt::Display for JobRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JobRef::Id(n) => write!(f, "{n}"),
            JobRef::Name(s) => write!(f, "{s:?}"),
        }
    }
}

impl FromStr for JobRef {
    type Err = Refusal;

    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(Refusal::new("expected a job id (`33898`) or a job name (`build`)"));
        }
        if s.bytes().all(|b| b.is_ascii_digit()) {
            return s
                .parse::<i64>()
                .map(|id| JobRef::Id(JobId::new(id)))
                .map_err(|_| Refusal::new(format!("{s} is not a job id")));
        }
        Ok(JobRef::Name(s.to_owned()))
    }
}

/// The job of `jobs` that `r` names. See [`pick_job`] for the rules.
pub(crate) fn resolve_job<'a>(
    jobs: &'a [ActionWorkflowJob],
    r: &JobRef,
) -> Result<&'a ActionWorkflowJob> {
    pick_job(jobs, 1, |j| j, |j| format!("{} (id {})", defang_line(&j.name), j.id), r)
}

/// [`resolve_job`] over any list that carries jobs — one run's, or several runs' at once.
///
/// Generic so that `gea ci logs --job`, which matches across every run of a commit, applies the
/// same rules and describes its candidates with their workflow (`ci.yml / build (id 11)`)
/// without a second copy of the matching:
///
/// * [`JobRef::Id`]: the job with that id.
/// * [`JobRef::Name`]: [`Matching::IgnoreCaseThenUniqueSubstring`] — a case-insensitive
///   **exact** name match wins; otherwise a unique case-insensitive **substring** match. More
///   than one match at either stage is a usage error listing every candidate, because picking
///   one would be a guess.
///
/// Not found is `ResourceNotFound` (exit 5), listing what *is* there so the next attempt does not
/// need a separate `gea run jobs`; `runs` is how many runs the candidates come from, which the
/// listing names.
pub(crate) fn pick_job<'a, T>(
    candidates: &'a [T],
    runs: usize,
    job_of: impl Fn(&T) -> &ActionWorkflowJob,
    describe: impl Fn(&T) -> String,
    r: &JobRef,
) -> Result<&'a T> {
    let name = match r {
        // Job ids are global, so at most one candidate carries it.
        JobRef::Id(id) => {
            return candidates.iter().find(|c| job_of(c).id == *id).ok_or_else(|| {
                job_not_found(&r.to_string(), candidates.iter().map(&describe).collect(), runs)
            });
        }
        JobRef::Name(name) => name,
    };
    let rule = Matching::IgnoreCaseThenUniqueSubstring;
    pick(candidates, name, |c| job_of(c).name.as_str(), rule).map_err(|miss| match miss {
        Miss::None { .. } => {
            job_not_found(&r.to_string(), candidates.iter().map(&describe).collect(), runs)
        }
        Miss::Ambiguous { hits } => support::usage(format!(
            "job name {r} matches {} jobs: {}; pass the id to choose one",
            hits.len(),
            hits.iter().map(|c| describe(c)).collect::<Vec<_>>().join(", ")
        )),
    })
}

/// The id is what was asked for, a name the headline can show as one; the jobs there are, in
/// the one run or the `runs` searched, is the hint.
fn job_not_found(what: &str, have: Vec<String>, runs: usize) -> Error {
    let hint = match (have.is_empty(), runs) {
        (true, 0 | 1) => "the run has no jobs yet".to_owned(),
        (true, n) => format!("the {n} runs searched have no jobs yet"),
        (false, 0 | 1) => format!("the jobs are: {}", have.join(", ")),
        (false, n) => format!("the jobs in the {n} runs searched are: {}", have.join(", ")),
    };
    Error::new(ErrorKind::ResourceNotFound {
        kind: gitea_core::error::Resource::Other("job"),
        id: what.to_owned(),
        slug: None,
        org: None,
        // Discovered locally: the job listing succeeded and nothing in it matched.
        server_message: None,
    })
    .with_hint(hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitea_core::config::HostKey;

    /// Bug this prevents: the headline quoting prose as if it were a name, `there is no job
    /// "build (the jobs are: test, lint)"`. The id is what was asked for; the jobs there are
    /// is the hint.
    #[test]
    fn a_missing_job_is_named_as_asked_and_the_jobs_are_a_hint() {
        let e = job_not_found("build", vec!["test".into(), "lint".into()], 1);
        let ErrorKind::ResourceNotFound { id, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(id, "build");
        let text = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(text.starts_with("error: there is no job build\n"), "{text}");
        assert!(text.contains("the jobs are: test, lint"), "{text}");
        let e = job_not_found("build", Vec::new(), 1);
        assert_eq!(e.ctx.hint.as_deref(), Some("the run has no jobs yet"));
        let e = job_not_found("build", Vec::new(), 3);
        assert_eq!(e.ctx.hint.as_deref(), Some("the 3 runs searched have no jobs yet"));
    }
    use crate::cmd::support::testing::{self, on, on_fn};
    use gitea_core::http::transport::Canned;
    use std::sync::Arc;

    fn slug() -> RepoSlug {
        RepoSlug::new("o", "r")
    }

    /// `o/r` on `git.example.org`, where the command is working.
    fn here() -> RepoContext {
        testing::here("o", "r")
    }

    /// What a run URL names, checked against `host`.
    fn url_on(raw: &str, host: &str) -> Result<(RepoSlug, RunPage)> {
        let url = parse_run_url(raw).expect("a run URL");
        let url = url.on(&HostKey::parse(host).expect("a host"))?;
        Ok((url.slug, url.page))
    }

    #[test]
    fn every_run_reference_form_parses() {
        let url = |run, job: Option<i64>| (RunId::new(run), job.map(JobId::new));
        let cases: &[(&str, RunRef)] = &[
            ("6442", RunRef::Bare(RunId::new(6442))),
            (" 6442 ", RunRef::Bare(RunId::new(6442))),
            ("#3623", RunRef::Number(RunNumber::new(3623))),
        ];
        let urls = [
            ("https://git.example.org/o/r/actions/runs/6442", url(6442, None)),
            ("https://git.example.org/o/r/actions/runs/6442/", url(6442, None)),
            ("https://git.example.org/o/r/actions/runs/6442/jobs/33898", url(6442, Some(33898))),
            ("https://git.example.org/o/r/actions/runs/6442/jobs/33898/", url(6442, Some(33898))),
            // The path-only form Gitea puts in an Actions commit status's `target_url`.
            ("/o/r/actions/runs/6442/jobs/12", url(6442, Some(12))),
            ("https://git.example.org/o/r/actions/runs/6442/attempts/3", url(6442, None)),
            ("https://git.example.org/o/r/actions/runs/6442?tab=logs", url(6442, None)),
            ("https://git.example.org/o/r/actions/runs/6442/jobs/1#L12", url(6442, Some(1))),
            // A subpath install: the prefix is not part of the slug.
            ("https://example.org/gitea/o/r/actions/runs/6442", url(6442, None)),
        ];
        let host = |raw: &str| {
            if raw.contains("/gitea/") { "example.org/gitea" } else { "git.example.org" }
        };
        for (raw, want) in cases {
            assert_eq!(raw.parse::<RunRef>().as_ref(), Ok(want), "{raw}");
        }
        for (raw, (run, job)) in urls {
            let Ok(RunRef::Url(url)) = raw.parse::<RunRef>() else { panic!("{raw} is a URL") };
            assert_eq!(url.as_str(), raw.trim(), "{raw}");
            let url = url.on(&HostKey::parse(host(raw)).expect("a host")).expect(raw);
            assert_eq!((url.slug, url.page), (slug(), RunPage { run, job }), "{raw}");
        }
    }

    /// Bug this prevents: the old "is not a number", which never said what *would* be accepted.
    #[test]
    fn a_rejected_run_reference_names_every_accepted_form() {
        for raw in [
            "",
            "#",
            "0",
            "#0",
            "-5",
            "+5",
            "abc",
            "#x",
            "6442x",
            "https://git.example.org/o/r/actions/runs",
            "https://git.example.org/o/r/actions/runs/abc",
            "https://git.example.org/o/r/pulls/4",
            "https://git.example.org/o/r/actions/runs/6442/jobs/x",
            "https://git.example.org/o/r/actions/runs/6442/jobs/0",
            "o/r/actions/runs/6442",
        ] {
            let err = raw.parse::<RunRef>().expect_err(raw);
            assert!(err.to_string().contains(RUN_FORMS), "{raw}: {err}");
        }
    }

    #[test]
    fn a_run_reference_prints_as_it_would_be_typed() {
        assert_eq!(RunRef::Bare(RunId::new(6442)).to_string(), "6442");
        assert_eq!(RunRef::Number(RunNumber::new(3623)).to_string(), "#3623");
        // A URL prints as the URL: its ids mean nothing until its instance is checked.
        let u: RunRef = "https://h/o/r/actions/runs/7/jobs/1".parse().unwrap();
        assert_eq!(u.to_string(), "https://h/o/r/actions/runs/7/jobs/1");
    }

    /// For `pr checks`: a check's `target_url` is a run only when it really is an Actions run.
    #[test]
    fn a_run_is_read_out_of_a_check_url_and_nothing_else_is() {
        let run = |raw: &str| {
            parse_run_url(raw)
                .map(|u| u.on(&HostKey::parse("h").expect("a host")))
                .map(|u| u.expect("on h").page.run.get())
        };
        assert_eq!(run("https://h/o/r/actions/runs/6442/jobs/1"), Some(6442));
        // Gitea 1.27 posts Actions statuses with a path-only `target_url`. Bug this prevents:
        // `gea pr checks` treating every real Actions check as external CI, and so never
        // printing its `next: gea ci …` hint (found by the live suite, not by a fixture).
        assert_eq!(run("/o/r/actions/runs/6/jobs/12"), Some(6));
        assert_eq!(run("/gitea/o/r/actions/runs/6"), Some(6));
        assert_eq!(run("https://ci.example.org/builds/6442"), None);
        assert_eq!(run(""), None);
        let (named, _) = url_on("https://h/them/proj/actions/runs/9", "h").expect("on h");
        assert_eq!(named, RepoSlug::new("them", "proj"));
    }

    /// Bug this prevents: a URL copied from `https://h/Them/Proj/…` warning that it names a
    /// different repository from the `them/proj` the command resolved — Gitea treats the two as
    /// one.
    #[test]
    fn job_references_are_ids_when_all_digits_and_names_otherwise() {
        assert_eq!("33898".parse::<JobRef>(), Ok(JobRef::Id(JobId::new(33898))));
        assert_eq!("Fast Checks".parse::<JobRef>(), Ok(JobRef::Name("Fast Checks".into())));
        assert_eq!("build-2".parse::<JobRef>(), Ok(JobRef::Name("build-2".into())));
        assert!("".parse::<JobRef>().is_err());
        assert!("   ".parse::<JobRef>().is_err());
        assert!("99999999999999999999".parse::<JobRef>().is_err());
    }

    // ------------------------------------------------------------------------- resolve_run

    const RUN_6442: &str = r#"{"id":6442,"run_number":3623,"path":"ci.yml@refs/heads/main"}"#;

    #[tokio::test]
    async fn a_bare_id_that_exists_is_one_request() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/6442",
            Canned::json(200, RUN_6442),
        ));
        let run = resolve_run(
            &testing::api(fake.clone()),
            &here(),
            &RunRef::Bare(RunId::new(6442)),
            Fallback::ToNumber,
        )
        .await
        .unwrap();
        assert_eq!(run.id.get(), 6442);
        assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
    }

    /// The reported bug: `gea run view 3623` with the NUMBER column's value was a bare 404.
    #[tokio::test]
    async fn a_bare_number_that_is_no_id_falls_back_to_the_run_number() {
        let fake = Arc::new(on(
            on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/actions/runs/3623",
                Canned::json(
                    404,
                    r#"{"message":"run not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            ),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(
                200,
                format!(
                    r#"{{"total_count":2,"workflow_runs":[{{"id":6443,"run_number":3624}},{RUN_6442}]}}"#
                ),
            ),
        ));
        let run = resolve_run(
            &testing::api(fake.clone()),
            &here(),
            &RunRef::Bare(RunId::new(3623)),
            Fallback::ToNumber,
        )
        .await
        .unwrap();
        assert_eq!((run.id.get(), run.run_number), (6442, 3623));
        assert_eq!(fake.call_count(), 2, "{:?}", fake.calls());
    }

    /// Neither an id nor a number: the 404 that came back is the one returned, unchanged — not
    /// a "run #N not found" that hides the id lookup having happened at all.
    #[tokio::test]
    async fn a_bare_number_that_is_neither_returns_the_original_404() {
        let fake = Arc::new(on(
            on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/actions/runs/99",
                Canned::json(
                    404,
                    r#"{"message":"run not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            ),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(200, format!(r#"{{"total_count":1,"workflow_runs":[{RUN_6442}]}}"#)),
        ));
        let err = resolve_run(
            &testing::api(fake),
            &here(),
            &RunRef::Bare(RunId::new(99)),
            Fallback::ToNumber,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err:?}");
        assert!(
            err.ctx.path.as_deref().is_some_and(|p| p.ends_with("/actions/runs/99")),
            "{err:?}"
        );
    }

    /// Bug this prevents: a 403 or a 5xx being "retried" as a run number, so a permissions
    /// problem surfaces as a confusing "no run numbered #N".
    #[tokio::test]
    async fn a_non_404_error_is_not_retried_as_a_run_number() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/6442",
            Canned::json(403, r#"{"message":"no"}"#),
        ));
        let err = resolve_run(
            &testing::api(fake.clone()),
            &here(),
            &RunRef::Bare(RunId::new(6442)),
            Fallback::ToNumber,
        )
        .await
        .unwrap_err();
        assert_ne!(err.exit_code(), 5, "{err:?}");
        assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
    }

    /// Numbers are monotonic per repository, so once a page's oldest run is numbered below the
    /// one wanted, it is not further back. Bug this prevents: `#N` for a missing number reading
    /// all twenty pages of a busy repository.
    #[tokio::test]
    async fn a_run_number_scan_stops_once_the_numbers_go_below_it() {
        let fake = Arc::new(on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            |c| {
                let page: i64 = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                // Page 1: 120, 119; page 2: 118, 117 ... — 500 runs in all.
                let top = 122 - 2 * page;
                Canned::json(
                    200,
                    format!(
                        r#"{{"total_count":500,"workflow_runs":[{{"id":{a},"run_number":{a}}},{{"id":{b},"run_number":{b}}}]}}"#,
                        a = top,
                        b = top - 1
                    ),
                )
            },
        ));
        let api = testing::api(fake.clone());

        let run =
            resolve_run(&api, &here(), &RunRef::Number(RunNumber::new(117)), Fallback::ToNumber)
                .await
                .unwrap();
        assert_eq!(run.run_number, 117);
        assert_eq!(
            testing::page_requests(&fake, "/api/v1/repos/o/r/actions/runs"),
            ["page=1 limit=50", "page=2 limit=50"],
            "stops at the match"
        );

        // Newer than any run: the very first page is already below it, so that page is the
        // whole scan.
        let before = fake.call_count();
        let err =
            resolve_run(&api, &here(), &RunRef::Number(RunNumber::new(1000)), Fallback::ToNumber)
                .await
                .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        assert!(err.to_string().contains("#1000"), "{err}");
        assert_eq!(fake.call_count() - before, 1, "stopped after the first page");
        assert_eq!(
            testing::page_requests(&fake, "/api/v1/repos/o/r/actions/runs")[2..],
            ["page=1 limit=50"]
        );
    }

    /// The cap: a number older than twenty pages is a usage error pointing at the id, not a scan
    /// of the repository's entire history.
    #[tokio::test]
    async fn a_run_number_scan_gives_up_after_twenty_pages() {
        let fake = Arc::new(on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            |c| {
                let page: i64 = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let n = 100_000 - page;
                Canned::json(
                    200,
                    format!(
                        r#"{{"total_count":100000,"workflow_runs":[{{"id":{n},"run_number":{n}}}]}}"#
                    ),
                )
            },
        ));
        let err = resolve_run(
            &testing::api(fake.clone()),
            &here(),
            &RunRef::Number(RunNumber::new(5)),
            Fallback::ToNumber,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("pass the run's id"), "{err}");
        let pages: Vec<String> =
            (1..=NUMBER_SCAN_PAGES).map(|p| format!("page={p} limit=50")).collect();
        assert_eq!(testing::page_requests(&fake, "/api/v1/repos/o/r/actions/runs"), pages);
    }

    #[tokio::test]
    async fn a_run_url_is_looked_up_by_its_id() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs/6442",
            Canned::json(200, RUN_6442),
        ));
        let r: RunRef = "https://git.example.org/o/r/actions/runs/6442/jobs/1".parse().unwrap();
        let api = testing::api(fake.clone());
        let run = resolve_run(&api, &here(), &r, Fallback::ToNumber).await.unwrap();
        assert_eq!(run.id.get(), 6442);
        // Of another repository: refused, and nothing asked.
        let r: RunRef =
            "https://git.example.org/other/repo/actions/runs/6442/jobs/1".parse().unwrap();
        let calls = fake.call_count();
        assert!(resolve_run(&api, &here(), &r, Fallback::ToNumber).await.is_err());
        assert_eq!(fake.call_count(), calls);
    }

    /// Bug this prevents: a run URL on another instance read as the run with that id in this
    /// instance's repository, which is some other run, and then rerun or deleted. Refused before
    /// any request, and so is the job a URL on another instance names.
    #[tokio::test]
    async fn a_run_url_on_another_instance_is_refused_before_any_request() {
        let fake = Arc::new(testing::transport());
        for raw in [
            "https://other.example/o/r/actions/runs/6442",
            "//other.example/o/r/actions/runs/6442",
            "https://git.example.org:3000/o/r/actions/runs/6442",
            "https://git.example.org/sub/o/r/actions/runs/6442",
        ] {
            let r: RunRef = raw.parse().unwrap();
            for fallback in [Fallback::ToNumber, Fallback::Never] {
                let err = resolve_run(&testing::api(fake.clone()), &here(), &r, fallback)
                    .await
                    .unwrap_err();
                assert_eq!(err.exit_code(), 2, "{raw}: {err}");
                assert!(err.to_string().contains("add --host"), "{raw}: {err}");
            }
            assert!(r.url_job(&here()).is_err(), "{raw}");
        }
        assert_eq!(fake.call_count(), 0, "{:?}", fake.calls());
        // The same instance, spelled with its default port and another letter case, is this one.
        assert!(
            url_on("https://GIT.example.org:443/o/r/actions/runs/1", "git.example.org").is_ok()
        );
    }

    /// A 404 for `id`, and a run list in which a *different* run is numbered `id` — the trap the
    /// fallback can walk into.
    fn id_missing_but_number_exists(id: i64) -> Arc<gitea_core::http::FakeTransport> {
        Arc::new(on(
            on(
                testing::transport(),
                "GET",
                &format!("/api/v1/repos/o/r/actions/runs/{id}"),
                Canned::json(
                    404,
                    r#"{"message":"run not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            ),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            Canned::json(
                200,
                format!(r#"{{"total_count":1,"workflow_runs":[{{"id":9001,"run_number":{id}}}]}}"#),
            ),
        ))
    }

    /// The bug this prevents is `gea run delete 6442 --yes`, run a second time after 6442 is
    /// gone, deleting the unrelated run numbered #6442. Without the fallback the 404 is the
    /// answer, and the run list is never even read.
    #[tokio::test]
    async fn without_the_fallback_a_missing_bare_id_is_the_original_404() {
        let fake = id_missing_but_number_exists(6442);
        let err = resolve_run(
            &testing::api(fake.clone()),
            &here(),
            &RunRef::Bare(RunId::new(6442)),
            Fallback::Never,
        )
        .await
        .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err:?}");
        assert!(
            err.ctx.path.as_deref().is_some_and(|p| p.ends_with("/actions/runs/6442")),
            "{err:?}"
        );
        assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
    }

    /// `#N` is explicit, so it still reaches a run by number where a bare id no longer does.
    #[tokio::test]
    async fn without_the_fallback_an_explicit_number_still_resolves() {
        let fake = id_missing_but_number_exists(6442);
        let run = resolve_run(
            &testing::api(fake),
            &here(),
            &RunRef::Number(RunNumber::new(6442)),
            Fallback::Never,
        )
        .await
        .unwrap();
        assert_eq!(run.id.get(), 9001);
    }

    /// A URL's run segment is an id by construction. Bug this prevents: a pasted link to a run
    /// that has since been deleted resolving to whichever other run happens to carry that
    /// number — even in a read-only command, where the fallback is otherwise on.
    #[tokio::test]
    async fn a_run_url_never_falls_back_to_a_run_number() {
        let fake = id_missing_but_number_exists(6442);
        let r: RunRef = "https://git.example.org/o/r/actions/runs/6442".parse().unwrap();
        let err = resolve_run(&testing::api(fake.clone()), &here(), &r, Fallback::ToNumber)
            .await
            .unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err:?}");
        assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
    }

    // ------------------------------------------------------------------------- resolve_job

    fn job(id: i64, name: &str) -> ActionWorkflowJob {
        ActionWorkflowJob { id: JobId::new(id), name: name.into(), ..Default::default() }
    }

    fn jobs() -> Vec<ActionWorkflowJob> {
        vec![
            job(11, "build"),
            job(12, "build (linux)"),
            job(13, "build (macos)"),
            job(14, "Fast Checks (fmt + static lints)"),
        ]
    }

    /// `build` is both an exact name and a substring of two others. Bug this prevents: the
    /// exact match being refused as ambiguous, which would make a job literally called `build`
    /// unreachable by name.
    #[test]
    fn an_exact_name_beats_substring_matches() {
        let jobs = jobs();
        let name = |s: &str| JobRef::Name(s.into());
        assert_eq!(resolve_job(&jobs, &name("BUILD")).unwrap().id.get(), 11);
        assert_eq!(resolve_job(&jobs, &name("fast checks")).unwrap().id.get(), 14);
        assert_eq!(resolve_job(&jobs, &name("macos")).unwrap().id.get(), 13);
        assert_eq!(resolve_job(&jobs, &JobRef::Id(JobId::new(12))).unwrap().name, "build (linux)");
    }

    /// Never guess: `build (` matches two jobs, and the refusal lists both with their ids.
    #[test]
    fn an_ambiguous_name_is_refused_with_the_candidates() {
        let err = resolve_job(&jobs(), &JobRef::Name("build (".into())).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        let msg = err.to_string();
        assert!(msg.contains("build (linux) (id 12)"), "{msg}");
        assert!(msg.contains("build (macos) (id 13)"), "{msg}");
        assert!(msg.contains("pass the id to choose one"), "{msg}");
    }

    #[test]
    fn a_missing_job_is_not_found_and_lists_what_is_there() {
        for r in [JobRef::Id(JobId::new(99)), JobRef::Name("deploy".into())] {
            let err = resolve_job(&jobs(), &r).unwrap_err();
            assert_eq!(err.exit_code(), 5, "{err}");
            let hint = err.ctx.hint.as_deref().unwrap_or_default();
            assert!(hint.contains("Fast Checks (fmt + static lints) (id 14)"), "{hint}");
        }
    }

    /// The candidates' description is the caller's, which is what lets `gea ci logs` label them
    /// with their workflow.
    #[test]
    fn candidates_are_described_by_the_caller() {
        let pairs = [("ci.yml", job(1, "lint")), ("release.yml", job(2, "lint"))];
        let err = pick_job(
            &pairs,
            2,
            |p| &p.1,
            |p| format!("{} / {} (id {})", p.0, p.1.name, p.1.id),
            &JobRef::Name("lint".into()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("release.yml / lint (id 2)"), "{err}");
    }

    /// Bug this prevents: a pasted job URL acting on the wrong job. Gitea 1.27 links a job as
    /// `…/jobs/<job id>` (measured against a live instance: jobs 3 and 4 of a run are `jobs/3` and
    /// `jobs/4`), so the segment is an id, and treating it as a position picked a different job
    /// or none at all.
    #[test]
    fn a_url_job_segment_is_a_job_id() {
        let u: RunRef = "https://git.example.org/o/r/actions/runs/7/jobs/13".parse().unwrap();
        let h = here();
        assert_eq!(u.url_job(&h).unwrap(), Some(JobId::new(13)));
        let jobs = jobs();
        assert_eq!(
            resolve_job(&jobs, &JobRef::Id(u.url_job(&h).unwrap().unwrap())).unwrap().name,
            "build (macos)"
        );
    }

    /// Bug this prevents: a run URL of `x/y` acting on the run with that id in the repository the
    /// command resolved from the checkout (`run delete URL` deleting there). The URL and the
    /// repository must agree, or nothing is asked.
    #[test]
    fn a_run_url_of_another_repository_is_refused() {
        let u: RunRef = "https://git.example.org/x/y/actions/runs/7/jobs/13".parse().unwrap();
        for e in [u.url_job(&here()).unwrap_err(), u.url_page(&here()).unwrap_err()] {
            assert_eq!(e.exit_code(), 2);
            let e = e.to_string();
            assert!(e.contains("x/y") && e.contains("o/r") && e.contains("-R x/y"), "{e}");
        }
        let same: RunRef = "https://git.example.org/O/R/actions/runs/7".parse().unwrap();
        assert_eq!(same.url_page(&here()).unwrap().map(|p| p.run), Some(RunId::new(7)));
    }
}
