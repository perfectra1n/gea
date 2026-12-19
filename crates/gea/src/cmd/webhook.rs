//! `gea webhook` — webhooks at repository, organization, user, and **global** scope.
//!
//! `gh` has no `webhook` command at all, and `tea` has none either, so this group has no
//! muscle memory to copy; it copies the *shape* of `gh`'s other groups instead —
//! `list/create/view/edit/delete` — and adds `test`.
//!
//! # Four scopes, one command
//!
//! Gitea hangs webhooks off four different collections:
//!
//! ```text
//! /repos/{owner}/{repo}/hooks   default; the repository from -R or the checkout
//! /orgs/{org}/hooks             --org NAME
//! /user/hooks                   --user   (the authenticated user's own hooks)
//! /admin/hooks                  --global (instance-wide; needs an admin token)
//! ```
//!
//! Making that a flag rather than four command groups is the whole reason this is porcelain:
//! the four collections have identical payloads, identical verbs, and identical human output,
//! and a user who has learned `gea webhook list` knows all four.
//!
//! # Config is an untyped object
//!
//! The API models a hook's configuration as a free-form map, so the *server* is the validator
//! and this command deliberately does not second-guess it: `-f key=value` reaches the map
//! verbatim. `--url` and `--content-type` are sugar for the two keys every hook needs, because
//! `-f url=…` for a mandatory field is a trap the first time someone forgets it and gets a hook
//! that posts nowhere.
//!
//! # `--inactive`, not `--active`
//!
//! `CreateHookOption.active` defaults to `false`, which means a hook created with the API's own
//! default delivers nothing and looks fine in the UI. This command defaults it to **true** and
//! spells the other direction `--inactive`, because "created a webhook that silently drops every
//! event" is not a default worth being faithful to.
//!
//! # `edit` and the Authorization header
//!
//! Gitea replaces a hook's stored Authorization header on **every** edit with whatever the
//! request carries, and clears it when that is empty (`routers/api/v1/utils/hook.go`, `editHook`,
//! calls `SetHeaderAuthorization(form.AuthorizationHeader)` unconditionally;
//! `models/webhook/webhook.go` clears the header on an empty value). A GET never returns it, so
//! there is nothing to round-trip. `edit` therefore makes the choice explicit — re-send it with
//! `--authorization-header`, drop it with `--clear-authorization`, or type it at a prompt — and
//! refuses rather than guess when it can do none of those.
//!
//! Gitea's development branch changes this, after 28.5.0: `EditHookOption.AuthorizationHeader`
//! becomes a `*string` (`modules/structs/hook.go`), `editHook` sets the header only when the
//! field is present (`if form.AuthorizationHeader != nil`), and clears it when the URL changes
//! (`w.HeaderAuthorizationEncrypted = ""`, because the API never reveals the header and it
//! must not follow the hook to a new URL). No released version behaves that way yet; every
//! release through 28.5.0 clears on every edit.
//!
//! `edit` keeps requiring the choice on every server rather than detecting which behaviour it
//! is talking to. Nothing observable tells them apart: the GET returns no header on either, and
//! this codebase feature-detects from what an instance reports rather than comparing version
//! strings (see `gitea_core::capabilities`). Requiring the choice is correct on both: an
//! explicit value or an explicit clear means the same thing to old and new servers, and only
//! "leave it out" differs.

use std::collections::BTreeMap;

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_client::gitea_model::{CreateHookOption, CreateHookOptionType, EditHookOption, Hook};
use gitea_core::error::Result;
use gitea_core::http::Paging;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::HookId;

use crate::args::{HookContentType, OwnerScope, YesArg, open_enum};
use crate::cmd::support::{self, Compare, Emit, FieldTable, Prepared, SetEdit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// Every hook payload — repository, org, user, global — is the same `Hook`, so one field table
/// serves all four scopes and `--json` means the same thing everywhere.
const OP_LIST: &str = "repoListHooks";
const OP_ONE: &str = "repoGetHook";

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List webhooks
    List(Common),
    /// Create a webhook
    Create(Create),
    /// Show one webhook, with its whole configuration
    View(One),
    /// Change a webhook, leaving everything you did not name alone
    Edit(Edit),
    /// Delete a webhook
    Delete(Delete),
    /// Ask the server to deliver a synthetic push event (repository scope only)
    Test(Test),
}

/// Which of the four collections to act on.
///
/// `--repo` is not declared here: it is the global `-R/--repo`, and the repository scope is what
/// you get when none of these is given.
#[derive(Debug, Clone, ClapArgs)]
pub struct Scope {
    /// Act on an organization's webhooks
    #[arg(long, value_name = "NAME", conflicts_with_all = ["user", "global"])]
    pub org: Option<String>,

    /// Act on your own account's webhooks
    #[arg(long, conflicts_with_all = ["org", "global"])]
    pub user: bool,

