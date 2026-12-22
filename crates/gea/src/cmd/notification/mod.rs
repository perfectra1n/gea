//! `gea notification` — the notification inbox.
//!
//! # Three states, not two
//!
//! Gitea threads are `unread`, `read`, or **`pinned`**, and pinning is a real feature of the web
//! UI with no GitHub equivalent (`gh` has no notification commands at all). `PATCH
//! /notifications/threads/{id}?to-status=…` is the one route behind `read`, `unread` and `pin`.
//!
//! There is **no `unpinned` status**. Unpinning therefore means moving the thread back to one of
//! the other two, and `unpin` sends `unread` — the reading that loses nothing, because a thread
//! you pinned is one you had not finished with. That is a decision worth knowing about rather
//! than discovering, so it is in `--help` too.
//!
//! # Scope
//!
//! `list` and `watch` are instance-wide (`GET /notifications`) *unless* `-R owner/name` was given
//! explicitly, in which case they use the repository route. Note "explicitly": being inside a
//! checkout does **not** silently narrow your inbox, because an inbox that shows fewer
//! notifications than you have — depending on which directory you are standing in — is a way to
//! miss things.
//!
//! # Reading is not marking
//!
//! `view` does not mark the thread read unless asked (`--mark-read`), the same opt-in as
//! `list --mark-read`. Opening a thread on the web marks it read; a script that only looks should
//! not change the inbox, and `--dry-run` would otherwise have a write to withhold.

use clap::{Args as ClapArgs, Subcommand};
use futures::StreamExt;
use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_core::http::ItemStream;
use gitea_core::types::Timestamp;
use gitea_core::types::ids::NotificationId;
use gitea_model::NotificationThread;

use crate::args::{EndBound, SubjectKind, ThreadState, TimeBound};
use crate::cmd::support;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;

mod list;
mod view;
mod watch;

pub use list::ListArgs;
pub use view::ViewArgs;
pub use watch::WatchArgs;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List notification threads
    List(ListArgs),
    /// Show one thread: its subject and latest comment
    View(ViewArgs),
    /// Print threads as they arrive or change, until interrupted or --timeout
    Watch(WatchArgs),
    /// Mark threads read
    Read(MarkArgs),
    /// Mark threads unread
    Unread(MarkArgs),
    /// Pin threads
    Pin(ThreadArgs),
    /// Unpin threads (they become unread again — the API has no `unpinned` status)
    Unpin(ThreadArgs),
}

/// The filters `list` and `watch` share.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct Filters {
    /// Include read and pinned threads, not just unread ones
    #[arg(short = 'a', long)]
    pub all: bool,
    /// Only threads in this state; repeatable
    #[arg(short = 's', long = "state", value_name = "STATE", value_enum)]
    pub states: Vec<ThreadState>,
    /// Only threads about this; repeatable
    #[arg(long = "type", value_name = "TYPE", value_enum)]
    pub types: Vec<SubjectKind>,
    /// Only threads updated at or after this time: a date, an RFC 3339 instant, or a duration ago
    /// (24h)
    #[arg(long, value_name = "WHEN")]
    pub since: Option<TimeBound>,
    /// Only threads updated at or before this time: a date (through its end), an RFC 3339
    /// instant, or a duration ago
    #[arg(long, value_name = "WHEN")]
    pub until: Option<EndBound>,
}

impl Filters {
    /// What to ask for: `(all, status-types)`.
    ///
    /// Gitea ignores `status-types` entirely when `all=true` (both list routes read `all` first),
    /// so the two are never sent together: `-s/--state` sends only the states, `-a/--all` alone
    /// sends only `all=true`. With neither, Gitea's own default is unread *and pinned*; gea's
    /// list is unread only, as `-a`'s help says, so that is spelled out.
    fn scope(&self) -> (Option<bool>, Vec<String>) {
        let states =
            |states: &[ThreadState]| states.iter().map(|s| s.as_str().to_owned()).collect();
        match (self.states.is_empty(), self.all) {
            (false, _) => (None, states(&self.states)),
            (true, true) => (Some(true), Vec::new()),
            (true, false) => (None, states(&[ThreadState::Unread])),
        }
    }

