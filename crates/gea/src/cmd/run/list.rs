//! `gea run list`.

use crate::output::table::Cell;
use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_core::types::{CommitSha, RepoSlug, Timestamp};
use gitea_model::ActionWorkflowRun;

use super::*;
use crate::args::{ActionsOutcome, EndBound, RunStatusFilter, TimeBound};
use crate::cmd::ci::target::Target;
use crate::cmd::commit::target;
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::resolve;
use crate::cmd::support::{Emit, Scan, Scanned, Shown, Window};
use crate::cmd::workflow;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// How many runs a client-side filter (`--since`, `--until`, several `--status`) reads before it
/// gives up and says so. Gitea keeps every run, and a repository with a busy CI has tens of
/// thousands: an unbounded scan for a window that matches nothing would read all of them.
const MAX_SCAN: usize = 5000;

/// `run list`'s filters, resolved: what the server is asked for, and what the client checks.
#[derive(Debug, Default)]
pub(super) struct Filter {
    /// The workflow file, for the per-workflow route.
    pub(super) workflow: Option<String>,
    /// Every `--status`. One is the server's `status`; several are matched here.
    pub(super) statuses: Vec<RunStatusFilter>,
    pub(super) event: Option<String>,
    pub(super) branch: Option<String>,
    /// The whole commit id: Gitea compares `head_sha` whole, so a short one matches nothing.
    pub(super) head_sha: Option<CommitSha>,
    pub(super) actor: Option<String>,
    pub(super) since: Option<Timestamp>,
    /// The window's last instant, kept: a bare `--until` date is the last second of its day.
    pub(super) until: Option<Timestamp>,
}

impl Filter {
    /// Resolve the flags: `--workflow` by its name, `--commit` to a whole id (in the checkout
    /// when the repository is the checkout's), `--user @me` to a login.
    async fn resolve(
        rt: &Runtime,
        globals: &GlobalOpts,
        api: &Api,
        args: &ListArgs,
    ) -> Result<Self> {
        let ctx = rt.repo(globals)?;
        let slug = &ctx.slug;
        let workflow = match &args.workflow {
            Some(w) if workflow::looks_like_file(w) => Some(workflow::file_name(w).to_owned()),
            Some(w) => Some(workflow::resolve_file(api, slug, w, None).await?.name),
            None => None,
        };
        let head_sha = match &args.commit {
            Some(rev) => {
                let git = resolve::git_for_a_revision(rt, ctx, rev.as_str()).await?;
                Some(target::revision(git, api, slug, rev).await?)
            }
            None => None,
        };
        let actor = match &args.user {
            Some(user) => Some(user.resolve(api).await?),
            None => None,
        };
        Ok(Self {
            workflow,
            statuses: args.status.clone(),
            event: args.event.clone(),
            branch: args.branch.clone(),
            head_sha,
            actor,
            since: args.since.map(|TimeBound(t)| t),
            until: args.until.map(|EndBound(t)| t),
        })
    }

    /// The one `status` the server can filter by, when exactly one was asked for.
    fn server_status(&self) -> Option<String> {
        match self.statuses.as_slice() {
            [one] => Some(one.as_query().to_owned()),
            _ => None,
        }
    }

    /// Whether the client drops runs the server sent, so the server's `total_count` is not the
    /// size of what is listed.
    fn on_client(&self) -> bool {
        self.statuses.len() > 1 || self.since.is_some() || self.until.is_some()
    }