    /// Act on the instance's global webhooks (needs an admin token)
    #[arg(long, conflicts_with_all = ["org", "user"])]
    pub global: bool,
}

#[derive(Debug, ClapArgs)]
pub struct Common {
    #[command(flatten)]
    pub scope: Scope,
}

#[derive(Debug, ClapArgs)]
pub struct One {
    /// The webhook's numeric id, as shown by `gea webhook list`
    #[arg(value_parser = crate::args::refusing::<HookId>, value_name = "ID")]
    pub id: HookId,
    #[command(flatten)]
    pub scope: Scope,
}

#[derive(Debug, ClapArgs)]
pub struct Delete {
    #[arg(value_parser = crate::args::refusing::<HookId>, value_name = "ID")]
    pub id: HookId,
    #[command(flatten)]
    pub scope: Scope,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct Test {
    #[arg(value_parser = crate::args::refusing::<HookId>, value_name = "ID")]
    pub id: HookId,
    /// Pretend the push was to this ref
    #[arg(long, value_name = "REF")]
    pub r#ref: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct Create {
    /// Where to POST the payload
    #[arg(long, value_name = "URL")]
    pub url: String,

    /// Delivery format. The spec lists gitea, gitea, gogs, slack, discord, dingtalk,
    /// telegram, msteams, feishu, wechatwork, matrix and packagist; an unlisted value is sent
    /// verbatim, so a newer instance's type still works.
    #[arg(long = "type", value_name = "TYPE", default_value = "gitea", value_parser = open_enum::<CreateHookOptionType>(), hide_possible_values = true)]
    pub kind: CreateHookOptionType,

    /// Events to deliver; repeatable. Defaults to `push`.
    #[arg(short = 'e', long = "event", value_name = "EVENT")]
    pub event: Vec<String>,

    /// Payload encoding: json or form
    #[arg(long, value_name = "TYPE", default_value = "json", value_parser = open_enum::<HookContentType>(), hide_possible_values = true)]
    pub content_type: HookContentType,

    /// Only deliver pushes whose branch matches this glob
    #[arg(long, value_name = "GLOB")]
    pub branch_filter: Option<String>,

    /// Value for the Authorization header the server will send
    #[arg(long, value_name = "HEADER")]
    pub authorization_header: Option<String>,

    /// Any other configuration key: -f secret=hunter2. Repeatable, and passed through
    /// unvalidated because the API models the config as an untyped object.
    #[arg(short = 'f', long = "field", value_name = "KEY=VALUE")]
    pub field: Vec<String>,

    /// Create the hook switched off
    #[arg(long)]
    pub inactive: bool,

    #[command(flatten)]
    pub scope: Scope,
}

#[derive(Debug, ClapArgs)]
pub struct Edit {
    #[arg(value_parser = crate::args::refusing::<HookId>, value_name = "ID")]
    pub id: HookId,

    /// Where to POST the payload
    #[arg(long, value_name = "URL")]
    pub url: Option<String>,

    /// Payload encoding: json or form
    #[arg(long, value_name = "TYPE", value_parser = open_enum::<HookContentType>(), hide_possible_values = true)]
    pub content_type: Option<HookContentType>,

    /// Add an event to the set; repeatable
    #[arg(long = "add-event", value_name = "EVENT")]
    pub add_event: Vec<String>,

    /// Remove an event from the set; repeatable
    #[arg(long = "remove-event", value_name = "EVENT")]
    pub remove_event: Vec<String>,

    /// Only deliver pushes whose branch matches this glob
    #[arg(long, value_name = "GLOB")]
    pub branch_filter: Option<String>,

    /// Value for the Authorization header the server will send. Gitea replaces the stored one on
    /// every edit, so re-send it to keep it
    #[arg(long, value_name = "HEADER")]
    pub authorization_header: Option<String>,

    /// Remove the hook's Authorization header (Gitea clears it on every edit unless it is
    /// re-sent)
    #[arg(long, conflicts_with = "authorization_header")]
    pub clear_authorization: bool,

    /// Set a configuration key; repeatable
    #[arg(short = 'f', long = "field", value_name = "KEY=VALUE")]
    pub field: Vec<String>,

    /// Switch the hook on
    #[arg(long, conflicts_with = "inactive")]
    pub active: bool,

    /// Switch the hook off
    #[arg(long)]
    pub inactive: bool,

