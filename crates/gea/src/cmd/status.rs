//! `gea status` — the cross-repository dashboard `tea` conspicuously lacks.
//!
//! Every other list command in `gea` is scoped to one repository, which means the question people
//! actually start their day with — *what is waiting for me anywhere?* — needs one command per
//! repository and a lot of scrolling. `/repos/issues/search` answers it in a single call because it
//! searches every repository the token can see, and the notification endpoint supplies what
//! happened since you last looked.
//!
//! This earns its place as a porcelain command on two counts from
//! `docs/porcelain-conventions.md`: it is several API calls behind one word, and its rendering —
//! labelled sections of aligned rows — is materially better than several JSON arrays.
//!
//! # Sections
//!
//! Assigned issues, assigned pull requests, review requests, mentions (open issues and pull
//! requests that mention you) and unread notifications are instance-wide. The last section, the
//! failing Actions runs, is about **the repository you are in** (or the one `-R` names): a
//! workflow whose latest run on a branch failed. Outside a repository it is left out silently,
//! and `--no-runs` leaves it out anywhere, so `gea status` keeps working in `/tmp`.
//!
//! # Typed sections
//!
//! The sections decode into the generated models (`Issue`, `NotificationThread`,
//! `ActionWorkflowRun`) and are serialised back out for `--json`. They used to stay raw JSON,
//! because Gitea sends `"assignees": null` for an unassigned issue and the model could not decode
//! it; the model now maps a `null` array to an empty one (`gitea_model::de::null_as_empty_vec`),
//! so that workaround is gone. The cost is that a field the API specification does not declare
//! no longer passes through.

use std::collections::BTreeSet;
use std::io::Write;
use std::ops::ControlFlow;

use clap::Args as ClapArgs;
use futures::TryStreamExt;
use gitea_client::{Api, query};
use gitea_core::Result;
use gitea_core::error::ErrorKind;
use gitea_core::error::render::error_line;
use gitea_core::types::{RepoSlug, same_name_ci};
use gitea_model::{ActionWorkflowRun, Issue, NotificationThread};
use serde::Serialize;

use crate::args::{ActionsOutcome, Refusal, StateFilter, ThreadState, UserArg};
use crate::cmd::run::{outcome, workflow_file};
use crate::cmd::support;
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::{Emit, FieldTable, Prepared, Window};
use crate::global::GlobalOpts;
use crate::output::table::Cell;
use crate::output::{Table, Term, project::FieldKind, project::FieldSpec};
use crate::runtime::Runtime;

/// `--json` selects whole sections, because that is what the top-level keys are.
///
/// `--json review_requests --jq '.review_requests[].html_url'` is the intended shape; a section is
/// an array of the API's issue, notification or run objects, so every field name inside one is
/// Gitea's (see `docs/output.md`).
pub(crate) const FIELDS: &[FieldSpec] = &[
    FieldSpec {
        name: "assigned_issues",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "open issues assigned to you, anywhere",
    },
    FieldSpec {
        name: "assigned_pull_requests",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "open pull requests assigned to you",
    },
    FieldSpec {
        name: "review_requests",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "pull requests waiting for your review",
    },
    FieldSpec {
        name: "mentions",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "open issues and pull requests that mention you",
    },
    FieldSpec {
        name: "activity",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "unread notification threads",
    },
    FieldSpec {
        name: "failing_runs",
        kind: FieldKind::Json,
        doc: "the repository you are in, and its workflows whose latest run on a branch failed",
    },
];

/// How many recent runs are read to find the failing ones.
const RECENT_RUNS: usize = 50;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Leave a repository out; repeatable
    #[arg(short = 'e', long = "exclude", value_name = "OWNER/NAME", value_parser = excluded)]
    pub exclude: Vec<RepoSlug>,

    /// Only look at repositories owned by this user or organization
    #[arg(short = 'o', long = "org", value_name = "OWNER")]
    pub org: Option<UserArg>,

    /// Leave out the failing Actions runs of the repository you are in
    #[arg(long = "no-runs")]
    pub no_runs: bool,
}

const LONG_HELP: &str = "\
Show assigned issues, assigned pull requests, review requests, mentions and unread notifications
from every repository you can see, and the failing Actions runs of the repository you are in.

Failing runs are the workflows whose latest run on a branch or pull request failed, among the
last 50 runs; a workflow fixed by a later run drops off. A closed pull request's failed run stays
until it falls out of those 50. They are left out outside a repository, and with --no-runs.

--limit applies separately to each section: 30 per section by default; --paginate lists all.
No checkout is required.

  gea status
  gea status --org my-team
  gea status -e noisy/repo -e other/repo
  gea status --json review_requests --jq '.review_requests[].html_url'
  gea status --json failing_runs --jq '.failing_runs.runs[]?.html_url'";

/// One dashboard, assembled from typed sections.
#[derive(Debug, Default, Serialize)]
struct Dashboard {
    assigned_issues: Vec<Issue>,
    #[serde(rename = "assigned_pull_requests")]
    assigned_pulls: Vec<Issue>,
    review_requests: Vec<Issue>,
    /// Open issues and pull requests that mention you, most recently created first (the order
    /// Gitea's search cuts each half in), at most `--limit`.
    mentions: Vec<Issue>,
    #[serde(rename = "activity")]
    unread: Vec<NotificationThread>,
    /// Absent (not `[]`) when no repository was in play, so a script can tell "none failing"
    /// from "not looked"; present with `readable: false` when the runs could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    failing_runs: Option<FailingRuns>,
}