    /// What to do with one run, newest first: a run created before `--since` ends the scan,
    /// since every later one is older still. A run the server sent with no creation time is
    /// placed by its start, and one with neither is outside any window: kept, it would make
    /// `--since` and `--until` quietly match everything.
    fn judge(&self, run: &ActionWorkflowRun) -> Scan {
        let set = |t: Option<gitea_core::types::Timestamp>| t.filter(|t| !t.is_unset());
        let created = set(run.created_at).or_else(|| set(run.started_at)).map(|t| t.as_jiff());
        if created.is_none() && (self.since.is_some() || self.until.is_some()) {
            return Scan::Skip;
        }
        if let (Some(since), Some(created)) = (self.since, created)
            && created < since.as_jiff()
        {
            return Scan::Stop;
        }
        if let (Some(until), Some(created)) = (self.until, created)
            && created > until.as_jiff()
        {
            return Scan::Skip;
        }
        if self.statuses.len() > 1 && !self.statuses.iter().any(|s| s.matches(run)) {
            return Scan::Skip;
        }
        Scan::Keep
    }
}

pub(super) async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let filter = Filter::resolve(rt, globals, api, args).await?;
    let slug = slug(rt, globals)?;
    let window = Window::new(args.limit, globals);
    let found = fetch_runs(api, slug, &filter, window).await?;
    let runs = &found.items;
    if found.capped {
        support::note(
            rt.term(),
            &format!(
                "scanned the newest {MAX_SCAN} runs; narrow with --branch, --workflow or --status"
            ),
        );
    }

    // A repository with Actions switched off answers with an empty list, which reads as "no runs
    // yet" and sends the user looking for a workflow bug that is not there.
    if runs.is_empty() && !window.skips() {
        warn_if_actions_disabled(rt, api, slug).await;
        if let Some(note) = empty_branch_note(args, here(rt, globals)?) {
            support::note(rt.term(), &note);
        }
    }
    if runs.iter().any(|r| r.run_status().is_queued()) {
        let here = here(rt, globals)?;
        support::note(
            rt.term(),
            &format!(
                "some runs are waiting for a runner. `{}` names the labels each job asks for, and \
                 `{}` shows the labels your runners offer.",
                here.command("run view <id>"),
                here.command("run runners")
            ),
        );
    }

    // A total the server counted before the client dropped some of them would be a lie.
    let total = found.total.filter(|_| !filter.on_client()).and_then(|t| u64::try_from(t).ok());
    let mut shown = Shown::truncated("runs").total(total);
    if window.skips() {
        shown = shown.when_empty(window.empty_note(total, "no runs".to_owned()));
    }
    let drawn = *emit.term();
    emit.list_value(support::to_value(runs)?, runs.len(), shown, |t| {
        t.headers(["STATUS", "TITLE", "WORKFLOW", "BRANCH", "EVENT", "ID", "NUMBER", "AGE"]);
        for r in runs {
            t.row([
                support::render::state_cell(&drawn, outcome(&r.status, &r.conclusion)),
                Cell::prose(r.display_title.clone()),
                Cell::name(workflow_file(&r.path)),
                Cell::name(r.head_branch.clone()),
                Cell::name(r.event.clone()),
                Cell::name(r.id.to_string()),
                Cell::name(r.run_number.to_string()),
                Cell::name(support::render::ago(r.started_at.as_ref(), Blank::Empty)),
            ]);
        }
    })
}

/// What to say when `--branch` matched nothing.
///
/// Gitea records no `head_branch` on a `pull_request` run — the branch filter compares against
/// that empty field, so a branch whose only CI is its pull request's lists nothing, and reads as
/// "CI never ran". `gea ci` finds those runs by commit instead, so the note names it — unless
/// `gea ci` would read the branch's name as a pull request number or a commit, which it tries
/// first: then the note says what to give it instead.
pub(super) fn empty_branch_note(args: &ListArgs, here: &RepoContext) -> Option<String> {
    args.branch.as_ref().map(|b| match b.parse::<Target>() {
        Ok(Target::Branch(_)) => {
            let ci = here.command_with("ci", &[b]);
            format!("pull_request runs carry no branch on Gitea; `{ci}` finds them by commit")
        }
        Ok(Target::Pr(_) | Target::Commit(_)) | Err(_) => {
            let prs = here.command_with("pr list", &[]).flag_value("--head", b).flag("--state all");
            format!(
                "pull_request runs carry no branch on Gitea; gea ci finds them by commit, given \
                 the branch's pull request number, which `{prs}` shows"
            )
        }
    })
}

