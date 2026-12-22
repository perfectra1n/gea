//! `gea block` — the users you (or an organization you run) have blocked.
//!
//! `gh` has nothing here at all. Gitea has two parallel collections, and `--org` is what picks
//! between them:
//!
//! ```text
//! GET /user/blocks  ·  PUT /user/blocks/{username}  ·  DELETE /user/blocks/{username}
//! GET /orgs/{org}/blocks  ·  PUT /orgs/{org}/blocks/{u}  ·  DELETE /orgs/{org}/blocks/{u}
//! ```
//!
//! The listing answers with full `User` objects, so `list` needs no follow-up lookups and its
//! `--json` fields are `User`'s own. Blocking takes an optional `--note`, which Gitea stores
//! alongside the block and shows in the web UI's blocklist.

use crate::output::table::Cell;
use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_client::gitea_model::User;
use gitea_core::error::Result;

use crate::args::UserArg;
use crate::cmd::support::{self, Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

const OP_LIST: &str = "userListBlocks";

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List blocked accounts
    List(ScopeArgs),
    /// Block an account
    Add(BlockArgs),
    /// Unblock an account
    Remove(WhoArgs),
}

/// Whose blocklist: yours, or an organization's.
#[derive(Debug, Clone, ClapArgs)]
pub struct ScopeArgs {
    /// Act on this organization's blocklist instead of your own account's
    #[arg(long, value_name = "NAME")]
    pub org: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct WhoArgs {
    /// The account to block or unblock
    #[arg(value_name = "USER")]
    pub user: UserArg,

    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct BlockArgs {
    #[command(flatten)]
    pub who: WhoArgs,

    /// A private note to keep with the block, shown in the web UI's blocklist
    #[arg(long, value_name = "TEXT")]
    pub note: Option<String>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let table = match &args.command {
        Cmd::List(_) => FieldTable::Op(OP_LIST),
        // Blocking and unblocking answer 204.
        Cmd::Add(_) | Cmd::Remove(_) => FieldTable::Ignored,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, table)? else { return Ok(()) };

    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let api = support::api(&rt);
        let mut emit = emit.bind(rt.term());

        match &args.command {
            Cmd::List(scope) => list(&api, scope.org.as_deref(), globals, &mut emit).await,
            Cmd::Add(b) => {
                let user = b.who.user.resolve(&api).await?;
                block(&api, &user, &b.who.scope, b.note.as_deref()).await?;
                emit.done(&format!("blocked {user} {}", whose(b.who.scope.org.as_deref())));
                Ok(())
            }
            Cmd::Remove(w) => {
                let user = w.user.resolve(&api).await?;
                match &w.scope.org {
                    Some(org) => api.org().organization_unblock_user(org, &user).await?,
                    None => api.user().unblock_user(&user).await?,
                }
                emit.done(&format!("unblocked {user} {}", whose(w.scope.org.as_deref())));
                Ok(())
            }
        }
    })
}

async fn block(api: &Api, user: &str, scope: &ScopeArgs, note: Option<&str>) -> Result<()> {
    match &scope.org {
        Some(org) => {
            let mut q = gitea_client::query::OrganizationBlockUserQuery::default();
            if let Some(n) = note {
                q = q.with_note(n);
            }
            api.org().organization_block_user(org, user, &q).await
        }
        None => {
            let mut q = gitea_client::query::UserBlockUserQuery::default();
            if let Some(n) = note {
                q = q.with_note(n);
            }
            api.user().block_user(user, &q).await
        }
    }
}

async fn list(api: &Api, org: Option<&str>, globals: &GlobalOpts, emit: &mut Emit) -> Result<()> {
    let blocked = match org {
        Some(org) => {
            let q = gitea_client::query::OrganizationListBlocksQuery::default();
            let ops = api.org();
            support::fetch(globals, None, ops.organization_list_blocks(org, &q), |p| {
                ops.organization_list_blocks_page(org, &q, p)
            })
            .await?
        }
        None => {
            let q = gitea_client::query::UserListBlocksQuery::default();
            let ops = api.user();
            support::fetch(globals, None, ops.list_blocks(&q), |p| ops.list_blocks_page(&q, p))
                .await?
        }
    };

    let shown = blocked.counted("blocked accounts");
    let blocked: Vec<User> = blocked.items;
    emit.list(&blocked, shown, |table| {
        table.headers(["USER", "NAME"]);
        for u in &blocked {
            table.row([Cell::name(u.login.clone()), Cell::prose(u.full_name.clone())]);
        }
    })
}