/// The failing runs of one repository.
#[derive(Debug, Serialize)]
struct FailingRuns {
    /// `owner/name`, as the API spells a repository's `full_name`.
    #[serde(serialize_with = "full_name")]
    repository: RepoSlug,
    /// False when the runs could not be read (Actions off, no access, or an error), so a script
    /// does not take an unread section for a passing one. `runs` is then empty.
    readable: bool,
    runs: Vec<ActionWorkflowRun>,
}

impl FailingRuns {
    fn unreadable(repository: &RepoSlug) -> Self {
        Self { repository: repository.clone(), readable: false, runs: Vec::new() }
    }
}

fn full_name<S: serde::Serializer>(slug: &RepoSlug, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.collect_str(slug)
}

impl Dashboard {
    fn is_empty(&self) -> bool {
        self.assigned_issues.is_empty()
            && self.assigned_pulls.is_empty()
            && self.review_requests.is_empty()
            && self.mentions.is_empty()
            && self.unread.is_empty()
            // Runs that could not be read are not "none failing": no all-clear for them.
            && self.failing_runs.as_ref().is_none_or(|f| f.readable && f.runs.is_empty())
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Field discovery answers before any request.
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Local(FIELDS))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        let org = UserArg::resolve_opt(args.org.as_ref(), &api).await?;
        // Not looked for when --no-runs says so or the selected --json fields leave it out; the
        // human view shows every section.
        let wanted = !args.no_runs && (!emit.machine() || emit.selects("failing_runs"));
        let here = if wanted { runs_repository(rt, globals) } else { None };
        let here = here.filter(|slug| in_org(rt.term(), slug, org.as_deref()));
        // An excluded repository's runs are not read at all, rather than read and dropped.
        let here = here.filter(|slug| !args.exclude.iter().any(|e| e.same_repo(slug)));
        if let Some(org) = &org {
            support::note(
                rt.term(),
                &format!(
                    "Recent Activity is narrowed to {org} by gea; the inbox has no owner filter"
                ),
            );
        }
        let window = Window::new(None, globals);
        let scope = Scope { org: org.as_deref(), excluded: &args.exclude };
        let board = fetch(rt.term(), &api, window, scope, here.as_ref()).await?;
        show(emit, &board)
    })
}

fn show(emit: &mut Emit, board: &Dashboard) -> Result<()> {
    if emit.machine() {
        return emit.json(board);
    }
    // Emptiness is success. A clear inbox is the good outcome, and exiting non-zero for it would
    // break `gea status && echo all clear`.
    if board.is_empty() {
        emit.done(
            "no assigned issues, pull requests, review requests, mentions, or unread notifications",
        );
    }
    let term = *emit.term();
    emit.render_text(|out| write_human(board, &term, out))
}

/// The repository whose runs to show: a typed `-R`, else the checkout's, else none.
///
/// Never an error: `gea status` works anywhere, and failing to find a repository only means there
/// is no runs section.
fn runs_repository(rt: &Runtime, globals: &GlobalOpts) -> Option<RepoSlug> {
    match rt.repo(globals) {
        Ok(ctx) => Some(ctx.slug.clone()),
        // A typed `-R` the runtime cannot use was asked for: say so rather than drop it silently.
        Err(e) if globals.repo.is_some() => {
            support::warn(&format!("failing runs left out: {}", error_line(&e)));
            None
        }
        // Not in a checkout: no runs section, which is the documented case.
        Err(_) => None,
    }
}

/// Whether the repository you are in belongs to `--org`, when one was given. One that does not
/// is left out of a dashboard narrowed to that owner, with a note saying so.
fn in_org(term: &Term, slug: &RepoSlug, org: Option<&str>) -> bool {
    match org {
        Some(org) if !same_name_ci(org, &slug.owner) => {
            support::note(
                term,
                &format!("failing runs left out: {slug} is not owned by --org {org}"),
            );
            false
        }
        Some(_) | None => true,
    }
}

/// Which items a dashboard keeps: `--org`'s, and none from an `-e` repository.
#[derive(Debug, Clone, Copy)]
struct Scope<'a> {
    org: Option<&'a str>,
    excluded: &'a [RepoSlug],
}

impl Scope<'_> {
    /// Whether an item from the repository `full_name` is from an `-e` repository.
    fn excludes(self, full_name: Option<&str>) -> bool {
        is_excluded(full_name, self.excluded)
    }

    /// Whether the repository `full_name` belongs to `--org`; every one does without it. For the
    /// inbox, whose route has no owner filter.
    fn owns(self, full_name: Option<&str>) -> bool {
        self.org.is_none_or(|org| {
            full_name
                .and_then(|name| name.split_once('/'))
                .is_some_and(|(owner, _)| same_name_ci(owner, org))
        })
    }
}