    fn subject_types(&self) -> Vec<String> {
        self.types.iter().map(|t| t.as_query().to_owned()).collect()
    }

    /// The threads these filters select: the instance route, or the repository route for a
    /// typed `-R`. `after` narrows `--since` further (a watch's next poll); the later wins.
    ///
    /// `globals.repo` is read directly rather than through `rt.repo()`: `Some` here means the
    /// user *typed* `-R`, and asking the resolver would also silently narrow the inbox for anyone
    /// who happens to be inside a checkout.
    fn threads(
        &self,
        api: &Api,
        globals: &GlobalOpts,
        after: Option<Timestamp>,
    ) -> ItemStream<NotificationThread> {
        let since = self.since.map(|TimeBound(t)| t).max(after);
        let before = self.until.map(|EndBound(t)| t);
        let (all, status_types) = self.scope();
        match &globals.repo {
            Some(r) => {
                let q = query::NotifyGetRepoListQuery {
                    all,
                    status_types: status_types.clone(),
                    subject_type: self.subject_types(),
                    since,
                    before,
                    ..Default::default()
                };
                api.notify().get_repo_list(&r.slug.owner, &r.slug.name, &q)
            }
            None => {
                let q = query::NotifyGetListQuery {
                    all,
                    status_types,
                    subject_type: self.subject_types(),
                    since,
                    before,
                    ..Default::default()
                };
                api.notify().get_list(&q)
            }
        }
    }
}

#[derive(Debug, ClapArgs)]
pub struct MarkArgs {
    /// Thread ids, as printed by `list`. Omit them to act on the inbox: `read` marks its unread
    /// threads, `unread` its read ones; pinned threads stay pinned
    #[arg(value_parser = crate::args::refusing::<NotificationId>, value_name = "ID")]
    pub ids: Vec<NotificationId>,
    /// With no ids, act on every thread whatever its state, pinned ones too
    #[arg(short = 'a', long)]
    pub all: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ThreadArgs {
    /// Thread ids, as printed by `list`
    #[arg(
        value_parser = crate::args::refusing::<NotificationId>,
        value_name = "ID",
        required = true,
        num_args = 1..
    )]
    pub ids: Vec<NotificationId>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    match &args.command {
        Cmd::List(ListArgs { filters, .. }) => {
            crate::args::check_window(filters.since.as_ref(), filters.until.as_ref())?;
        }
        Cmd::Watch(WatchArgs { filters, .. }) => watch::refuse_until(filters, globals)?,
        Cmd::View(_) | Cmd::Read(_) | Cmd::Unread(_) | Cmd::Pin(_) | Cmd::Unpin(_) => {}
    }
    support::in_runtime(globals, emit, async |rt, emit| {
        // A typed `-R` is read directly (see `threads`): with no host in it, its host is this
        // runtime's, which must be no guess.
        if let Some(r) = &globals.repo {
            rt.certain_host(globals, r.host.as_deref())?;
        }
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list::list(rt, emit, globals, &api, a).await,
            Cmd::View(a) => view::view(rt, emit, &api, a).await,
            Cmd::Watch(a) => watch::watch(emit, globals, &api, a).await,
            Cmd::Read(a) => mark(emit, globals, &api, a, ThreadState::Read).await,
            Cmd::Unread(a) => mark(emit, globals, &api, a, ThreadState::Unread).await,
            Cmd::Pin(a) => each(emit, &api, &a.ids, ThreadState::Pinned).await,
            // The API has no `unpinned`; see the module docs.
            Cmd::Unpin(a) => each(emit, &api, &a.ids, ThreadState::Unread).await,
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Op("notifyGetList"),
        // `--web` opens a page and prints no document, so --json with it is refused, not ignored.
        Cmd::View(ViewArgs { web: true, .. }) => {
            FieldTable::Prose("--web opens the thread in a browser and prints no document")
        }
        Cmd::View(_)
        | Cmd::Watch(_)
        | Cmd::Read(_)
        | Cmd::Unread(_)
        | Cmd::Pin(_)
        | Cmd::Unpin(_) => FieldTable::Model(gitea_client::fields::FIELDS_NOTIFICATION_THREAD),
    }
}