/// The runs listing, split out so a `FakeTransport` test can assert the query string without a
/// runtime. `--workflow` switches to the per-workflow route, because the repository-wide one has
/// no workflow filter.
///
/// The route wraps each page in `{total_count, workflow_runs}`; [`support::scan`] walks it at a
/// fixed page size and cuts `--page`/`-L` out of what the filter keeps, so `-L 5` never becomes
/// `limit=5` on the wire.
pub(super) async fn fetch_runs(
    api: &Api,
    slug: &RepoSlug,
    filter: &Filter,
    window: Window,
) -> Result<Scanned<ActionWorkflowRun>> {
    let max_scan = if filter.on_client() { MAX_SCAN } else { usize::MAX };
    let status = filter.server_status();
    let head_sha = filter.head_sha.as_ref().map(ToString::to_string);
    support::scan(
        window,
        max_scan,
        |r| filter.judge(r),
        async |page, size| {
            let response = match &filter.workflow {
                Some(file) => {
                    let q = query::ActionsListWorkflowRunsQuery {
                        actor: filter.actor.clone(),
                        branch: filter.branch.clone(),
                        event: filter.event.clone(),
                        head_sha: head_sha.clone(),
                        status: status.clone(),
                        page: Some(page),
                        limit: Some(size),
                        ..Default::default()
                    };
                    api.workflow().runs(&slug.owner, &slug.name, file, &q).await?
                }
                None => {
                    let q = query::GetWorkflowRunsQuery {
                        actor: filter.actor.clone(),
                        branch: filter.branch.clone(),
                        event: filter.event.clone(),
                        head_sha: head_sha.clone(),
                        status: status.clone(),
                        page: Some(page),
                        limit: Some(size),
                        ..Default::default()
                    };
                    api.run().list(&slug.owner, &slug.name, &q).await?
                }
            };
            Ok((response.workflow_runs, Some(response.total_count)))
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing::{self, on, on_fn};
    use crate::global::Page;

    const RUNS: &str = "/api/v1/repos/o/r/actions/runs";
    const SHA: &str = "f36d1a7c2b9e4d8a1f0e3c5b7a9d2e4f6a8c0b1d";

    fn slug() -> RepoSlug {
        RepoSlug::new("o", "r")
    }

    /// Runs `n..=1`, newest first, as the runs route answers them, created an hour apart
    /// counting back from 2026-09-10T12:00Z; odd ids failed, even ones succeeded.
    fn runs_route(n: i64) -> Arc<FakeTransport> {
        Arc::new(on_fn(testing::transport(), "GET", RUNS, move |call| {
            let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let size: i64 = call.query_param("limit").and_then(|p| p.parse().ok()).unwrap_or(30);
            let first = n - (page - 1) * size;
            let runs: Vec<String> = (0..size)
                .map(|i| first - i)
                .filter(|id| *id >= 1)
                .map(|id| {
                    let created = jiff::Timestamp::from_second(1_789_041_600 - (n - id) * 3600)
                        .expect("an instant");
                    let conclusion = if id % 2 == 1 { "failure" } else { "success" };
                    format!(
                        r#"{{"id":{id},"status":"completed","conclusion":"{conclusion}","created_at":"{created}"}}"#
                    )
                })
                .collect();
            Canned::json(
                200,
                format!(r#"{{"total_count":{n},"workflow_runs":[{}]}}"#, runs.join(",")),
            )
        }))
    }

    fn ids(found: &Scanned<ActionWorkflowRun>) -> Vec<i64> {
        found.items.iter().map(|r| r.id.get()).collect()
    }

    fn window(limit: Option<usize>, page: Option<u32>, paginate: bool) -> Window {
        let g = GlobalOpts {
            limit,
            page: page.and_then(std::num::NonZeroU32::new).map(Page::new),
            paginate,
            ..GlobalOpts::default()
        };
        Window::new(None, &g)
    }

    /// The request `run list` builds: every filter as a query parameter. Bug this prevents: a
    /// filter flag that parses and is then silently dropped.
    #[tokio::test]
    async fn list_sends_every_filter_as_a_query_parameter() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            RUNS,
            Canned::json(200, r#"{"total_count":1,"workflow_runs":[{"id":9,"status":"queued"}]}"#),
        ));
        let filter = Filter {
            statuses: vec![RunStatusFilter::Queued],
            event: Some("push".into()),
            branch: Some("main".into()),
            head_sha: Some(SHA.parse().unwrap()),
            actor: Some("alice".into()),
            ..Filter::default()
        };
        let found =
            fetch_runs(&testing::api(fake.clone()), &slug(), &filter, window(None, None, false))
                .await
                .unwrap();
        assert_eq!(ids(&found), [9]);
        let q = fake.calls()[0].query.clone();
        let has = |pair: &str| q.split('&').any(|p| p == pair);
        for pair in ["status=queued", "event=push", "branch=main", "actor=alice", "limit=50"] {
            assert!(has(pair), "{pair} in {q}");
        }
        assert!(has(&format!("head_sha={SHA}")), "{q}");
    }

    /// Bug this prevents: `--workflow` sent as a query parameter the repository-wide route does
    /// not have, which Gitea ignores — every workflow's runs, read as one workflow's.
    #[tokio::test]
    async fn a_workflow_filter_uses_the_per_workflow_route() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/workflows/ci.yml/runs",
            Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#),
        ));
        let filter = Filter { workflow: Some("ci.yml".into()), ..Filter::default() };
        fetch_runs(&testing::api(fake.clone()), &slug(), &filter, window(None, None, false))
            .await
            .unwrap();
        assert_eq!(fake.call_count(), 1, "{:?}", fake.calls());
    }

    /// The reported bug: `-L 5` was sent as `limit=5`, the server's page size. The page size is
    /// fixed and `--page 2 -L 5` is runs 6–10 of the collection, read in one request.
    #[tokio::test]
    async fn page_two_shows_the_second_window() {
        let fake = runs_route(120);
        let found = fetch_runs(
            &testing::api(fake.clone()),
            &slug(),
            &Filter::default(),
            window(Some(5), Some(2), false),
        )
        .await
        .unwrap();
        assert_eq!(ids(&found), [115, 114, 113, 112, 111]);
        assert_eq!(testing::page_requests(&fake, RUNS), ["page=1 limit=50"]);
        assert_eq!(found.total, Some(120), "the banner still knows the collection's size");
    }

    #[tokio::test]
    async fn paginate_walks_every_page_of_runs() {
        let fake = runs_route(120);
        let found = fetch_runs(
            &testing::api(fake.clone()),
            &slug(),
            &Filter::default(),
            window(None, None, true),
        )
        .await
        .unwrap();
        assert_eq!(found.items.len(), 120);
        assert_eq!(testing::page_requests(&fake, RUNS).len(), 3, "until total_count was read");
    }

    /// The server's `status` takes one value; two are matched on the client and none is sent.
    #[tokio::test]
    async fn two_statuses_filter_client_side_and_send_no_status() {
        let fake = runs_route(10);
        let filter = Filter {
            statuses: vec![RunStatusFilter::Failure, RunStatusFilter::Cancelled],
            ..Filter::default()
        };
        assert!(filter.on_client());
        let found =
            fetch_runs(&testing::api(fake.clone()), &slug(), &filter, window(None, None, false))
                .await
                .unwrap();
        assert_eq!(ids(&found), [9, 7, 5, 3, 1]);
        assert!(fake.calls().iter().all(|c| c.query_param("status").is_none()));
    }

    /// Runs come newest first, so the first one older than `--since` ends the scan: the next
    /// page is never asked for.
    #[tokio::test]
    async fn since_stops_the_scan_at_the_first_older_run() {
        let fake = runs_route(500);
        // Run 500 was created at 12:00Z; three hours before it is run 497.
        let since = "2026-09-10T09:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let filter = Filter { since: Some(Timestamp::from_jiff(since)), ..Filter::default() };
        let found =
            fetch_runs(&testing::api(fake.clone()), &slug(), &filter, window(None, None, false))
                .await
                .unwrap();
        assert_eq!(ids(&found), [500, 499, 498, 497]);
        assert_eq!(testing::page_requests(&fake, RUNS), ["page=1 limit=50"]);

        // `--until` skips the newest instead, and is inclusive, as `times list --until` is:
        // run 498, created at 10:00 on the dot, is kept by an `--until` of 10:00.
        let until = "2026-09-10T10:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let filter = Filter {
            since: Some(Timestamp::from_jiff(since)),
            until: Some(Timestamp::from_jiff(until)),
            ..Filter::default()
        };
        let found =
            fetch_runs(&testing::api(runs_route(500)), &slug(), &filter, window(None, None, false))
                .await
                .unwrap();
        assert_eq!(ids(&found), [498, 497]);
    }

    /// Bug this prevents: `run list --until 2026-09-09` ending at the 9th's first second, so the
    /// day the user named was left out while `times list --until` kept it. A bare date is its
    /// whole day: run 487 (23:00Z on the 9th) is the newest kept, run 488 (midnight on the
    /// 10th) the first left out.
    #[tokio::test]
    async fn until_a_bare_date_keeps_that_whole_day() {
        let now = "2026-09-20T00:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let EndBound(until) =
            EndBound::parse_at("2026-09-09", now, &jiff::tz::TimeZone::UTC).unwrap();
        let filter = Filter { until: Some(until), ..Filter::default() };
        let found = fetch_runs(
            &testing::api(runs_route(500)),
            &slug(),
            &filter,
            window(Some(2), None, false),
        )
        .await
        .unwrap();
        assert_eq!(ids(&found), [487, 486]);
    }

    /// Bug this prevents: a run with no creation time slipping past `--since` and `--until`.
    #[test]
    fn a_run_with_no_time_is_outside_a_time_window() {
        let since = "2026-09-10T09:00:00Z".parse::<jiff::Timestamp>().unwrap();
        let filter = Filter { since: Some(Timestamp::from_jiff(since)), ..Filter::default() };
        let timeless = ActionWorkflowRun::default();
        assert_eq!(filter.judge(&timeless), Scan::Skip);
        assert_eq!(Filter::default().judge(&timeless), Scan::Keep);
        let started = ActionWorkflowRun {
            started_at: Some(Timestamp::from_jiff(
                since.checked_add(jiff::Span::new().hours(1)).unwrap(),
            )),
            ..ActionWorkflowRun::default()
        };
        assert_eq!(filter.judge(&started), Scan::Keep);
    }

    /// The whole command: a short `--commit` is expanded before the query, and `--json` lists
    /// what the server matched.
    #[test]
    fn a_short_commit_is_expanded_before_the_query() {
        let missing = || {
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            )
        };
        let refs = on(testing::transport(), "GET", "/api/v1/repos/o/r/branches/f36d1a7", missing());
        let refs = on(refs, "GET", "/api/v1/repos/o/r/tags/f36d1a7", missing());
        let fake = Arc::new(on(
            on(
                refs,
                "GET",
                "/api/v1/repos/o/r/git/commits/f36d1a7",
                Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#)),
            ),
            "GET",
            RUNS,
            Canned::json(200, r#"{"total_count":1,"workflow_runs":[{"id":9}]}"#),
        ));
        let (result, out) = testing::run_captured(
            &["run", "list", "--commit", "f36d1a7", "-R", "o/r", "--json", "id"],
            Arc::clone(&fake),
            gitea_core::context::git::FakeGit::not_a_repo,
        );
        result.unwrap();
        assert_eq!(out.trim(), r#"[{"id":9}]"#);
        let runs = testing::calls(&fake, "GET", RUNS);
        assert_eq!(runs[0].query_param("head_sha"), Some(SHA));
    }

    /// Bug this prevents: a fork pinned to its upstream (`origin` me/r, pinned to o/r) whose
    /// own repository the server cannot show (a plain copy, a 404) taken for no checkout of it,
    /// so `--commit HEAD` asked the server for a `HEAD` it never had. A pin counts as the
    /// checkout's while the server cannot say otherwise, as everywhere the verdict is used.
    #[test]
    fn a_pinned_checkout_reads_its_own_head_when_the_server_cannot_say() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            RUNS,
            Canned::json(200, r#"{"total_count":1,"workflow_runs":[{"id":9}]}"#),
        ));
        let (result, out) = testing::run_captured(
            &["run", "list", "--commit", "HEAD", "--json", "id"],
            Arc::clone(&fake),
            || {
                gitea_core::context::git::FakeGit::repo()
                    .with_branch("feature")
                    .with_remote("origin", "https://forge.test/me/r.git")
                    .with_config("remote.origin.gea-resolved", "o/r")
                    .with_response(gitea_core::context::git::GitOutput::success().with_stdout(SHA))
            },
        );
        result.unwrap();
        assert_eq!(out.trim(), r#"[{"id":9}]"#);
        let runs = testing::calls(&fake, "GET", RUNS);
        assert_eq!(runs[0].query_param("head_sha"), Some(SHA));
    }

    /// Bug this prevents: a 403 for the remote's own repository (a copy the token may not see)
    /// failing the command as a refused token, where it says no more than a 404: the server
    /// cannot say, and the pin counts. Only a 401, a token the server refuses, is the error.
    #[test]
    fn a_403_on_the_pinned_forks_own_repository_leaves_the_pin_counting() {
        let hidden = on(
            testing::transport(),
            "GET",
            "/api/v1/repos/me/r",
            Canned::json(403, r#"{"message":"forbidden"}"#),
        );
        let fake = Arc::new(on(
            hidden,
            "GET",
            RUNS,
            Canned::json(200, r#"{"total_count":1,"workflow_runs":[{"id":9}]}"#),
        ));
        let (result, _) = testing::run_captured(
            &["run", "list", "--commit", "HEAD", "--json", "id"],
            Arc::clone(&fake),
            || {
                gitea_core::context::git::FakeGit::repo()
                    .with_branch("feature")
                    .with_remote("origin", "https://forge.test/me/r.git")
                    .with_config("remote.origin.gea-resolved", "o/r")
                    .with_response(gitea_core::context::git::GitOutput::success().with_stdout(SHA))
            },
        );
        result.expect("the local HEAD, the pin counting");
        let runs = testing::calls(&fake, "GET", RUNS);
        assert_eq!(runs[0].query_param("head_sha"), Some(SHA));
    }

    /// Bug this prevents: asking the server whether a pinned fork is a checkout of its upstream
    /// for an answer nothing then uses: `run list` with no `--commit`, a full commit id (which
    /// needs no git to read), and the same in `commit pr` and `gea ci`. The question costs a
    /// request, and a refused token on it fails a command that never needed the answer.
    #[test]
    fn the_checkout_is_asked_about_only_where_the_answer_is_used() {
        let fork = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/me/r.git")
                .with_config("remote.origin.gea-resolved", "o/r")
        };
        for argv in [
            &["run", "list", "--json", "id"][..],
            &["run", "list", "--commit", SHA, "--json", "id"],
            &["commit", "pr", SHA],
            &["ci", SHA],
        ] {
            let fake = Arc::new(testing::transport());
            let _ = testing::run_captured(argv, Arc::clone(&fake), fork);
            let asked = fake.calls().iter().filter(|c| c.path.ends_with("/repos/me/r")).count();
            assert_eq!(asked, 0, "{argv:?}");
        }
    }

    /// Bug this prevents: a token the server refuses (401) taken for "the server cannot say
    /// whether this pinned fork is a checkout of its upstream", so the command went on as if all
    /// were well. A refused token is said; only a 404 or an outage leaves the pin counting.
    #[test]
    fn a_refused_token_is_said_rather_than_taken_for_no_answer() {
        let refused = on(
            testing::transport(),
            "GET",
            "/api/v1/repos/me/r",
            Canned::json(401, r#"{"message":"token is required"}"#),
        );
        let fake = Arc::new(on(
            refused,
            "GET",
            RUNS,
            Canned::json(200, r#"{"total_count":1,"workflow_runs":[{"id":9}]}"#),
        ));
        let (result, _) = testing::run_captured(
            &["run", "list", "--commit", "HEAD", "--json", "id"],
            Arc::clone(&fake),
            || {
                gitea_core::context::git::FakeGit::repo()
                    .with_branch("feature")
                    .with_remote("origin", "https://forge.test/me/r.git")
                    .with_config("remote.origin.gea-resolved", "o/r")
                    .with_response(gitea_core::context::git::GitOutput::success().with_stdout(SHA))
            },
        );
        let e = result.expect_err("the refused token is said");
        assert_eq!(e.ctx.status, Some(401), "{e}");
        assert!(testing::calls(&fake, "GET", RUNS).is_empty());
    }

    /// Bug this prevents: `run list --branch feature` printing nothing for a branch whose only
    /// CI is its pull request's, which Gitea files under no branch at all.
    #[test]
    fn an_empty_branch_listing_points_at_gea_ci() {
        use clap::Parser;
        #[derive(Parser)]
        struct Harness {
            #[command(flatten)]
            args: ListArgs,
        }
        let here = testing::here("o", "r");
        let args = Harness::try_parse_from(["t", "--branch", "feature"]).unwrap().args;
        let note = empty_branch_note(&args, &here).unwrap();
        assert!(note.contains("pull_request runs carry no branch"), "{note}");
        assert!(note.contains("`gea ci feature --host git.example.org -R o/r`"), "{note}");
        let none = Harness::try_parse_from(["t"]).unwrap().args;
        assert_eq!(empty_branch_note(&none, &here), None);

        // A branch `gea ci` would read as a pull request number or a commit gets no `gea ci`
        // command (bug: `run list --branch 2024` suggesting `gea ci 2024`), only what to give
        // it instead.
        for branch in ["2024", "#7", "deadbeef", "a1b2c3d"] {
            let args = Harness::try_parse_from(["t", "--branch", branch]).unwrap().args;
            let note = empty_branch_note(&args, &here).unwrap();
            assert!(note.contains("pull_request runs carry no branch"), "{branch}: {note}");
            assert!(!note.contains(&format!("ci {branch}")), "{branch}: {note}");
            assert!(!note.contains("ci '"), "{branch}: {note}");
            let pr_list = format!(
                "`gea pr list --host git.example.org -R o/r --head {} --state all`",
                gitea_core::dry_run::shell_word(branch)
            );
            assert!(note.contains(&pr_list), "{branch}: {note}");
        }
    }

    /// Bug this prevents: `run list -u @me` asking for runs by a user called `@me`.
    #[test]
    fn a_user_filter_of_at_me_is_the_authenticated_user() {
        let fake = Arc::new(on(
            on(
                testing::transport(),
                "GET",
                "/api/v1/user",
                Canned::json(200, r#"{"id":1,"login":"tester"}"#),
            ),
            "GET",
            RUNS,
            Canned::json(200, r#"{"total_count":0,"workflow_runs":[]}"#),
        ));
        let (result, _) = testing::run_captured(
            &["run", "list", "-u", "@me", "-R", "o/r", "--json", "id"],
            Arc::clone(&fake),
            gitea_core::context::git::FakeGit::not_a_repo,
        );
        result.unwrap();
        let runs = testing::calls(&fake, "GET", RUNS);
        assert_eq!(runs[0].query_param("actor"), Some("tester"));
    }
}
