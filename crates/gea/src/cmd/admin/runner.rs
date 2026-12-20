//! `gea admin runner` — Actions runners registered anywhere on the instance.
//!
//! `GET /admin/actions/runners` is the only view that sees *all* of them at once: a runner can be
//! scoped to the instance, to an organization, to a user, or to a single repository, and the
//! per-scope endpoints each show only the runners registered directly against that scope. When a
//! job is stuck in `queued`, "which runners exist and are any of them online" is the first
//! question, and this is the command that answers it.
//!
//! Gitea does not say which scope a runner belongs to — its runner object carries no owner or
//! repository — so this view cannot either. `gea runner list --org`/`--user` and the
//! per-repository listing answer "whose is it" one scope at a time. Both verbs print through
//! `gea runner` (`list --admin`, `delete --admin`).

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_core::error::Result;

use crate::args::{OwnerScope, RunnerStatus, YesArg, open_enum};
use crate::cmd::runner::{self, RunnerRef};
use crate::cmd::support::{Emit, FieldTable};
use crate::global::GlobalOpts;

/// The item, not `getAdminRunners`'s `{total_count, runners}` envelope: the items are what print.
pub const OP_RUNNER: &str = "getAdminRunner";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List every runner on this instance, whatever it is scoped to
    List(ListArgs),

    /// Remove a runner's registration, so it can no longer pick up jobs
    ///
    /// This does not stop the runner process; it revokes its registration. A running job is not
    /// interrupted, but nothing new is handed to it.
    Delete(DeleteArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Only runners an administrator has disabled
    #[arg(long)]
    pub disabled: bool,

    /// Only runners whose status matches: online or offline
    #[arg(long, value_name = "STATUS", value_parser = open_enum::<RunnerStatus>(), hide_possible_values = true)]
    pub status: Option<RunnerStatus>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The runner's numeric id, as shown by `gea admin runner list`, or its name (`id:12` or
    /// `name:12` when digits could be either)
    #[arg(value_name = "RUNNER-ID")]
    pub id: RunnerRef,

    #[command(flatten)]
    pub yes: YesArg,
}

pub fn fields(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Op(OP_RUNNER),
        Cmd::Delete(_) => FieldTable::Ignored,
    }
}

pub fn writes(cmd: &Cmd) -> bool {
    matches!(cmd, Cmd::Delete(_))
}

/// `admin runner list` and `delete`: `gea runner list --admin` and `gea runner delete --admin`
/// under their first names.
pub async fn run(api: &Api, globals: &GlobalOpts, emit: &mut Emit, cmd: &Cmd) -> Result<()> {
    let runners = runner::Runners { api, scope: OwnerScope::Global };
    let term = *emit.term();
    match cmd {
        Cmd::List(a) => {
            let all = runner::ListArgs {
                scope: runner::ScopeArgs { admin: true, ..runner::ScopeArgs::default() },
                limit: None,
                disabled: a.disabled,
                status: a.status.clone(),
            };
            runner::list(&runners, &term, emit, globals, &all).await
        }
        Cmd::Delete(a) => {
            let target = a.id.clone().id_first();
            runner::delete(&runners, &term, std::slice::from_ref(&target), a.yes).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;
    use std::sync::Arc;

    const RUNNERS: &str = r#"{"total_count":3,"runners":[
        {"id":1,"name":"builder","status":"online","busy":true,
         "labels":[{"id":0,"name":"docker","type":"custom"},{"id":1,"name":"ubuntu-latest","type":"custom"}]},
        {"id":2,"name":"repo-local","status":"offline","labels":[{"name":"self-hosted"}]},
        {"id":3,"name":"org-wide","status":"online","disabled":true,"labels":[{"name":"arm64"}]}]}"#;

    #[tokio::test]
    async fn list_shows_every_scope_by_default() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/actions/runners",
            Canned::json(200, RUNNERS),
        ));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let args = ListArgs { disabled: false, status: None };
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::Ignored,
                &crate::output::Term::tty(100),
                &buf,
            );
            run(&api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
        }
        // No filter unless one was asked for.
        assert_eq!(fake.calls()[0].query_param("disabled"), None);
        insta::assert_snapshot!(buf.text());
    }

    /// Bug this prevents: `--disabled` parsing and then never reaching the wire, so the operator
    /// reads every runner believing they are the disabled ones.
    #[tokio::test]
    async fn disabled_is_sent_as_the_servers_own_filter() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/actions/runners",
            Canned::json(200, r#"{"total_count":0,"runners":[]}"#),
        ));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let args = ListArgs { disabled: true, status: None };
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::Ignored,
                &crate::output::Term::piped(),
                &buf,
            );
            run(&api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
        }
        assert_eq!(fake.calls()[0].query_param("disabled"), Some("true"));
    }

    /// Bug this prevents: one request, cut to `-L` and only then filtered by `--status`, so
    /// `--paginate` showed Gitea's first page alone and `--status online -L 2` could show no
    /// runner at all when the first two were offline.
    #[tokio::test]
    async fn the_list_walks_every_page_and_filters_before_the_limit() {
        let fake = Arc::new(testing::on_fn(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/actions/runners",
            |call| {
                let page: i64 = call.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let runners = match page {
                    1 => {
                        r#"{"id":1,"name":"a","status":"offline"},{"id":2,"name":"b","status":"offline"}"#
                    }
                    2 => {
                        r#"{"id":3,"name":"c","status":"online"},{"id":4,"name":"d","status":"online"}"#
                    }
                    _ => "",
                };
                Canned::json(200, format!(r#"{{"total_count":4,"runners":[{runners}]}}"#))
            },
        ));
        let api = testing::api(fake.clone());
        async fn listed(api: &Api, globals: GlobalOpts, status: Option<&str>) -> Vec<String> {
            let args = ListArgs { disabled: false, status: status.map(Into::into) };
            let buf = crate::output::capture::Buffer::default();
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::Ignored,
                &crate::output::Term::piped(),
                &buf,
            );
            run(api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
            buf.text().lines().filter_map(|l| l.split('\t').nth(1).map(str::to_owned)).collect()
        }

        let all = GlobalOpts { paginate: true, ..GlobalOpts::default() };
        assert_eq!(listed(&api, all, None).await, ["a", "b", "c", "d"]);
        let two = GlobalOpts { limit: Some(2), ..GlobalOpts::default() };
        assert_eq!(listed(&api, two, Some("online")).await, ["c", "d"]);
        assert_eq!(
            testing::page_requests(&fake, "/api/v1/admin/actions/runners")[..2],
            ["page=1 limit=50", "page=2 limit=50"]
        );
    }

    #[tokio::test]
    async fn status_filtering_happens_here_because_the_endpoint_has_no_such_parameter() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/actions/runners",
            Canned::json(200, RUNNERS),
        ));
        let api = testing::api(fake);
        let globals = GlobalOpts::default();
        let args = ListArgs { disabled: false, status: Some("OFFLINE".into()) };
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::Ignored,
                &crate::output::Term::piped(),
                &buf,
            );
            run(&api, &globals, &mut emit, &Cmd::List(args)).await.unwrap();
        }
        let out = buf.text();
        assert!(out.contains("repo-local"), "{out}");
        assert!(!out.contains("builder"), "{out}");
    }
}