/// Every section, concurrently.
///
/// `try_join` rather than sequential `await`s: they are independent reads, and on a self-hosted
/// instance across a WAN the difference is one round trip against several.
///
/// Each section drains through the [`Window`] rather than one plain request, because Gitea
/// silently clamps `limit` to `max_response_items` (50 by default): asking for `--limit 200` and
/// stopping at the first short page is the data-loss bug `gitea_core::http::paginate` documents at
/// length. What `-e` leaves out (and, for the inbox, what `--org` does) is filtered from the
/// stream *before* the window, so a section still fills to `--limit` with what it keeps.
async fn fetch(
    term: &Term,
    api: &Api,
    window: Window,
    scope: Scope<'_>,
    here: Option<&RepoSlug>,
) -> Result<Dashboard> {
    let search = |kind: &str, q: query::IssueSearchIssuesQuery| {
        let q = query::IssueSearchIssuesQuery {
            state: Some(StateFilter::Open.as_query().to_owned()),
            owner: scope.org.map(str::to_owned),
            r#type: Some(kind.to_owned()),
            // The page size, not `--limit`: the window decides how many are kept.
            limit: Some(support::PAGE_SIZE),
            ..q
        };
        let kept = move |i: &Issue| {
            std::future::ready(!scope.excludes(i.repository.as_ref().map(|r| r.full_name.as_str())))
        };
        window.drain(api.issue().search_issues(&q).try_filter(kept))
    };
    let assigned = || query::IssueSearchIssuesQuery { assigned: Some(true), ..Default::default() };
    let mentioned =
        || query::IssueSearchIssuesQuery { mentioned: Some(true), ..Default::default() };
    let requested =
        query::IssueSearchIssuesQuery { review_requested: Some(true), ..Default::default() };
    let runs = async {
        match here {
            Some(slug) => Ok(Some(failing_runs(term, api, slug, window.cap()).await)),
            None => Ok(None),
        }
    };

    // Unread only: with no `status-types` Gitea answers unread *and pinned*, and a pinned
    // thread is one you kept, not one waiting for you. The route has no owner filter, so
    // `--org` is applied here too.
    let activity = query::NotifyGetListQuery {
        status_types: vec![ThreadState::Unread.as_str().to_owned()],
        ..Default::default()
    };
    let unread = window.drain(api.notify().get_list(&activity).try_filter(move |t| {
        let repo = t.repository.as_ref().map(|r| r.full_name.as_str());
        std::future::ready(scope.owns(repo) && !scope.excludes(repo))
    }));
    let (issues, pulls, requests, (mentioned_issues, mentioned_pulls), unread, failing_runs) = futures::try_join!(
        search("issues", assigned()),
        search("pulls", assigned()),
        search("pulls", requested),
        futures::future::try_join(search("issues", mentioned()), search("pulls", mentioned())),
        unread,
        runs,
    )?;
    Ok(Dashboard {
        assigned_issues: issues,
        assigned_pulls: pulls,
        review_requests: requests,
        mentions: merge_mentions(mentioned_issues, mentioned_pulls, window.cap()),
        unread,
        failing_runs,
    })
}

/// Mentioned issues and mentioned pulls merged, most recently created first, cut to `cap`.
///
/// By creation, not by update: Gitea's search answers each half newest-created first and the
/// window cut each to `cap` in that order, so a merge by update time would present the cut as the
/// most recent activity while an older item updated today was never read.
fn merge_mentions(issues: Vec<Issue>, pulls: Vec<Issue>, cap: usize) -> Vec<Issue> {
    let mut all: Vec<Issue> = issues.into_iter().chain(pulls).collect();
    // `Reverse` on the key, not a reversed sort, so ties keep the order the server gave them.
    all.sort_by_key(|i| std::cmp::Reverse(i.created_at));
    all.truncate(cap);
    all
}

/// The workflows of `slug` whose latest run on a branch failed, at most `cap`.
///
/// Never an error: the runs are one section of a dashboard about everything else. Marked
/// unreadable when they cannot be read, with a note when Actions is off (Gitea answers 404) or
/// the token cannot see them (403), and a warning naming the error for anything else (a 500, a
/// timeout).
async fn failing_runs(term: &Term, api: &Api, slug: &RepoSlug, cap: usize) -> FailingRuns {
    let mut recent: Vec<ActionWorkflowRun> = Vec::new();
    // Walked page by page: an instance whose `max_response_items` is under 50 answers a page of
    // 50 with fewer, without saying so.
    let walked = support::envelope(
        None,
        async |page| {
            let q = query::GetWorkflowRunsQuery {
                limit: Some(support::PAGE_SIZE),
                page: Some(page),
                ..Default::default()
            };
            let response = api.run().list(&slug.owner, &slug.name, &q).await?;
            Ok((response.workflow_runs, response.total_count))
        },
        |runs| {
            recent.extend(runs);
            match recent.len() >= RECENT_RUNS {
                true => ControlFlow::Break(()),
                false => ControlFlow::Continue(()),
            }
        },
    )
    .await;
    match walked {
        Ok(_) => recent.truncate(RECENT_RUNS),
        Err(e) if unreadable(&e) => {
            support::note(
                term,
                &format!(
                    "the Actions runs of {slug} are not readable (Actions is off, or the token \
                     cannot see them); pass --no-runs to skip them"
                ),
            );
            return FailingRuns::unreadable(slug);
        }
        Err(e) => {
            support::warn(&format!(
                "failing runs left out: could not read the Actions runs of {slug}: {}",
                error_line(&e)
            ));
            return FailingRuns::unreadable(slug);
        }
    };
    // `verdict`, `gea ci`'s one rule: a run that finished with no conclusion, or one this build
    // does not know, fails there too.
    let mut runs: Vec<ActionWorkflowRun> =
        latest_per_workflow_and_ref(recent).into_iter().filter(|r| r.verdict().fails()).collect();
    runs.truncate(cap);
    FailingRuns { repository: slug.clone(), readable: true, runs }
}

/// Whether the runs route answered "not for you": a 404 (Actions off, or a checkout of a
/// repository this instance does not have) or a 403.
fn unreadable(e: &gitea_core::Error) -> bool {
    e.not_found().is_some() || matches!(e.kind(), ErrorKind::Forbidden { .. })
}