    #[command(flatten)]
    pub scope: Scope,
}

impl Scope {
    /// The collection the flags name. Only the repository scope needs `git`, so `--global` works
    /// outside a checkout.
    fn resolve(&self, rt: &Runtime, globals: &GlobalOpts) -> Result<OwnerScope> {
        OwnerScope::from_flags(self.org.as_deref(), self.user, self.global, || {
            Ok(rt.repo(globals)?.slug.clone())
        })
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let table = match &args.command {
        Cmd::List(_) => FieldTable::Op(OP_LIST),
        Cmd::View(_) | Cmd::Create(_) | Cmd::Edit(_) => FieldTable::Op(OP_ONE),
        // `delete` and `test` answer 204, so there is nothing to select.
        Cmd::Delete(_) | Cmd::Test(_) => FieldTable::Ignored,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, table)? else { return Ok(()) };

    // Parsed before the runtime exists, so `-f nonsense` or a contradictory `--add-event` /
    // `--remove-event` pair is a usage error rather than "no Gitea host is set up yet".
    let config = match &args.command {
        Cmd::Create(a) => config_from(&a.field)?,
        Cmd::Edit(a) => {
            SetEdit::new(&a.add_event, &a.remove_event).validate("event", Compare::Exact)?;
            config_from(&a.field)?
        }
        _ => BTreeMap::new(),
    };

    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let api = Api::new(rt.client().clone());
        let mut emit = emit.bind(rt.term());

        match &args.command {
            Cmd::List(a) => {
                let target = a.scope.resolve(&rt, globals)?;
                list(&api, &target, globals, &mut emit).await
            }
            Cmd::View(a) => {
                let target = a.scope.resolve(&rt, globals)?;
                let hook = get(&api, &target, a.id).await?;
                emit.one(&hook, |t| detail(t, &hook))
            }
            Cmd::Create(a) => {
                let target = a.scope.resolve(&rt, globals)?;
                create(&api, &target, a, config, &mut emit).await
            }
            Cmd::Edit(a) => {
                let target = a.scope.resolve(&rt, globals)?;
                let auth = authorization_for_edit(a, support::can_prompt(&rt))?;
                let ask = || {
                    use support::interact::Needed;
                    prompt_authorization(
                        |p| {
                            support::interact::secret_confirmed(
                                Needed::Flag("--authorization-header"),
                                p,
                            )
                        },
                        |q| support::interact::ask_yes_no(Needed::Flag("--clear-authorization"), q),
                    )
                };
                edit(&api, &target, a, auth, ask, config, &mut emit).await
            }
            Cmd::Delete(a) => {
                let target = a.scope.resolve(&rt, globals)?;
                support::confirm_term(
                    emit.term(),
                    a.yes.given(),
                    &format!("delete webhook {} on {}", a.id, target),
                )?;
                delete(&api, &target, a.id).await?;
                emit.done(&format!("deleted webhook {}", a.id));
                Ok(())
            }
            Cmd::Test(a) => {
                let slug = &rt.repo(globals)?.slug;
                let query = match &a.r#ref {
                    Some(r) => gitea_client::query::RepoTestHookQuery::default().with_ref(r),
                    None => gitea_client::query::RepoTestHookQuery::default(),
                };
                api.repo().test_hook(&slug.owner, &slug.name, a.id.get(), &query).await?;
                emit.done(&format!(
                    "requested a test push delivery from {} to webhook {}",
                    slug, a.id
                ));
                Ok(())
            }
        }
    })
}

// --------------------------------------------------------------------------------- the calls

async fn list(
    api: &Api,
    target: &OwnerScope,
    globals: &GlobalOpts,
    emit: &mut Emit<'_>,
) -> Result<()> {
    let cap = support::item_cap(globals);
    let (hooks, total) = if globals.paginate {
        let hooks = match target {
            OwnerScope::Repo(RepoSlug { owner, name }) => {
                let q = gitea_client::query::RepoListHooksQuery::default();
                support::drain(api.repo().list_hooks(owner, name, &q), cap).await?
            }
            OwnerScope::Org(org) => {
                let q = gitea_client::query::OrgListHooksQuery::default();
                support::drain(api.org().list_hooks(org, &q), cap).await?
            }
            OwnerScope::Me => {
                let q = gitea_client::query::UserListHooksQuery::default();
                support::drain(api.user().list_hooks(&q), cap).await?
            }
            OwnerScope::Global => {
                let q = gitea_client::query::AdminListHooksQuery::default();
                support::drain(api.admin().list_hooks(&q), cap).await?
            }
        };
        let n = hooks.len() as u64;
        (hooks, Some(n))
    } else {
        let paging = Paging { limit: cap, per_page: None };
        let (hooks, info) = match target {
            OwnerScope::Repo(RepoSlug { owner, name }) => {
                let q = gitea_client::query::RepoListHooksQuery::default();
                api.repo().list_hooks_page(owner, name, &q, paging).await?
            }
            OwnerScope::Org(org) => {
                let q = gitea_client::query::OrgListHooksQuery::default();
                api.org().list_hooks_page(org, &q, paging).await?
            }
            OwnerScope::Me => {
                let q = gitea_client::query::UserListHooksQuery::default();
                api.user().list_hooks_page(&q, paging).await?
            }
            OwnerScope::Global => {
                let q = gitea_client::query::AdminListHooksQuery::default();
                api.admin().list_hooks_page(&q, paging).await?
            }
        };
        (hooks, info.total_count)
    };

    emit.list(&hooks, Shown::counted("webhooks").total(total), |table| {
        table.headers(["ID", "TYPE", "URL", "EVENTS", "ACTIVE"]);
        for h in &hooks {
            table.row([
                h.id.to_string(),
                h.r#type.clone(),
                hook_url(h),
                h.events.join(","),
                if h.active { "active" } else { "inactive" }.to_owned(),
            ]);
        }
    })
}