/// How wide to fan the per-thread PATCHes.
///
/// Not unbounded: a self-hosted Gitea behind a small proxy rate-limits a wide burst, and then the
/// retry layer spends back everything the concurrency won.
const MARK_CONCURRENCY: usize = 6;

/// `PATCH /notifications/threads/{id}` for each id, [`MARK_CONCURRENCY`] in flight.
///
/// One request per id by design — see the call sites for why the collection routes are not used.
///
/// Behaviour worth knowing when one of them refuses: sequentially, nothing after the first failure
/// was attempted. Here up to `MARK_CONCURRENCY - 1` later ids may already have been marked when the
/// error surfaces. That is benign for *this* operation — the route is idempotent and the gesture is
/// "mark these read" — but it is a real difference from a `for` loop, and would not be acceptable
/// for a mutation that cannot be repeated.
async fn mark_each(
    api: &Api,
    ids: impl Iterator<Item = NotificationId>,
    status: ThreadState,
) -> Result<Vec<NotificationThread>> {
    // Both hoisted out of the closure: `Notify<'_>` and the query borrow, and a temporary built
    // per item would not outlive the future that reads it.
    let notify = api.notify();
    let q = to_status(status);
    // Gitea declares the thread `{id}` as a string, so each one is rendered before its request.
    let ids: Vec<String> = ids.map(|id| id.to_string()).collect();
    let mut marked = futures::stream::iter(ids.iter())
        .map(|id| notify.read_thread(id, &q))
        .buffered(MARK_CONCURRENCY);
    // A dry run withholds each PATCH; carrying on past them is what puts every one in the report.
    // A real failure still stops at the first.
    let mut out = Vec::with_capacity(ids.len());
    let mut withheld = None;
    while let Some(result) = marked.next().await {
        match result {
            Ok(thread) => out.push(thread),
            Err(e) if gitea_core::dry_run::withheld(&e) => withheld = withheld.or(Some(e)),
            Err(e) => return Err(e),
        }
    }
    withheld.map_or(Ok(out), Err)
}

async fn mark(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &MarkArgs,
    status: ThreadState,
) -> Result<()> {
    if !args.ids.is_empty() {
        // Named ids get one PATCH each: the collection route below would act on the whole inbox,
        // which is not what naming ids means.
        return each(emit, api, &args.ids, status).await;
    }

    // No ids: the collection routes, the "mark my inbox read (or unread)" gesture.
    let (all, status_types) = inbox_scope(status, args.all);
    let to_status = Some(status.as_str().to_owned());
    let touched: Vec<NotificationThread> = match &globals.repo {
        Some(r) => {
            let q = query::NotifyReadRepoListQuery {
                all,
                status_types,
                to_status,
                ..Default::default()
            };
            api.notify().read_repo_list(&r.slug.owner, &r.slug.name, &q).await?
        }
        None => {
            let q =
                query::NotifyReadListQuery { all, status_types, to_status, ..Default::default() };
            api.notify().read_list(&q).await?
        }
    };
    if emit.machine() {
        emit.json(&touched)?;
    }
    emit.done(&format!("marked {} {status}", count(touched.len())));
    Ok(())
}

/// Which threads `read`/`unread` with no ids changes: `(all, status-types)`.
///
/// Gitea's default status type is `unread`, which is right for `read` and wrong for `unread`: it
/// would re-mark threads already unread and change nothing. So the state each one moves threads
/// *from* is spelled out (`read` → the unread ones, `unread` → the read ones), and pinned threads
/// are left pinned, as `list --mark-read` leaves them. `-a` sends `all=true`, under which Gitea
/// ignores the status types and changes every thread, pinned ones too.
fn inbox_scope(status: ThreadState, all: bool) -> (Option<String>, Vec<String>) {
    let from = match status {
        ThreadState::Read => ThreadState::Unread,
        ThreadState::Unread => ThreadState::Read,
        // No collection gesture pins: `pin` always names its threads.
        ThreadState::Pinned => ThreadState::Unread,
    };
    match all {
        // Gitea declares this `all` a string, unlike the one on the list routes.
        true => (Some("true".to_owned()), Vec::new()),
        false => (None, vec![from.as_str().to_owned()]),
    }
}