/// The latest run of each (workflow and ref, event, branch), newest first.
///
/// Keyed by the whole `path` (`ci.yml@refs/pull/3/merge`), not the workflow file and branch: a
/// `pull_request` run has no `head_branch`, so every pull request's runs of a workflow would share
/// one key and a green run on one would hide a failing run on another. The event too, as `gea
/// ci` keys runs, so a push and a pull request run of one workflow are two questions.
///
/// "Latest" is the highest run id: ids only grow, while a re-run keeps its id and `created_at`
/// can be equal for runs a single push started.
fn latest_per_workflow_and_ref(mut runs: Vec<ActionWorkflowRun>) -> Vec<ActionWorkflowRun> {
    runs.sort_by_key(|r| std::cmp::Reverse(r.id));
    let mut seen = BTreeSet::new();
    runs.retain(|r| seen.insert((r.path.clone(), r.event.clone(), r.head_branch.clone())));
    runs
}

/// `-e owner/name`, validated while the command line is parsed, so a typo is never reported as a
/// configuration or authentication problem.
///
/// Checked up front rather than compared loosely later: `-e cli` silently matching nothing is the
/// kind of flag that looks like it worked, and the user then wonders why the repository is still
/// listed.
fn excluded(raw: &str) -> std::result::Result<RepoSlug, Refusal> {
    let spec = raw.trim();
    match spec.split_once('/') {
        Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
            Ok(RepoSlug::new(owner, name))
        }
        _ => Err(Refusal::new(format!(
            "--exclude wants owner/name, and {:?} is not that",
            gitea_core::http::redact::typed(spec)
        ))),
    }
}

/// Whether an item from the repository `full_name` is excluded.
///
/// Compared as a whole name, ignoring case as Gitea does. A prefix match would make
/// `-e noisy/repo` also hide `noisy/repo-two`, which is a different repository. An item with no
/// repository is never excluded.
fn is_excluded(full_name: Option<&str>, excluded: &[RepoSlug]) -> bool {
    full_name.is_some_and(|name| excluded.iter().any(|e| e.is_full_name(name)))
}

fn write_human(board: &Dashboard, term: &Term, out: &mut dyn Write) -> std::io::Result<()> {
    let mut first = true;
    let mut section = |title: &str, rows: Vec<Vec<Cell>>| -> std::io::Result<()> {
        // A section with nothing in it is still printed, with a dash. Omitting it would make the
        // layout jump around between runs, and "no review requests" is information.
        if !first {
            writeln!(out)?;
        }
        first = false;
        writeln!(out, "{title}")?;
        if rows.is_empty() {
            writeln!(out, "  -")?;
            return Ok(());
        }
        let mut table = Table::new(term);
        for row in rows {
            table.row(row);
        }
        // Indented by two, matching `gh status`, so the section headings stand out on a terminal.
        for line in table.render_to_string().lines() {
            writeln!(out, "  {line}")?;
        }
        Ok(())
    };
    let issues = |items: &[Issue]| items.iter().map(issue_row).collect();

    section("Assigned Issues", issues(&board.assigned_issues))?;
    section("Assigned Pull Requests", issues(&board.assigned_pulls))?;
    section("Review Requests", issues(&board.review_requests))?;
    section("Mentions", issues(&board.mentions))?;
    section("Recent Activity", board.unread.iter().map(activity_row).collect())?;
    // An unreadable section was already explained on stderr; an empty table would claim no
    // run failed.
    if let Some(failing) = board.failing_runs.as_ref().filter(|f| f.readable) {
        section(
            &format!("Failing runs in {}", failing.repository),
            failing.runs.iter().map(|r| run_row(r, term)).collect(),
        )?;
    }
    Ok(())
}

/// `owner/repo#42`, the title, and how long ago it moved.
///
/// The repository is part of the *first* column rather than a column of its own because the whole
/// point of this command is that rows come from different repositories, and a reader scanning it
/// needs `owner/repo#42` as one token they can paste into `gea issue view`.
fn issue_row(issue: &Issue) -> Vec<Cell> {
    let repo = issue.repository.as_ref().map_or("", |r| r.full_name.as_str());
    vec![
        // raw on purpose: a table cell, which `Table::row` defangs
        Cell::name(format!("{repo}#{}", issue.number)),
        Cell::prose(issue.title.as_str()),
        Cell::name(render::ago(issue.updated_at.as_ref(), Blank::Empty)),
    ]
}