fn whose(org: Option<&str>) -> String {
    match org {
        Some(org) => format!("for {org}"),
        None => "for your account".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use gitea_core::http::FakeTransport;
    use std::sync::Arc;

    /// Bug this prevents: `--org` and the bare form sharing a path, so blocking somebody for an
    /// organization blocks them for you instead. Also pins that unblocking is a `DELETE` on the
    /// same path blocking `PUT`s to, and that `--note` travels as a query parameter.
    #[tokio::test]
    async fn the_org_and_account_scopes_use_different_paths() {
        let fake = testing::on(
            FakeTransport::new(),
            "PUT",
            "/api/v1/user/blocks/mallory",
            testing::empty(),
        );
        let fake = testing::on(fake, "DELETE", "/api/v1/user/blocks/mallory", testing::empty());
        let fake = testing::on(fake, "PUT", "/api/v1/orgs/acme/blocks/mallory", testing::empty());
        let fake = Arc::new(testing::on(
            fake,
            "DELETE",
            "/api/v1/orgs/acme/blocks/mallory",
            testing::empty(),
        ));
        let api = testing::api(fake.clone());

        let mine = ScopeArgs { org: None };
        let acme = ScopeArgs { org: Some("acme".into()) };
        block(&api, "mallory", &mine, Some("spam")).await.unwrap();
        api.user().unblock_user("mallory").await.unwrap();
        block(&api, "mallory", &acme, None).await.unwrap();
        api.org().organization_unblock_user("acme", "mallory").await.unwrap();

        let seen: Vec<String> = fake
            .calls()
            .into_iter()
            .map(|c| {
                let note = c.query_param("note").map(|n| format!(" note={n}")).unwrap_or_default();
                format!("{} {}{note}", c.method.as_str(), c.path)
            })
            .collect();
        insta::assert_snapshot!(seen.join("\n"));
    }

    /// The listing is already `User`s, so the human table reads logins straight off it with no
    /// per-row lookups.
    #[tokio::test]
    async fn list_prints_logins_without_extra_requests() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/user/blocks",
            testing::one_page(
                r#"[{"id":4,"login":"spammer","full_name":"Spam Bot"},
                    {"id":9,"login":"troll","full_name":""}]"#,
            ),
        ));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let (mut emit, buf) =
            testing::buffered(&globals, FieldTable::Op(OP_LIST), &crate::output::Term::piped());
        list(&api, None, &globals, &mut emit).await.unwrap();
        insta::assert_snapshot!(buf.text());
        assert_eq!(testing::requests(&fake), ["GET /api/v1/user/blocks"]);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use crate::cmd::support::testing as t;

    const BLOCKED: &str = r#"[{"id":7,"login":"mallory","full_name":"Mallory M"}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(t::transport(), "GET", "/api/v1/user/blocks", t::one_page(BLOCKED));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/blocks", t::one_page("[]"));
        let fake = t::on(fake, "PUT", "/api/v1/user/blocks/mallory", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/user/blocks/mallory", t::empty());

        let runs: [&[&str]; 10] = [
            &["block", "list"],
            &["block", "list", "--json", "login"],
            &["block", "list", "--jq", ".[].login"],
            &["block", "list", "--json"],
            &["block", "list", "--org", "acme"],
            &["block", "list", "--org", "acme", "--json", "login"],
            &["block", "add", "mallory"],
            &["block", "add", "mallory", "--json", "login"],
            &["block", "remove", "mallory"],
            &["block", "remove", "mallory", "--jq", "."],
        ];
        let fake = Arc::new(fake);
        insta::assert_snapshot!(t::output_report(&runs, &fake, t::checkout));

        // `--output` gets what stdout would have, and stdout gets nothing.
        let (printed, saved) = t::printed_and_saved(&["block", "list"], &fake, t::checkout);
        assert_eq!(printed, saved);
        assert!(!saved.is_empty());
    }
}