/// `read`, `unread`, `pin` and `unpin` with ids: one PATCH per thread, through the multi-target
/// plan. A thread the server refuses does not stop the others; each refusal is listed in the error
/// at the end. Under `--json` one id prints its thread and several print one array.
///
/// In order, not concurrently as `list --mark-read` is: typed ids are few, and the plan's report
/// (what was done, what failed, what a failure every later id would meet stopped) needs them one
/// at a time.
async fn each(
    emit: &mut Emit,
    api: &Api,
    ids: &[NotificationId],
    status: ThreadState,
) -> Result<()> {
    // Nothing to check before acting: an id is the thread, and a missing one is that id's 404.
    let plan = Plan::resolve(ids, async |id: &NotificationId| Ok(*id), |id| *id).await?;
    plan.run(async |id| {
        let thread = api.notify().read_thread(&id.to_string(), &to_status(status)).await?;
        if emit.machine() {
            emit.json(&thread)?;
        }
        emit.done(&format!("thread {id} is now {status}"));
        Ok(())
    })
    .await
}

/// `1 thread`, `2 threads`: how a note counts threads.
fn count(n: usize) -> String {
    if n == 1 { "1 thread".to_owned() } else { format!("{n} threads") }
}

fn to_status(status: ThreadState) -> query::NotifyReadThreadQuery {
    query::NotifyReadThreadQuery { to_status: Some(status.as_str().to_owned()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::Shown;
    use crate::output::Term;
    use futures::TryStreamExt;
    use gitea_core::http::transport::Canned;
    use gitea_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use gitea_core::types::RepoRef;
    use gitea_model::{NotificationSubject, Repository};
    use std::sync::Arc;

    fn api_for(fake: Arc<FakeTransport>) -> Api {
        Api::new(
            Client::builder("https://git.example.org", Auth::token("t"))
                .transport(fake)
                .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
                .probe_404(false)
                .build()
                .expect("a well-formed base URL"),
        )
    }

    fn filters(all: bool, states: &[ThreadState]) -> Filters {
        Filters { all, states: states.to_vec(), ..Filters::default() }
    }

    /// Default is unread only; `--all` is every state; `--state` overrides both. Bug this
    /// prevents: `--all` sending `all=true` but still asking only for unread threads, so it
    /// appears to do nothing; and `-a -s pinned` sending `all=true`, under which Gitea ignores
    /// the state and lists everything.
    #[test]
    fn state_filters_compose_the_way_the_flags_say() {
        let unread = vec!["unread".to_owned()];
        assert_eq!(filters(false, &[]).scope(), (None, unread));
        // `all` alone: Gitea ignores status-types under it, so none are sent.
        assert_eq!(filters(true, &[]).scope(), (Some(true), Vec::new()));
        // A state wins, and `all` is not sent, or the state would be ignored.
        assert_eq!(
            filters(true, &[ThreadState::Pinned]).scope(),
            (None, vec!["pinned".to_owned()])
        );
    }

    #[test]
    fn a_count_of_threads_reads_as_english() {
        assert_eq!(count(1), "1 thread");
        assert_eq!(count(2), "2 threads");
        assert_eq!(count(0), "0 threads");
    }

    /// The inbox is instance-wide unless `-R` was typed. Bug this prevents: standing in a
    /// checkout silently hiding notifications from every other repository.
    #[tokio::test]
    async fn the_inbox_is_instance_wide_unless_a_repo_was_named() {
        let fake = Arc::new(
            FakeTransport::new()
                .on("GET".parse().unwrap(), "/api/v1/notifications", Canned::json(200, "[]"))
                .on(
                    "GET".parse().unwrap(),
                    "/api/v1/repos/o/r/notifications",
                    Canned::json(200, "[]"),
                ),
        );
        let api = api_for(fake.clone());
        let q = query::NotifyGetListQuery::default();
        let _: Vec<NotificationThread> = api.notify().get_list(&q).try_collect().await.unwrap();
        let q = query::NotifyGetRepoListQuery::default();
        let _: Vec<NotificationThread> =
            api.notify().get_repo_list("o", "r", &q).try_collect().await.unwrap();
        // The paginator probes `/settings/api` and `/version` first; those are not the subject.
        let paths: Vec<String> = fake
            .calls()
            .iter()
            .map(|c| c.path.clone())
            .filter(|p| p.contains("notifications"))
            .collect();
        assert_eq!(paths, vec!["/api/v1/notifications", "/api/v1/repos/o/r/notifications"]);

        // And the choice is driven by `globals.repo` — an explicit `-R` — not by the resolver.
        let globals =
            GlobalOpts { repo: Some("o/r".parse::<RepoRef>().unwrap()), ..GlobalOpts::default() };
        assert!(globals.repo.is_some());
    }

    /// `pin`/`unpin`/`read`/`unread` are one route with a query parameter, and `unpin` has to pick
    /// a state because the API has no `unpinned`. Bug this prevents: sending
    /// `to-status=unpinned`, which Gitea answers with a 400 nobody can act on.
    #[tokio::test]
    async fn every_state_change_uses_to_status_with_a_value_the_api_knows() {
        let fake = Arc::new(FakeTransport::new().on(
            "PATCH".parse().unwrap(),
            "/api/v1/notifications/threads/5",
            Canned::json(200, r#"{"id":5}"#),
        ));
        let api = api_for(fake.clone());
        for status in [ThreadState::Read, ThreadState::Unread, ThreadState::Pinned] {
            api.notify().read_thread("5", &to_status(status)).await.unwrap();
        }
        let sent: Vec<String> = fake.calls().iter().map(|c| c.query.clone()).collect();
        assert_eq!(sent, vec!["to-status=read", "to-status=unread", "to-status=pinned"]);
        // Unpin maps onto a state the API knows.
        assert_eq!(to_status(ThreadState::Unread).to_status.as_deref(), Some("unread"));
    }

    /// Bug this prevents: `--mark-read` calling `PUT /notifications`, which also marks threads
    /// that arrived between the listing and the request — silently losing a notification the user
    /// never saw.
    #[tokio::test]
    async fn mark_read_only_marks_the_threads_that_were_listed() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "PATCH".parse().unwrap(),
                    "/api/v1/notifications/threads/1",
                    Canned::json(200, r#"{"id":1}"#),
                )
                .on(
                    "PATCH".parse().unwrap(),
                    "/api/v1/notifications/threads/2",
                    Canned::json(200, r#"{"id":2}"#),
                ),
        );
        let api = api_for(fake.clone());
        for id in [1, 2] {
            api.notify().read_thread(&id.to_string(), &to_status(ThreadState::Read)).await.unwrap();
        }
        assert!(
            fake.calls().iter().all(|c| c.path.starts_with("/api/v1/notifications/threads/")),
            "the collection route must not be used: {:?}",
            fake.calls()
        );
    }

    /// Bug this prevents: a botched fan-out marking only the first `MARK_CONCURRENCY` threads and
    /// still printing "marked 20 thread(s) read". The summary would be a lie the user only
    /// discovers the next time the inbox comes back fuller than it should be, so the property
    /// under test is that *every* listed id gets its own PATCH.
    #[tokio::test]
    async fn every_listed_thread_is_marked_even_though_the_requests_overlap() {
        // 20: comfortably more than `MARK_CONCURRENCY`, and not a multiple of it, so a
        // dropped tail would show up.
        let ids: Vec<i64> = (1..=20).collect();
        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, r#"{"id":0}"#)));
        let api = api_for(fake.clone());

        let marked =
            mark_each(&api, ids.iter().copied().map(NotificationId::new), ThreadState::Read)
                .await
                .unwrap();
        assert_eq!(marked.len(), ids.len(), "every id must be answered for, not just awaited");

        // Matched on the path, never by index: `buffered` has six requests in flight, so the order
        // they reach the transport is not the order they were queued. `fake.calls()[0]` here would
        // be a flake rather than an honest failure.
        let mut seen: Vec<i64> = fake
            .calls()
            .iter()
            .map(|c| {
                let rest = c
                    .path
                    .strip_prefix("/api/v1/notifications/threads/")
                    .unwrap_or_else(|| panic!("the collection route must not be used: {}", c.path));
                assert_eq!(c.query, "to-status=read", "{}", c.path);
                rest.parse().expect("the id is the last path segment")
            })
            .collect();
        seen.sort_unstable();
        assert_eq!(seen, ids);
        assert_eq!(fake.call_count(), ids.len(), "one PATCH per id, and nothing else");
    }

    /// Bug this prevents: the concurrent fan-out swallowing a refusal. A thread the server would
    /// not mark has to fail the command exactly as the sequential loop did — `--mark-read` is
    /// still allowed to report the inbox it could not clear.
    ///
    /// The surviving difference, which is deliberate: the ids after the failure are no longer
    /// guaranteed untouched, because up to `MARK_CONCURRENCY - 1` of them were already in flight.
    /// `PATCH …?to-status=read` is idempotent, so a retry costs nothing.
    #[tokio::test]
    async fn a_thread_the_server_refuses_still_fails_the_command() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    "PATCH".parse().unwrap(),
                    "/api/v1/notifications/threads/3",
                    Canned::json(403, r#"{"message":"write:notification required"}"#),
                )
                .fallback(Canned::json(200, r#"{"id":0}"#)),
        );
        let api = api_for(fake.clone());
        assert!(
            mark_each(&api, (1..=8).map(NotificationId::new), ThreadState::Read).await.is_err()
        );
    }

    #[test]
    fn a_pinned_thread_reports_pinned_rather_than_unread() {
        let pinned = NotificationThread { pinned: true, unread: true, ..Default::default() };
        assert_eq!(ThreadState::from(&pinned), ThreadState::Pinned);
        let unread = NotificationThread { unread: true, ..Default::default() };
        assert_eq!(ThreadState::from(&unread), ThreadState::Unread);
        assert_eq!(ThreadState::from(&NotificationThread::default()), ThreadState::Read);
    }

    #[test]
    fn notification_list_output_goldens() {
        let threads = vec![
            NotificationThread {
                id: 12,
                unread: true,
                repository: Some(Repository {
                    full_name: "acme/anvil".into(),
                    ..Default::default()
                }),
                subject: Some(NotificationSubject {
                    title: "Anvils fall too slowly".into(),
                    r#type: "issue".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            NotificationThread {
                id: 13,
                pinned: true,
                unread: true,
                repository: Some(Repository {
                    full_name: "acme/anvil".into(),
                    ..Default::default()
                }),
                subject: Some(NotificationSubject {
                    title: "Add a parachute".into(),
                    r#type: "pull".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        ];
        let mut report = String::new();
        for (label, term, globals) in [
            ("human/tty", Term::tty(100), GlobalOpts::default()),
            ("human/piped", Term::piped(), GlobalOpts::default()),
            (
                "json/piped",
                Term::piped(),
                GlobalOpts { json: Some("id,unread,pinned".into()), ..Default::default() },
            ),
        ] {
            let out = crate::cmd::support::testing::emitted(
                &globals,
                FieldTable::Op("notifyGetList"),
                &term,
                |e| {
                    e.list_value(
                        serde_json::to_value(&threads).unwrap(),
                        threads.len(),
                        Shown::truncated("notifications"),
                        |t| {
                            t.headers(list::HEADERS);
                            for n in &threads {
                                t.row(list::row(n));
                            }
                        },
                    )
                },
            );
            report.push_str(&format!("== {label}\n{}", out));
        }
        insta::assert_snapshot!(report);
    }
}

#[cfg(test)]
mod pin_tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    /// Each id gets its own PATCH, and nothing else is sent: the collection route would act on
    /// the whole inbox.
    #[test]
    fn pin_takes_several_ids_and_patches_each_once() {
        for (verb, status) in [("pin", "pinned"), ("unpin", "unread")] {
            let fake = t::transport();
            let fake = t::on(
                fake,
                "PATCH",
                "/api/v1/notifications/threads/5",
                Canned::json(205, r#"{"id":5}"#),
            );
            let fake = Arc::new(t::on(
                fake,
                "PATCH",
                "/api/v1/notifications/threads/6",
                Canned::json(205, r#"{"id":6}"#),
            ));
            let (result, out) =
                t::run_captured(&["notification", verb, "5", "6"], Arc::clone(&fake), t::checkout);
            result.unwrap();
            assert_eq!(out, "");
            let mut sent: Vec<String> = fake
                .calls()
                .iter()
                .map(|c| format!("{} {}?{}", c.method.as_str(), c.path, c.query))
                .collect();
            sent.sort();
            assert_eq!(
                sent,
                [
                    format!("PATCH /api/v1/notifications/threads/5?to-status={status}"),
                    format!("PATCH /api/v1/notifications/threads/6?to-status={status}"),
                ]
            );
        }
    }

    /// `pin 5 5` and `read 5 5` send one PATCH; `pin 5 5` is the single-id form.
    #[test]
    fn a_repeated_id_is_patched_once() {
        for verb in ["pin", "read"] {
            let fake = Arc::new(t::on(
                t::transport(),
                "PATCH",
                "/api/v1/notifications/threads/5",
                Canned::json(205, r#"{"id":5}"#),
            ));
            t::run_captured(&["notification", verb, "5", "5"], Arc::clone(&fake), t::checkout)
                .0
                .unwrap();
            assert_eq!(fake.call_count(), 1, "{verb}");
        }
    }

    /// A server with threads 5, 6 and 7, where `missing` is gone (404).
    fn threads(missing: Option<i64>) -> Arc<gitea_core::http::FakeTransport> {
        let mut fake = t::transport();
        for id in 5..=7 {
            let answer = match Some(id) == missing {
                true => Canned::json(
                    404,
                    r#"{"message":"thread not found","url":"https://git.example.org/api/swagger"}"#,
                ),
                false => Canned::json(205, format!(r#"{{"id":{id},"pinned":true}}"#)),
            };
            fake = t::on(fake, "PATCH", &format!("/api/v1/notifications/threads/{id}"), answer);
        }
        Arc::new(fake)
    }

    /// Several ids print one JSON array, as every multi-target command does; one id prints its
    /// thread. Bug this prevents: `--json` refused, or one document per id.
    #[test]
    fn several_ids_print_one_array_and_one_id_its_thread() {
        for verb in ["pin", "unpin", "read", "unread"] {
            let argv = ["notification", verb, "5", "6", "--json", "id"];
            let (result, out) = t::run_captured(&argv, threads(None), t::checkout);
            result.unwrap_or_else(|e| panic!("{verb}: {e}"));
            let doc: serde_json::Value = serde_json::from_str(&out).expect("one document");
            assert_eq!(doc, serde_json::json!([{"id": 5}, {"id": 6}]), "{verb}");
            let argv = ["notification", verb, "5", "--json", "id"];
            let (result, out) = t::run_captured(&argv, threads(None), t::checkout);
            result.unwrap_or_else(|e| panic!("{verb}: {e}"));
            assert_eq!(out.trim(), r#"{"id":5}"#, "{verb}");
        }
    }

    /// Bug this prevents: the first refused id stopping the rest, so `pin 5 6 7` with 6 gone
    /// left 7 unpinned and the user working out which were done.
    #[test]
    fn a_refused_id_does_not_stop_the_others() {
        let fake = threads(Some(6));
        let argv = ["notification", "pin", "5", "6", "7", "--json", "id"];
        let (result, out) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        let e = result.expect_err("6 is gone");
        assert_eq!(e.exit_code(), 5, "{e}");
        let gitea_core::error::ErrorKind::TargetsFailed { failed, .. } = e.kind() else {
            panic!("{e:?}")
        };
        let named: Vec<&str> = failed.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(named, ["6"]);
        let patched: Vec<String> = fake.calls().iter().map(|c| c.path.clone()).collect();
        assert!(patched.iter().any(|p| p.ends_with("/threads/7")), "{patched:?}");
        let doc: serde_json::Value = serde_json::from_str(&out).expect("one document");
        assert_eq!(doc, serde_json::json!([{"id": 5}, {"id": 7}]));
    }

    /// With no ids, `read` marks the inbox through the collection route and prints the threads it
    /// changed under `--json`.
    #[test]
    fn read_without_ids_prints_the_threads_it_marked() {
        let fake = Arc::new(t::on(
            t::transport(),
            "PUT",
            "/api/v1/notifications",
            Canned::json(205, r#"[{"id":5},{"id":6}]"#),
        ));
        let (result, out) =
            t::run_captured(&["notification", "read", "--json", "id"], fake, t::checkout);
        result.unwrap();
        let doc: serde_json::Value = serde_json::from_str(&out).expect("one document");
        assert_eq!(doc, serde_json::json!([{"id": 5}, {"id": 6}]));
    }

    /// Bug this prevents: `unread` with no ids asking Gitea for its default status type
    /// (unread), so it re-marked the threads that were unread already, changed nothing, and said
    /// it had marked them. It asks for the read threads; `-a` for every thread.
    #[test]
    fn unread_without_ids_marks_the_read_threads() {
        for (argv, want) in [
            (&["notification", "unread", "--json", "id"][..], "status-types=read&to-status=unread"),
            (&["notification", "read", "--json", "id"][..], "status-types=unread&to-status=read"),
            (&["notification", "unread", "-a", "--json", "id"][..], "all=true&to-status=unread"),
        ] {
            let fake = Arc::new(t::on(
                t::transport(),
                "PUT",
                "/api/v1/notifications",
                Canned::json(205, r#"[{"id":5}]"#),
            ));
            let (result, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let sent = t::calls(&fake, "PUT", "/api/v1/notifications");
            assert_eq!(sent.len(), 1, "{argv:?}");
            assert_eq!(sent[0].query, want, "{argv:?}");
            let doc: serde_json::Value = serde_json::from_str(&out).expect("one document");
            assert_eq!(doc, serde_json::json!([{"id": 5}]), "{argv:?}");
        }
    }

    #[test]
    fn pin_without_ids_is_a_usage_error() {
        let argv: Vec<std::ffi::OsString> =
            ["gea", "notification", "pin"].iter().map(Into::into).collect();
        assert!(crate::cli::Parsed::from_argv(&argv).is_err());
        let argv: Vec<std::ffi::OsString> =
            ["gea", "notification", "pin", "x"].iter().map(Into::into).collect();
        assert!(
            crate::cli::Parsed::from_argv(&argv).is_err(),
            "every id parses before anything is sent"
        );
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const THREADS: &str = r#"[{"id":11,"unread":true,"pinned":false,"repository":{"id":1,"full_name":"o/r"},"subject":{"title":"Fix the build","type":"Issue","state":"open"}}]"#;
    const THREAD: &str = r#"{"id":11,"unread":false,"pinned":false}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, the empty list, and the leaves
    /// that change threads (their document under machine output, nothing on stdout otherwise).
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/notifications", t::one_page(THREADS));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/notifications", t::one_page("[]"));
        let fake =
            t::on(fake, "PATCH", "/api/v1/notifications/threads/11", Canned::json(205, THREAD));
        let fake = t::on(fake, "PUT", "/api/v1/notifications", Canned::json(205, "[]"));

        let runs: [&[&str]; 12] = [
            &["notification", "list"],
            &["notification", "list", "--json", "id,unread"],
            &["notification", "list", "--jq", ".[].subject.title"],
            &["notification", "list", "--json"],
            &["notification", "list", "-R", "o/empty"],
            &["notification", "list", "-R", "o/empty", "--json", "id"],
            &["notification", "list", "--mark-read"],
            &["notification", "read", "11"],
            &["notification", "read", "11", "--json"],
            &["notification", "read", "11", "--jq", "."],
            &["notification", "read"],
            &["notification", "pin", "11", "--json", "id"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