/// A notification thread. The subject's *type* is shown next to the repository because `issue` and
/// `pull` are what tell a reader which command to reach for next.
fn activity_row(thread: &NotificationThread) -> Vec<Cell> {
    let repo = thread.repository.as_ref().map_or("", |r| r.full_name.as_str());
    let (kind, title) =
        thread.subject.as_ref().map_or(("", ""), |s| (s.r#type.as_str(), s.title.as_str()));
    vec![
        Cell::name(match (repo.is_empty(), kind.is_empty()) {
            (true, _) => kind.to_owned(),
            (false, true) => repo.to_owned(),
            // raw on purpose: a table cell, which `Table::row` defangs
            (false, false) => format!("{repo} ({kind})"),
        }),
        Cell::prose(title),
        Cell::name(render::ago(thread.updated_at.as_ref(), Blank::Empty)),
    ]
}

/// A failing run: its id, how it ended, the workflow file, the branch, its title, and when.
fn run_row(run: &ActionWorkflowRun, term: &Term) -> Vec<Cell> {
    vec![
        Cell::name(run.id.to_string()),
        render::state_cell(term, outcome(&run.status, &run.conclusion)),
        Cell::name(workflow_file(&run.path)),
        Cell::name(run_ref(run)),
        Cell::prose(run.display_title.as_str()),
        Cell::name(render::ago(run.started_at.as_ref().or(run.created_at.as_ref()), Blank::Empty)),
    ]
}

/// What a run ran on: its branch, or, for a pull request's run (which has no branch), the ref its
/// `path` names (`refs/pull/3/merge`), so two pull requests' rows can be told apart.
fn run_ref(run: &ActionWorkflowRun) -> &str {
    match run.head_branch.as_str() {
        // At `@refs/`, not the first `@`: a workflow file's name may contain one.
        "" => run.path.rfind("@refs/").map_or("", |at| &run.path[at + 1..]),
        branch => branch,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::context::git::FakeGit;
    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;
    use serde_json::{Value, json};

    use super::*;
    use crate::cmd::support::testing as t;

    /// An issue as Gitea sends it, `"assignees": null` included: the `null` that once broke the
    /// typed decode, kept on purpose so these tests are a regression net for it.
    fn issue_json(full_name: &str, number: i64, title: &str, updated: &str) -> Value {
        let mut issue = json!({
            "id": number,
            "number": number,
            "title": title,
            "state": "open",
            "assignees": null,
            "labels": null,
            "repository": { "id": 1, "full_name": full_name, "name": "r", "owner": "o" },
        });
        // Left out when empty, so a snapshot does not age.
        if !updated.is_empty() {
            issue["updated_at"] = json!(updated);
        }
        issue
    }

    fn issue(full_name: &str, number: i64, updated: &str) -> Issue {
        serde_json::from_value(issue_json(full_name, number, "t", updated)).expect("an issue")
    }

    fn run_json(id: i64, path: &str, branch: &str, conclusion: &str) -> Value {
        // A pull request's run has no branch, as Gitea sends it.
        let event = if path.contains("@refs/pull/") { "pull_request" } else { "push" };
        json!({
            "id": id,
            "path": path,
            "event": event,
            "head_branch": branch,
            "status": "completed",
            "conclusion": conclusion,
            "display_title": format!("run {id}"),
        })
    }

    fn run(id: i64, path: &str, branch: &str, conclusion: &str) -> ActionWorkflowRun {
        serde_json::from_value(run_json(id, path, branch, conclusion)).expect("a run")
    }

    const THREAD: &str = r#"{"id":7,"unread":true,"repository":{"id":1,"full_name":"o/r"},"subject":{"title":"Ping","type":"Issue"}}"#;

    /// A server answering each search from its own flags, so a section that asked the wrong
    /// question gets the wrong rows and the snapshot shows it.
    fn server(runs: Canned) -> FakeTransport {
        server_with(move |_| runs.clone())
    }

    /// [`server`], with the runs route answered from the request.
    fn server_with(
        runs: impl Fn(&gitea_core::http::transport::RecordedCall) -> Canned + Send + Sync + 'static,
    ) -> FakeTransport {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/issues/search", |c| {
            let flag = |k: &str| c.query_param(k) == Some("true");
            let pulls = c.query_param("type") == Some("pulls");
            let rows = match (flag("assigned"), flag("review_requested"), flag("mentioned"), pulls)
            {
                (true, _, _, false) => {
                    vec![issue_json("o/r", 1, "assigned issue", "")]
                }
                (true, _, _, true) => {
                    vec![issue_json("o/r", 2, "assigned pull", "")]
                }
                (_, true, _, _) => vec![issue_json("x/y", 3, "review me", "")],
                (_, _, true, false) => {
                    vec![issue_json("x/y", 4, "mentioned issue", "")]
                }
                (_, _, true, true) => {
                    vec![issue_json("o/r", 5, "mentioned pull", "")]
                }
                (false, false, false, _) => vec![],
            };
            t::one_page(&Value::Array(rows).to_string())
        });
        let fake = t::on(fake, "GET", "/api/v1/notifications", t::one_page(&format!("[{THREAD}]")));
        t::on_fn(fake, "GET", "/api/v1/repos/o/r/actions/runs", runs)
    }

    fn runs_answer() -> Canned {
        let runs = json!({
            "total_count": 3,
            "workflow_runs": [
                run_json(12, "ci.yml@refs/heads/main", "main", "failure"),
                run_json(11, "ci.yml@refs/heads/main", "main", "success"),
                run_json(10, "lint.yml@refs/heads/main", "main", "success"),
            ],
        });
        Canned::json(200, runs.to_string())
    }

    fn status(
        argv: &[&str],
        fake: &Arc<FakeTransport>,
        git: fn() -> FakeGit,
    ) -> (Result<()>, String) {
        t::run_captured(argv, Arc::clone(fake), git)
    }

    fn json_of(argv: &[&str], fake: &Arc<FakeTransport>, git: fn() -> FakeGit) -> Value {
        let (result, out) = status(argv, fake, git);
        result.unwrap_or_else(|e| panic!("gea {}: {e}", argv.join(" ")));
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
    }

    /// Bug this prevents: the whole dashboard failing to decode because one issue in it is
    /// unassigned, which is how Gitea marshals an empty `assignees`.
    #[test]
    fn typed_sections_decode_null_assignees() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--json", "assigned_issues"], &fake, FakeGit::not_a_repo);
        assert_eq!(board["assigned_issues"][0]["number"], 1, "{board}");
        assert_eq!(board["assigned_issues"][0]["assignees"], json!([]), "{board}");
    }

    /// Mentions come from two searches (issues and pulls); the section is one list, newest
    /// created first (the order each half was cut in), and `--limit` caps the section rather
    /// than each half.
    #[test]
    fn mentions_merge_issues_and_pulls_newest_first_capped() {
        let made = |number: i64, created: &str, updated: &str| -> Issue {
            let mut v = issue_json("a/b", number, "t", updated);
            v["created_at"] = json!(created);
            serde_json::from_value(v).expect("an issue")
        };
        // #1 is the oldest but was updated last: it must not jump ahead of newer ones.
        let issues = vec![
            made(3, "2026-01-05T00:00:00Z", "2026-01-05T00:00:00Z"),
            made(1, "2026-01-01T00:00:00Z", "2026-02-01T00:00:00Z"),
        ];
        let pulls = vec![made(2, "2026-01-03T00:00:00Z", "2026-01-03T00:00:00Z")];
        let merged = merge_mentions(issues, pulls, 2);
        let numbers: Vec<i64> = merged.iter().map(|i| i.number.get()).collect();
        assert_eq!(numbers, [3, 2]);
    }

    /// Bug this prevents: two failing pull request runs of one workflow printed as identical rows,
    /// because a pull request's run has no branch.
    #[test]
    fn a_pull_request_run_names_its_ref() {
        assert_eq!(
            run_ref(&run(1, "ci.yml@refs/pull/3/merge", "", "failure")),
            "refs/pull/3/merge"
        );
        assert_eq!(run_ref(&run(2, "ci.yml@refs/heads/main", "main", "failure")), "main");
        let at_in_name = run(3, "deploy@v2.yml@refs/pull/3/head", "", "failure");
        assert_eq!(run_ref(&at_in_name), "refs/pull/3/head");
    }

    /// Bug this prevents: a row with an empty first column, so nobody can tell which repository
    /// (or, with none, what kind of thing) it is about.
    #[test]
    fn rows_name_their_repository_and_subject_kind() {
        let row = issue_row(&issue("them/proj", 42, ""));
        assert_eq!((row[0].raw_unsafe(), row[1].raw_unsafe()), ("them/proj#42", "t"));
        let thread =
            |v: Value| -> NotificationThread { serde_json::from_value(v).expect("a thread") };
        let row = activity_row(&thread(json!({
            "id": 1,
            "repository": { "id": 1, "full_name": "them/proj" },
            "subject": { "type": "Pull", "title": "needs your review" },
        })));
        assert_eq!(
            (row[0].raw_unsafe(), row[1].raw_unsafe()),
            ("them/proj (Pull)", "needs your review")
        );
        let row = activity_row(&thread(json!({ "id": 2, "subject": { "type": "Issue" } })));
        assert_eq!(
            row[0].raw_unsafe(),
            "Issue",
            "a thread with no repository still names its kind"
        );
    }

    /// "Failing" means what is failing now: a workflow fixed by a later run on the same branch
    /// drops off, and two branches are two separate questions.
    #[test]
    fn failing_runs_keep_only_the_latest_per_workflow_and_ref() {
        let cases: [(&str, Vec<ActionWorkflowRun>, Vec<i64>); 6] = [
            (
                "fail then pass is fixed",
                vec![
                    run(2, "ci.yml@refs/heads/main", "main", "success"),
                    run(1, "ci.yml@refs/heads/main", "main", "failure"),
                ],
                vec![],
            ),
            (
                "pass then fail is failing",
                vec![
                    run(1, "ci.yml@refs/heads/main", "main", "success"),
                    run(2, "ci.yml@refs/heads/main", "main", "failure"),
                ],
                vec![2],
            ),
            (
                "two branches are kept apart",
                vec![
                    run(3, "ci.yml@refs/heads/a", "a", "failure"),
                    run(2, "ci.yml@refs/heads/b", "b", "failure"),
                    run(1, "ci.yml@refs/heads/a", "a", "success"),
                ],
                vec![3, 2],
            ),
            (
                "two workflows on one branch are kept apart",
                vec![
                    run(2, "lint.yml@refs/heads/main", "main", "cancelled"),
                    run(1, "ci.yml@refs/heads/main", "main", "failure"),
                ],
                vec![2, 1],
            ),
            (
                // Bug this prevents: pull request runs, which carry no branch, sharing one key, so
                // a newer green run on #2 hid the failing run on #1.
                "two pull requests are kept apart",
                vec![
                    run(41, "ci.yml@refs/pull/2/merge", "", "success"),
                    run(40, "ci.yml@refs/pull/1/merge", "", "failure"),
                ],
                vec![40],
            ),
            (
                // Bug this prevents: `gea status` calling a run passing that `gea ci` fails.
                "a finished run with no conclusion fails, as in gea ci",
                vec![run(5, "ci.yml@refs/heads/main", "main", "")],
                vec![5],
            ),
        ];
        for (name, runs, want) in cases {
            let got: Vec<i64> = latest_per_workflow_and_ref(runs)
                .into_iter()
                .filter(|r| r.verdict().fails())
                .map(|r| r.id.get())
                .collect();
            assert_eq!(got, want, "{name}");
        }
    }

    /// Outside a repository there is no runs section, and no request for one: `gea status` works
    /// in `/tmp`.
    #[test]
    fn no_repository_means_no_failing_runs_key() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--jq", "."], &fake, FakeGit::not_a_repo);
        assert!(board.get("failing_runs").is_none(), "{board}");
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").is_empty());

        let board = json_of(&["status", "--jq", "."], &fake, t::checkout);
        assert_eq!(board["failing_runs"]["repository"], "o/r", "{board}");
        assert_eq!(board["failing_runs"]["readable"], true, "{board}");
        let ids: Vec<&Value> =
            board["failing_runs"]["runs"].as_array().unwrap().iter().map(|r| &r["id"]).collect();
        assert_eq!(ids, [&json!(12)], "{board}");
    }

    /// `--org` narrows the dashboard to one owner, and a checkout of another owner's repository
    /// is not part of it.
    #[test]
    fn org_leaves_out_the_runs_of_another_owner() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--org", "someone-else", "--jq", "."], &fake, t::checkout);
        assert!(board.get("failing_runs").is_none(), "{board}");
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").is_empty());
        let board = json_of(&["status", "--org", "O", "--jq", "."], &fake, t::checkout);
        assert_eq!(board["failing_runs"]["repository"], "o/r", "{board}");
    }

    /// The activity section asks for unread threads only (Gitea's default adds pinned ones), and
    /// `--org` narrows it, which the route cannot do itself.
    #[test]
    fn activity_is_unread_only_and_narrowed_by_org() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--jq", "."], &fake, FakeGit::not_a_repo);
        assert_eq!(board["activity"].as_array().map(Vec::len), Some(1), "{board}");
        let calls = t::calls(&fake, "GET", "/api/v1/notifications");
        assert!(calls.iter().all(|c| c.query.contains("status-types=unread")), "{calls:?}");
        let board =
            json_of(&["status", "--org", "elsewhere", "--jq", "."], &fake, FakeGit::not_a_repo);
        assert_eq!(board["activity"], json!([]), "{board}");
        let board = json_of(&["status", "--org", "O", "--jq", "."], &fake, FakeGit::not_a_repo);
        assert_eq!(board["activity"].as_array().map(Vec::len), Some(1), "{board}");
    }

    #[test]
    fn no_runs_skips_the_runs_request() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--no-runs", "--jq", "."], &fake, t::checkout);
        assert!(board.get("failing_runs").is_none(), "{board}");
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").is_empty());
    }

    /// Bug this prevents: `--json review_requests` still reading the runs (and printing a note
    /// about them) for a section the selection leaves out.
    #[test]
    fn a_selection_without_failing_runs_skips_the_runs_request() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--json", "review_requests"], &fake, t::checkout);
        assert!(board.get("failing_runs").is_none(), "{board}");
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").is_empty());
        let board = json_of(&["status", "--json", "failing_runs"], &fake, t::checkout);
        assert_eq!(board["failing_runs"]["repository"], "o/r", "{board}");
    }

    /// Bug this prevents: a repository with Actions turned off, or a runs route that fails,
    /// making the whole dashboard fail.
    #[test]
    fn actions_disabled_is_a_note_not_an_error() {
        for code in [403, 404, 500] {
            let fake = Arc::new(server(Canned::json(code, r#"{"message":"nope"}"#)));
            let board = json_of(&["status", "--jq", "."], &fake, t::checkout);
            // Present and marked, so a script does not read "not readable" as "none failing" or
            // as "no repository was looked at".
            assert_eq!(
                board["failing_runs"],
                json!({"repository": "o/r", "readable": false, "runs": []}),
                "{code}: {board}"
            );
            assert_eq!(board["assigned_issues"][0]["number"], 1, "{board}");
        }
    }

    /// Exclusion has to reach *every* section. Filtering only the issue list would leave the
    /// excluded repository's pull requests, mentions, notifications and runs on screen, which
    /// reads as the flag half-working.
    #[test]
    fn exclusion_covers_every_section() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--jq", ".", "-e", "o/r", "-e", "X/Y"], &fake, t::checkout);
        for key in
            ["assigned_issues", "assigned_pull_requests", "review_requests", "mentions", "activity"]
        {
            assert_eq!(board[key], json!([]), "{key}: {board}");
        }
        assert!(board.get("failing_runs").is_none(), "{board}");
        // Not read and dropped: never read.
        assert!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").is_empty());
    }

    /// Bug this prevents: the excluded repository's items filling `--limit` and then being
    /// dropped, so a section showed nothing though other repositories had items for it.
    #[test]
    fn exclusion_comes_before_the_limit() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        // Every search answers the excluded repository's item first.
        let rows = json!([issue_json("o/r", 1, "excluded", ""), issue_json("x/y", 9, "kept", "")]);
        let fake =
            t::on(fake, "GET", "/api/v1/repos/issues/search", t::one_page(&rows.to_string()));
        let threads = json!([
            {"id": 1, "unread": true, "repository": {"id": 1, "full_name": "o/r"}},
            {"id": 9, "unread": true, "repository": {"id": 2, "full_name": "x/y"}},
        ]);
        let fake = Arc::new(t::on(
            fake,
            "GET",
            "/api/v1/notifications",
            t::one_page(&threads.to_string()),
        ));
        let argv = ["status", "--jq", ".", "-e", "o/r", "--limit", "1", "--no-runs"];
        let board = json_of(&argv, &fake, FakeGit::not_a_repo);
        for key in ["assigned_issues", "assigned_pull_requests", "review_requests", "mentions"] {
            let numbers: Vec<&Value> =
                board[key].as_array().unwrap().iter().map(|i| &i["number"]).collect();
            assert_eq!(numbers, [&json!(9)], "{key}: {board}");
        }
        assert_eq!(board["activity"][0]["id"], 9, "{board}");
    }

    /// Bug this prevents: the runs read as one page of 50, which an instance whose
    /// `max_response_items` is smaller cuts short without saying so, hiding a failing workflow
    /// whose latest run is further down.
    #[test]
    fn failing_runs_read_fifty_runs_whatever_the_page_size() {
        // 60 runs, newest first, in pages of 20 whatever was asked for. Only `deep.yml`'s
        // (the 45th) and `old.yml`'s (the 55th, past the 50 read) runs failed.
        let all: Vec<Value> = (1..=60)
            .rev()
            .map(|id| match 61 - id {
                45 => run_json(id, "deep.yml@refs/heads/main", "main", "failure"),
                55 => run_json(id, "old.yml@refs/heads/main", "main", "failure"),
                _ => run_json(id, "ci.yml@refs/heads/main", "main", "success"),
            })
            .collect();
        let fake = Arc::new(server_with(move |c| {
            let page: usize = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
            let rows: Vec<Value> = all.iter().skip((page - 1) * 20).take(20).cloned().collect();
            Canned::json(200, json!({"total_count": 60, "workflow_runs": rows}).to_string())
        }));
        let board = json_of(&["status", "--json", "failing_runs"], &fake, t::checkout);
        let paths: Vec<&Value> =
            board["failing_runs"]["runs"].as_array().unwrap().iter().map(|r| &r["path"]).collect();
        assert_eq!(paths, [&json!("deep.yml@refs/heads/main")], "{board}");
        // Three pages hold the 50; the fourth is never read.
        assert_eq!(t::calls(&fake, "GET", "/api/v1/repos/o/r/actions/runs").len(), 3);
    }

    /// `--json` used to hand back the API's raw objects. Typed, every key a script could have
    /// read is still there: the old sections, and every field of an item the API sent.
    #[test]
    fn json_keys_are_a_superset_of_the_old_ones() {
        let fake = Arc::new(server(runs_answer()));
        let board = json_of(&["status", "--jq", "."], &fake, FakeGit::not_a_repo);
        let keys: Vec<&str> = board.as_object().unwrap().keys().map(String::as_str).collect();
        for old in ["assigned_issues", "assigned_pull_requests", "review_requests", "activity"] {
            assert!(keys.contains(&old), "{old} is gone: {keys:?}");
        }
        let sent = issue_json("o/r", 1, "assigned issue", "");
        let typed = &board["assigned_issues"][0];
        for key in sent.as_object().unwrap().keys() {
            assert!(typed.get(key).is_some(), "the issue lost {key}: {typed}");
        }
        let sent: Value = serde_json::from_str(THREAD).unwrap();
        let typed = &board["activity"][0];
        for key in sent.as_object().unwrap().keys() {
            assert!(typed.get(key).is_some(), "the thread lost {key}: {typed}");
        }
        // The declared field table and the document agree, so `--json mentions` is accepted.
        let board = json_of(&["status", "--jq", "."], &fake, t::checkout);
        let mut keys: Vec<&str> = board.as_object().unwrap().keys().map(String::as_str).collect();
        let mut declared: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
        keys.sort_unstable();
        declared.sort_unstable();
        assert_eq!(keys, declared);
    }

    /// Bug this prevents: an unreadable runs section counted as "none failing", so a dashboard
    /// with nothing else in it printed the all-clear.
    #[test]
    fn unreadable_runs_are_not_an_all_clear() {
        let slug = RepoSlug::new("o", "r");
        let mut board = Dashboard::default();
        assert!(board.is_empty());
        board.failing_runs = Some(FailingRuns::unreadable(&slug));
        assert!(!board.is_empty());
        board.failing_runs = Some(FailingRuns { repository: slug, readable: true, runs: vec![] });
        assert!(board.is_empty());
    }

    /// Bug this prevents: `-e cli` (an owner with no repository name) matching nothing while
    /// looking like it worked, so the user keeps seeing rows they thought they had excluded.
    #[test]
    fn exclude_insists_on_owner_slash_name() {
        assert_eq!(excluded(" a/b ").unwrap(), RepoSlug::new("a", "b"));
        for bad in ["a", "a/", "/b", "a/b/c", ""] {
            assert!(excluded(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn exclusion_matches_the_full_name_and_nothing_else() {
        let excluded = [RepoSlug::new("noisy", "repo")];
        assert!(is_excluded(Some("noisy/repo"), &excluded));
        // A prefix must not match: `noisy/repo-two` is a different repository.
        assert!(!is_excluded(Some("noisy/repo-two"), &excluded));
        assert!(!is_excluded(Some("other/repo"), &excluded));
        // Gitea ignores case in owner and repository names, so `-e noisy/repo` is `Noisy/Repo`.
        assert!(is_excluded(Some("Noisy/REPO"), &excluded));
        // An item with no repository at all is never excluded, rather than always excluded.
        assert!(!is_excluded(None, &excluded));
    }

    /// An empty section is still printed. Otherwise the layout moves between runs and the reader
    /// cannot tell "no review requests" from "the review-request call failed".
    #[test]
    fn empty_sections_are_shown_as_a_dash() {
        let mut buf = Vec::new();
        write_human(&Dashboard::default(), &Term::tty(100), &mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        for heading in [
            "Assigned Issues",
            "Assigned Pull Requests",
            "Review Requests",
            "Mentions",
            "Recent Activity",
        ] {
            assert!(text.contains(heading), "{heading} missing from:\n{text}");
        }
        assert!(!text.contains("Failing runs"), "{text}");
        assert_eq!(text.matches("  -").count(), 5, "{text}");
    }

    /// The whole board, human and machine, in and out of a repository.
    #[test]
    fn status_output_contract() {
        let fake = Arc::new(server(runs_answer()));
        let runs: [&[&str]; 4] = [
            &["status"],
            &["status", "--json", "mentions", "--jq", ".mentions[].title"],
            &["status", "--json"],
            &["status", "--no-runs"],
        ];
        let mut report = t::output_report(&runs, &fake, t::checkout);
        report.push_str(&t::output_report(&[&["status"]], &fake, FakeGit::not_a_repo));
        insta::assert_snapshot!(report);
    }
}