async fn get(api: &Api, target: &OwnerScope, id: HookId) -> Result<Hook> {
    match target {
        OwnerScope::Repo(RepoSlug { owner, name }) => {
            api.repo().get_hook(owner, name, id.get()).await
        }
        OwnerScope::Org(org) => api.org().get_hook(org, id.get()).await,
        OwnerScope::Me => api.user().get_hook(id.get()).await,
        OwnerScope::Global => api.admin().get_hook(id.get()).await,
    }
}

async fn delete(api: &Api, target: &OwnerScope, id: HookId) -> Result<()> {
    match target {
        OwnerScope::Repo(RepoSlug { owner, name }) => {
            api.repo().delete_hook(owner, name, id.get()).await
        }
        OwnerScope::Org(org) => api.org().delete_hook(org, id.get()).await,
        OwnerScope::Me => api.user().delete_hook(id.get()).await,
        OwnerScope::Global => api.admin().delete_hook(id.get()).await,
    }
}

async fn create(
    api: &Api,
    target: &OwnerScope,
    args: &Create,
    mut config: BTreeMap<String, String>,
    emit: &mut Emit<'_>,
) -> Result<()> {
    // `-f url=…` loses to `--url`, and both are recorded in the same map, because the server
    // reads exactly one `url` key and silently ignoring the flag would be worse.
    config.insert("url".to_owned(), args.url.clone());
    config.insert("content_type".to_owned(), args.content_type.as_str().to_owned());

    let events = if args.event.is_empty() { vec!["push".to_owned()] } else { args.event.clone() };

    let body = CreateHookOption {
        active: Some(!args.inactive),
        authorization_header: args.authorization_header.clone(),
        branch_filter: args.branch_filter.clone(),
        config,
        events: Some(events),
        name: None,
        r#type: args.kind.clone(),
    };

    let hook = match target {
        OwnerScope::Repo(RepoSlug { owner, name }) => {
            api.repo().create_hook(owner, name, &body).await?
        }
        OwnerScope::Org(org) => api.org().create_hook(org, &body).await?,
        OwnerScope::Me => api.user().create_hook(&body).await?,
        OwnerScope::Global => api.admin().create_hook(&body).await?,
    };
    emit.done(&format!("created webhook {} on {}", hook.id, target));
    emit.one(&hook, |t| detail(t, &hook))
}

/// Read, modify, write — and that is not an optimization, it is the only correct shape.
///
/// `EditHookOption` has no `Option` fields, so every one of them is serialised on every PATCH.
/// Sending a default-constructed body would post `"active": false` and switch off the hook the
/// user was only renaming. Seeding from the current hook means an unspecified flag genuinely
/// means "leave it alone".
///
/// The exception is `authorization_header`, which cannot be seeded: the server never returns
/// it, and replaces it with whatever the PATCH carries. The caller decides it up front; see
/// [`EditAuthorization`] and the module docs.
///
/// The hook is fetched before `ask` is called for [`AuthChoice::Ask`], so a wrong id or a
/// missing permission is reported before anyone types a secret.
async fn edit(
    api: &Api,
    target: &OwnerScope,
    args: &Edit,
    auth: AuthChoice,
    ask: impl FnOnce() -> Result<EditAuthorization>,
    config: BTreeMap<String, String>,
    emit: &mut Emit<'_>,
) -> Result<()> {
    let current = get(api, target, args.id).await?;
    let auth = match auth {
        AuthChoice::Decided(auth) => auth,
        AuthChoice::Ask => ask()?,
    };

    let mut merged = current.config.clone();
    merged.extend(config);
    if let Some(url) = &args.url {
        merged.insert("url".to_owned(), url.clone());
    }
    if let Some(ct) = &args.content_type {
        merged.insert("content_type".to_owned(), ct.as_str().to_owned());
    }

    // Event names are matched exactly by the server, so they are compared exactly here.
    let events = SetEdit::new(&args.add_event, &args.remove_event)
        .apply(current.events.clone(), Compare::Exact);

    let active = match (args.active, args.inactive) {
        (true, _) => true,
        (_, true) => false,
        _ => current.active,
    };

    let body = EditHookOption {
        active: Some(active),
        authorization_header: Some(auth.into_header()),
        branch_filter: Some(
            args.branch_filter.clone().unwrap_or_else(|| current.branch_filter.clone()),
        ),
        config: Some(merged),
        events: Some(events),
        name: None,
    };

    let hook = match target {
        OwnerScope::Repo(RepoSlug { owner, name }) => {
            api.repo().edit_hook(owner, name, args.id.get(), &body).await?
        }
        OwnerScope::Org(org) => api.org().edit_hook(org, args.id.get(), &body).await?,
        OwnerScope::Me => api.user().edit_hook(args.id.get(), &body).await?,
        OwnerScope::Global => api.admin().edit_hook(args.id.get(), &body).await?,
    };
    emit.done(&format!("updated webhook {}", hook.id));
    emit.one(&hook, |t| detail(t, &hook))
}

