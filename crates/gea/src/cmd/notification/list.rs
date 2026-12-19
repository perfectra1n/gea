//! `gea notification list`.

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::error::Result;
use gitea_core::types::ids::NotificationId;
use gitea_model::NotificationThread;

use super::{Filters, mark_each};
use crate::args::ThreadState;
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::{Emit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    #[command(flatten)]
    pub filters: Filters,
    /// Maximum number of threads (default 30). The long form is the global `--limit`
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,
    /// Mark everything that was listed as read, once it has been printed
    #[arg(long = "mark-read")]
    pub mark_read: bool,
}

/// The columns of a thread, shared by `list` and `watch`.
pub(super) const HEADERS: [&str; 6] = ["ID", "STATE", "REPOSITORY", "TYPE", "SUBJECT", "UPDATED"];

/// One thread as [`HEADERS`] lays it out.
pub(super) fn row(n: &NotificationThread) -> [String; 6] {
    [
        n.id.to_string(),
        ThreadState::from(n).to_string(),
        n.repository.as_ref().map(|r| r.full_name.clone()).unwrap_or_default(),
        n.subject.as_ref().map(|s| s.r#type.as_str().to_owned()).unwrap_or_default(),
        n.subject.as_ref().map(|s| s.title.clone()).unwrap_or_default(),
        support::render::ago(n.updated_at.as_ref(), Blank::Empty),
    ]
}

pub(super) async fn list(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    args: &ListArgs,
) -> Result<()> {
    let window = support::Window::new(args.limit, globals);
    let threads: Vec<NotificationThread> =
        window.drain(args.filters.threads(api, globals, None)).await?;

    emit.list_value(
        support::to_value(&threads)?,
        threads.len(),
        Shown::truncated("notifications"),
        |t| {
            t.headers(HEADERS);
            for n in &threads {
                t.row(row(n));
            }
        },
    )?;

    if args.mark_read {
        // After printing, and one thread at a time by id: `PUT /notifications` would also mark
        // threads that arrived *between* the listing and now, which is exactly how a notification
        // is lost. Only what the user just saw is marked.
        //
        // Concurrently, but still one PATCH per listed id, so that guarantee is untouched — the
        // set of threads is still exactly the set that was printed. A default listing is 30
        // threads, and 30 serial round trips against a self-hosted instance across a WAN is the
        // whole cost of the flag.
        //
        // `buffered`, never `buffer_unordered`: with the unordered form the error that surfaces is
        // whichever request *finished* first, which is nondeterministic run to run. `buffered`
        // yields in input order, so the reported failure is the first listed thread that refused —
        // the same one the sequential loop reported.
        mark_each(api, threads.iter().map(|n| NotificationId::new(n.id)), ThreadState::Read)
            .await?;
        support::note(rt.term(), &format!("marked {} read", super::count(threads.len())));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const THREADS: &str =
        r#"[{"id":1,"unread":true},{"id":2,"unread":true},{"id":3,"unread":true}]"#;

    fn server() -> Arc<FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on_fn(fake, "GET", "/api/v1/notifications", |c| t::paged(c, THREADS));
        Arc::new(t::on_fn(fake, "GET", "/api/v1/repos/o/r/notifications", |c| t::paged(c, THREADS)))
    }

    fn first_query(fake: &FakeTransport, path: &str) -> String {
        let calls = t::calls(fake, "GET", path);
        calls.first().unwrap_or_else(|| panic!("no request to {path}")).query.replace("%3A", ":")
    }

    const FILTERS: [&str; 7] = [
        "--type",
        "pull",
        "--type",
        "issue",
        "--since",
        "2026-01-01T00:00:00Z",
        "--until=2026-02-01T00:00:00Z",
    ];

    #[test]
    fn type_and_time_filters_reach_the_query() {
        let fake = server();
        let mut argv = vec!["notification", "list"];
        argv.extend(FILTERS);
        t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap();
        let q = first_query(&fake, "/api/v1/notifications");
        for want in [
            "subject-type=pull",
            "subject-type=issue",
            "since=2026-01-01T00:00:00Z",
            "before=2026-02-01T00:00:00Z",
            "status-types=unread",
        ] {
            assert!(q.contains(want), "{want} missing from {q}");
        }
    }

    /// `all=true` makes Gitea ignore `status-types`, so a state is never sent with it.
    #[test]
    fn a_state_is_never_sent_with_all() {
        let fake = server();
        t::run_captured(
            &["notification", "list", "-a", "-s", "pinned"],
            Arc::clone(&fake),
            t::checkout,
        )
        .0
        .unwrap();
        let q = first_query(&fake, "/api/v1/notifications");
        assert!(q.contains("status-types=pinned") && !q.contains("all="), "{q}");
        let fake = server();
        t::run_captured(&["notification", "list", "-a"], Arc::clone(&fake), t::checkout).0.unwrap();
        let q = first_query(&fake, "/api/v1/notifications");
        assert!(q.contains("all=true") && !q.contains("status-types"), "{q}");
    }

    #[test]
    fn a_backwards_window_is_refused_before_any_request() {
        let fake = server();
        let argv = ["notification", "watch", "--since", "2026-02-01", "--until", "2026-01-01"];
        let e = t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(fake.calls().is_empty());
    }

    #[test]
    fn filters_reach_the_repository_route_with_a_typed_repo() {
        let fake = server();
        let mut argv = vec!["notification", "list", "-R", "o/r"];
        argv.extend(FILTERS);
        t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap();
        assert!(t::calls(&fake, "GET", "/api/v1/notifications").is_empty());
        let q = first_query(&fake, "/api/v1/repos/o/r/notifications");
        for want in
            ["subject-type=pull", "since=2026-01-01T00:00:00Z", "before=2026-02-01T00:00:00Z"]
        {
            assert!(q.contains(want), "{want} missing from {q}");
        }
    }

    #[test]
    fn list_honours_local_limit_and_page() {
        let fake = server();
        let ids = |argv: &[&str]| {
            let (result, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            result.unwrap();
            out
        };
        assert_eq!(ids(&["notification", "list", "-L", "2", "--jq", ".[].id"]), "1\n2\n");
        assert_eq!(
            ids(&["notification", "list", "-L", "2", "--page", "2", "--jq", ".[].id"]),
            "3\n"
        );
    }
}