// ------------------------------------------------------------------------------------ helpers

/// The Authorization header a `webhook edit` sends.
///
/// There is no "leave it as it is": Gitea stores whatever the edit carries and never shows the
/// old value, so the only honest choices are to send one or to send none.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EditAuthorization {
    /// Store this value.
    Send(String),
    /// Store nothing; the hook sends no Authorization header from now on.
    Clear,
}

impl EditAuthorization {
    /// The `authorization_header` field as Gitea reads it: empty means none.
    fn into_header(self) -> String {
        match self {
            Self::Send(value) => value,
            Self::Clear => String::new(),
        }
    }

    /// An entered value, where entering nothing means the hook has none.
    fn from_entry(value: String) -> Self {
        if value.is_empty() { Self::Clear } else { Self::Send(value) }
    }
}

/// How the header will be decided: already, by a flag, or at a prompt once the hook is known.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthChoice {
    Decided(EditAuthorization),
    Ask,
}

/// Decide the header before any request: from the flags, else at a prompt (after the hook has
/// been fetched), else refuse.
///
/// Refusing is what keeps a script that only meant to change the URL from silently removing the
/// credential a receiver checks. Exit 2, naming both flags.
fn authorization_for_edit(args: &Edit, may_prompt: bool) -> Result<AuthChoice> {
    match (&args.authorization_header, args.clear_authorization) {
        (Some(value), _) => Ok(AuthChoice::Decided(EditAuthorization::Send(value.clone()))),
        (None, true) => Ok(AuthChoice::Decided(EditAuthorization::Clear)),
        (None, false) if may_prompt => Ok(AuthChoice::Ask),
        (None, false) => Err(support::usage(
            "editing a webhook clears its Authorization header unless you re-send it; pass \
             --authorization-header to keep one, or --clear-authorization if the hook has none",
        )),
    }
}

/// Ask for the header at the terminal: a value entered twice, or an empty entry confirmed as
/// "clear it". Declining to clear asks again; Ctrl-C cancels as any prompt does. A slipped Enter
/// must not silently remove the credential a receiver checks.
fn prompt_authorization(
    mut ask_secret: impl FnMut(&str) -> Result<String>,
    mut ask_yes_no: impl FnMut(&str) -> Result<bool>,
) -> Result<EditAuthorization> {
    loop {
        let entered = ask_secret(
            "Gitea clears this hook's Authorization header on every edit and never shows it. \
             Re-enter it, or leave empty if the hook has none:",
        )?;
        match EditAuthorization::from_entry(entered) {
            EditAuthorization::Clear => {
                if ask_yes_no("Clear the hook's Authorization header?")? {
                    return Ok(EditAuthorization::Clear);
                }
            }
            send => return Ok(send),
        }
    }
}

/// `key=value` pairs into the untyped config map.
fn config_from(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for pair in pairs {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(support::usage(format!(
                "-f {pair:?} is not a key=value pair; webhook configuration keys are free-form, \
                 so write them as -f secret=hunter2"
            )));
        };
        if key.trim().is_empty() {
            return Err(support::usage(format!("-f {pair:?} has no key before the '='")));
        }
        out.insert(key.trim().to_owned(), value.to_owned());
    }
    Ok(out)
}

/// The delivery URL, which lives in the untyped config map rather than in a typed field.
fn hook_url(h: &Hook) -> String {
    h.config.get("url").cloned().unwrap_or_default()
}

fn detail(table: &mut crate::output::Table, h: &Hook) {
    table.row(["id".to_owned(), h.id.to_string()]);
    table.row(["type".to_owned(), h.r#type.clone()]);
    table.row(["url".to_owned(), hook_url(h)]);
    table.row(["active".to_owned(), h.active.to_string()]);
    table.row(["events".to_owned(), h.events.join(",")]);
    if !h.branch_filter.is_empty() {
        table.row(["branch_filter".to_owned(), h.branch_filter.clone()]);
    }
    for (key, value) in &h.config {
        if key == "url" {
            continue;
        }
        table.row([format!("config.{key}"), value.clone()]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use gitea_core::ErrorKind;
    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;
    use std::sync::Arc;

    fn scope(org: Option<&str>, user: bool, global: bool) -> Scope {
        Scope { org: org.map(str::to_owned), user, global }
    }

    fn repo_target() -> OwnerScope {
        OwnerScope::Repo(RepoSlug::new("acme", "widget"))
    }

    const ONE_HOOK: &str = r#"[{"id":4,"type":"gitea","active":true,
        "events":["push","pull_request"],
        "config":{"url":"https://ci.example/hook","content_type":"json"}}]"#;

    /// Bug this prevents: the scope flags all reaching the same collection, so `--global` quietly
    /// lists the repository's hooks. Four flags, four paths, asserted on the wire.
    #[tokio::test]
    async fn each_scope_reaches_its_own_collection() {
        for (target, path) in [
            (repo_target(), "/api/v1/repos/acme/widget/hooks"),
            (OwnerScope::Org("acme".into()), "/api/v1/orgs/acme/hooks"),
            (OwnerScope::Me, "/api/v1/user/hooks"),
            (OwnerScope::Global, "/api/v1/admin/hooks"),
        ] {
            let fake = Arc::new(testing::on(
                FakeTransport::new(),
                "GET",
                path,
                Canned::json(200, ONE_HOOK),
            ));
            let api = testing::api(fake.clone());
            let globals = GlobalOpts::default();
            let buf = crate::output::capture::Buffer::default();
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::Ignored,
                &crate::output::Term::piped(),
                &buf,
            );
            list(&api, &target, &globals, &mut emit).await.unwrap();
            assert_eq!(fake.calls()[0].path, path, "{target:?}");
            assert_eq!(
                buf.text(),
                "4\tgitea\thttps://ci.example/hook\tpush,pull_request\tactive\n"
            );
        }
    }

    /// Bug this prevents: honouring `CreateHookOption`'s own default of `active: false`, which
    /// creates a webhook that looks configured and delivers nothing.
    #[tokio::test]
    async fn create_defaults_to_active_with_a_push_event() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/repos/acme/widget/hooks",
            Canned::json(201, r#"{"id":9,"type":"gitea","active":true,"events":["push"]}"#),
        ));
        let api = testing::api(fake.clone());
        let args = Create {
            url: "https://ci.example/hook".into(),
            kind: "gitea".into(),
            event: Vec::new(),
            content_type: "json".into(),
            branch_filter: None,
            authorization_header: None,
            field: Vec::new(),
            inactive: false,
            scope: scope(None, false, false),
        };
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::Ignored,
            &crate::output::Term::piped(),
            &buf,
        );
        create(&api, &repo_target(), &args, BTreeMap::new(), &mut emit).await.unwrap();

        let body: serde_json::Value =
            serde_json::from_str(&fake.calls()[0].body_str()).expect("a JSON body");
        assert_eq!(body["active"], serde_json::json!(true));
        assert_eq!(body["events"], serde_json::json!(["push"]));
        assert_eq!(body["config"]["url"], serde_json::json!("https://ci.example/hook"));
        assert_eq!(body["config"]["content_type"], serde_json::json!("json"));
    }

    /// Bug this prevents: `-f` pairs being dropped, or a typed flag being overwritten by the
    /// free-form map. The config is an untyped object, so both have to land in it and `--url`
    /// has to win.
    #[tokio::test]
    async fn free_form_config_and_the_url_flag_share_one_map() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/user/hooks",
            Canned::json(201, r#"{"id":1}"#),
        ));
        let api = testing::api(fake.clone());
        let args = Create {
            url: "https://real.example/hook".into(),
            kind: "matrix".into(),
            event: vec!["push".into()],
            content_type: "json".into(),
            branch_filter: None,
            authorization_header: None,
            field: vec!["url=https://ignored.example".into(), "secret=hunter2".into()],
            inactive: true,
            scope: scope(None, true, false),
        };
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::Ignored,
            &crate::output::Term::piped(),
            &buf,
        );
        let config = config_from(&args.field).unwrap();
        create(&api, &OwnerScope::Me, &args, config, &mut emit).await.unwrap();

        let body: serde_json::Value = serde_json::from_str(&fake.calls()[0].body_str()).unwrap();
        assert_eq!(body["config"]["url"], serde_json::json!("https://real.example/hook"));
        assert_eq!(body["config"]["secret"], serde_json::json!("hunter2"));
        assert_eq!(body["active"], serde_json::json!(false));
        // `matrix` is absent from the spec this build was generated from, and must still reach
        // the wire verbatim rather than falling back to a default type.
        assert_eq!(body["type"], serde_json::json!("matrix"));
    }

    /// Bug this prevents: a default-constructed `EditHookOption` deactivating the hook and
    /// erasing its events, because none of its fields is an `Option` and all of them serialise.
    #[tokio::test]
    async fn edit_preserves_everything_it_was_not_asked_to_change() {
        let fake = FakeTransport::new();
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/acme/widget/hooks/4",
            Canned::json(
                200,
                r#"{"id":4,"type":"gitea","active":true,"branch_filter":"main",
                    "events":["push","issues"],
                    "config":{"url":"https://old.example","content_type":"json","secret":"keep"}}"#,
            ),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/repos/acme/widget/hooks/4",
            Canned::json(200, r#"{"id":4,"active":true}"#),
        ));
        let api = testing::api(fake.clone());
        let args = Edit {
            id: HookId::new(4),
            url: Some("https://new.example".into()),
            content_type: None,
            add_event: vec!["release".into()],
            remove_event: vec!["issues".into()],
            branch_filter: None,
            authorization_header: None,
            clear_authorization: false,
            field: Vec::new(),
            active: false,
            inactive: false,
            scope: scope(None, false, false),
        };
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::Ignored,
            &crate::output::Term::piped(),
            &buf,
        );
        let clear = AuthChoice::Decided(EditAuthorization::Clear);
        edit(&api, &repo_target(), &args, clear, never_asked, BTreeMap::new(), &mut emit)
            .await
            .unwrap();

        let patch = fake.calls_to_patch();
        let body: serde_json::Value = serde_json::from_str(&patch).unwrap();
        assert_eq!(body["active"], serde_json::json!(true), "the hook must stay switched on");
        assert_eq!(body["branch_filter"], serde_json::json!("main"));
        assert_eq!(body["config"]["secret"], serde_json::json!("keep"));
        assert_eq!(body["config"]["url"], serde_json::json!("https://new.example"));
        assert_eq!(body["events"], serde_json::json!(["push", "release"]));
    }

    trait PatchBody {
        fn calls_to_patch(&self) -> String;
    }

    impl PatchBody for FakeTransport {
        fn calls_to_patch(&self) -> String {
            self.calls()
                .into_iter()
                .find(|c| c.method == "PATCH")
                .expect("a PATCH was sent")
                .body_str()
        }
    }

    #[test]
    fn a_config_pair_without_an_equals_is_a_usage_error() {
        assert_eq!(config_from(&["secret".to_owned()]).unwrap_err().exit_code(), 2);
        assert_eq!(config_from(&["=x".to_owned()]).unwrap_err().exit_code(), 2);
        // A value containing `=` is legal and is not split twice.
        let map = config_from(&["secret=a=b".to_owned()]).unwrap();
        assert_eq!(map.get("secret").map(String::as_str), Some("a=b"));
    }

    /// An `Edit` for hook 4 that changes only the URL, with the given auth flags.
    fn url_only_edit(authorization_header: Option<&str>, clear_authorization: bool) -> Edit {
        Edit {
            id: HookId::new(4),
            url: Some("https://new.example".into()),
            content_type: None,
            add_event: Vec::new(),
            remove_event: Vec::new(),
            branch_filter: None,
            authorization_header: authorization_header.map(str::to_owned),
            clear_authorization,
            field: Vec::new(),
            active: false,
            inactive: false,
            scope: scope(None, false, false),
        }
    }

    /// The PATCH body `edit` sends for `args`, with `auth` resolved the way `run` resolves it.
    async fn patch_for(args: &Edit) -> serde_json::Value {
        let fake = testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/repos/acme/widget/hooks/4",
            Canned::json(200, r#"{"id":4,"type":"gitea","active":true,"events":["push"]}"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/repos/acme/widget/hooks/4",
            Canned::json(200, r#"{"id":4,"active":true}"#),
        ));
        let api = testing::api(fake.clone());
        let auth = authorization_for_edit(args, false).expect("an auth choice was given");
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::Ignored,
            &crate::output::Term::piped(),
            &buf,
        );
        edit(&api, &repo_target(), args, auth, never_asked, BTreeMap::new(), &mut emit)
            .await
            .unwrap();
        serde_json::from_str(&fake.calls_to_patch()).unwrap()
    }

    /// Bug this prevents: every `webhook edit` silently wiping the hook's Authorization header,
    /// because Gitea stores whatever the PATCH carries and the GET it was seeded from never
    /// returns the header. With no flag and nobody to ask, refuse — before any request.
    #[test]
    fn edit_without_auth_choice_refuses_before_any_request() {
        let err = authorization_for_edit(&url_only_edit(None, false), false)
            .expect_err("no flag and no prompt");
        assert!(matches!(err.kind(), ErrorKind::Usage(_)), "{err:?}");
        assert_eq!(err.exit_code(), 2);
        let text = err.to_string();
        assert!(text.contains("--authorization-header"), "{text}");
        assert!(text.contains("--clear-authorization"), "{text}");
    }

    /// Existing scripts that already pass `--authorization-header` keep working.
    #[tokio::test]
    async fn edit_resends_the_supplied_authorization_header() {
        let body = patch_for(&url_only_edit(Some("Bearer t"), false)).await;
        assert_eq!(body["authorization_header"], serde_json::json!("Bearer t"));
    }

    #[tokio::test]
    async fn clear_authorization_sends_an_empty_header() {
        let body = patch_for(&url_only_edit(None, true)).await;
        assert_eq!(body["authorization_header"], serde_json::json!(""));
    }

    #[test]
    fn an_empty_entry_at_the_prompt_means_the_hook_has_none() {
        assert_eq!(EditAuthorization::from_entry(String::new()), EditAuthorization::Clear);
        assert_eq!(
            EditAuthorization::from_entry("Bearer t".into()),
            EditAuthorization::Send("Bearer t".into())
        );
    }

    #[test]
    fn the_two_auth_flags_conflict() {
        #[derive(Debug, clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Edit,
        }
        let err = <Harness as clap::Parser>::try_parse_from([
            "gea",
            "4",
            "--authorization-header",
            "x",
            "--clear-authorization",
        ])
        .expect_err("contradictory");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    /// Bug this prevents: an Enter pressed by mistake at the hidden prompt clearing the header.
    /// An empty entry is confirmed; declining asks again.
    #[test]
    fn an_empty_entry_must_be_confirmed_and_declining_asks_again() {
        let mut entries = vec![String::new(), String::new()].into_iter();
        let mut answers = vec![false, true].into_iter();
        let mut asked = 0;
        let got = prompt_authorization(
            |_| Ok(entries.next().expect("asked at most twice")),
            |q| {
                asked += 1;
                assert!(q.contains("Clear"), "{q}");
                Ok(answers.next().expect("asked at most twice"))
            },
        )
        .expect("answered");
        assert_eq!(got, EditAuthorization::Clear);
        assert_eq!(asked, 2, "declined once, so asked again");

        let got = prompt_authorization(|_| Ok("Bearer t".into()), |_| panic!("not asked"))
            .expect("answered");
        assert_eq!(got, EditAuthorization::Send("Bearer t".into()));
    }

    fn never_asked() -> Result<EditAuthorization> {
        panic!("the prompt must not be reached")
    }

    /// Bug this prevents: typing a secret twice for a hook id that does not exist. The hook is
    /// fetched first, and its 404 ends the command before the prompt.
    #[tokio::test]
    async fn the_hook_is_fetched_before_the_secret_is_asked_for() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/repos/acme/widget/hooks/4",
            Canned::json(404, r#"{"message":"not found"}"#),
        ));
        let api = testing::api(fake);
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::Ignored,
            &crate::output::Term::piped(),
            &buf,
        );
        let args = url_only_edit(None, false);
        let err = edit(
            &api,
            &repo_target(),
            &args,
            AuthChoice::Ask,
            never_asked,
            BTreeMap::new(),
            &mut emit,
        )
        .await
        .expect_err("no such hook");
        assert_eq!(err.exit_code(), 5);
    }

    /// Bug this prevents: `--add-event push --remove-event push` silently meaning "remove". It is
    /// refused before any request. Event names compare exactly, so `Push` and `push` differ.
    #[test]
    fn the_same_event_added_and_removed_is_refused_before_any_request() {
        let argv = ["webhook", "edit", "4", "--add-event", "push", "--remove-event", "push"];
        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(
            err.to_string().contains("`--add-event push` and `--remove-event push` cancel out"),
            "{err}"
        );
        assert_eq!(fake.call_count(), 0, "sent {:?}", fake.calls());
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const HOOK: &str = r#"{"id":4,"type":"gitea","config":{"url":"https://ci.test/hook","content_type":"json"},"events":["push"],"active":true}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let list = format!("[{HOOK}]");
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/hooks", t::one_page(&list));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/hooks", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/hooks/4", Canned::json(200, HOOK));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/hooks", Canned::json(201, HOOK));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/hooks/4", Canned::json(200, HOOK));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/hooks/4", t::empty());
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/hooks/4/tests", t::empty());

        let runs: [&[&str]; 15] = [
            &["webhook", "list"],
            &["webhook", "list", "--json", "id,active"],
            &["webhook", "list", "--jq", ".[].config.url"],
            &["webhook", "list", "--json"],
            &["webhook", "list", "--org", "acme"],
            &["webhook", "list", "--org", "acme", "--json", "id"],
            &["webhook", "view", "4"],
            &["webhook", "view", "4", "--json", "events"],
            &["webhook", "create", "--url", "https://ci.test/hook"],
            &["webhook", "create", "--url", "https://ci.test/hook", "--jq", ".id"],
            &["webhook", "edit", "4", "--url", "https://ci.test/hook", "--clear-authorization"],
            &["webhook", "edit", "4", "--clear-authorization", "--json", "id"],
            &["webhook", "delete", "4", "--yes"],
            &["webhook", "delete", "4", "--yes", "--json", "id"],
            &["webhook", "test", "4", "--jq", "."],
        ];
        let fake = Arc::new(fake);
        insta::assert_snapshot!(t::output_report(&runs, &fake, t::checkout));

        // `--output` gets what stdout would have, and stdout gets nothing.
        let (printed, saved) = t::printed_and_saved(&["webhook", "view", "4"], &fake, t::checkout);
        assert_eq!(printed, saved);
        assert!(!saved.is_empty());
    }
}
