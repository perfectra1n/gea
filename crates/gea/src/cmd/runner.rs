//! `gea runner` — Actions runners at the scope they are registered at: this repository's, an
//! organization's (`--org`), your own (`--user`), or the whole instance's (`--admin`).
//!
//! # A runner is named by its id or its name
//!
//! Every verb but `list` and `token` takes RUNNER: its numeric id, or its exact name within the
//! scope. Gitea does not require runner names to be unique, so a name that two runners share is
//! refused with both ids rather than guessed.
//!
//! # The older spellings
//!
//! `gea run runners` and `gea admin runner list|delete` came first, and stay: they print through
//! this module, so the three cannot drift apart.
//!
//! # The runner routes take no page parameters
//!
//! Gitea's specification gives the runner listings no `page`/`limit`, so a listing is the whole
//! collection in one answer; `-L`, `--limit` and `--page` are cut from it here.

use std::fmt;
use std::str::FromStr;

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::{Api, query};
use gitea_core::error::Result;
use gitea_model::{ActionRunner, EditActionRunnerOption};

use crate::args::{OwnerScope, Refusal, RunnerStatus, YesArg, open_enum};
use crate::cmd::support::render::{YesNo, fact};
use crate::cmd::support::resolve::{Matching, Noun, pick};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Shown, Window, usage};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

/// The field table of one runner, for `list` and `view`.
pub(crate) const RUNNER_FIELDS: FieldTable = FieldTable::Op("getRepoRunner");

/// A runner, called by its name.
const RUNNER: Noun =
    Noun { one: "runner", many: "runners", called: "named", keys: "names", field: "name" };

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the runners registered at a scope, with the labels each one offers
    List(ListArgs),
    /// Show one runner
    View(OneArgs),
    /// Let a disabled runner pick up jobs again
    Enable(OneArgs),
    /// Stop a runner from picking up new jobs, without unregistering it
    Disable(OneArgs),
    /// Unregister runners; their processes keep running but get no new jobs
    Delete(DeleteArgs),
    /// Print a token that registers a new runner at the scope (`act_runner register --token`)
    Token(TokenArgs),
}

/// Which runners: a repository's (the default), an organization's, yours, or the instance's.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct ScopeArgs {
    /// Runners of an organization instead of this repository
    #[arg(long, value_name = "ORG", conflicts_with_all = ["user", "admin"])]
    pub org: Option<String>,
    /// Your own runners instead of this repository's
    #[arg(long, conflicts_with = "admin")]
    pub user: bool,
    /// Every runner on the instance (admin only)
    #[arg(long)]
    pub admin: bool,
}

impl ScopeArgs {
    /// The scope the flags name, resolving the repository only when none does.
    pub(crate) fn resolve(&self, rt: &Runtime, globals: &GlobalOpts) -> Result<OwnerScope> {
        OwnerScope::from_flags(self.org.as_deref(), self.user, self.admin, || {
            Ok(rt.repo(globals)?.slug.clone())
        })
    }
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
    /// Maximum number of runners (also settable as --limit)
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,
    /// Only runners that have been disabled
    #[arg(long)]
    pub disabled: bool,
    /// Only runners whose status matches: online or offline
    #[arg(long, value_name = "STATUS", value_parser = open_enum::<RunnerStatus>(), hide_possible_values = true)]
    pub status: Option<RunnerStatus>,
}

#[derive(Debug, ClapArgs)]
pub struct OneArgs {
    /// The runner: its id, or its name
    #[arg(value_name = "RUNNER")]
    pub runner: RunnerRef,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The runners: each an id or a name
    #[arg(value_name = "RUNNER", num_args = 1.., required = true)]
    pub runners: Vec<RunnerRef>,
    #[command(flatten)]
    pub scope: ScopeArgs,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct TokenArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,
}

/// A runner as typed: its id, or its exact name within the scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerRef {
    Id(i64),
    Name(String),
}

impl FromStr for RunnerRef {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        if s.trim().is_empty() {
            return Err(Refusal::new("the runner is empty; pass its id or its name"));
        }
        Ok(s.parse::<i64>().map_or_else(|_| Self::Name(s.to_owned()), Self::Id))
    }
}

impl fmt::Display for RunnerRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => write!(f, "{id}"),
            Self::Name(name) => f.write_str(name),
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => {
                let scope = a.scope.resolve(rt, globals)?;
                list(&Runners { api: &api, scope }, rt.term(), emit, globals, a).await
            }
            Cmd::View(a) => {
                let runners = Runners { api: &api, scope: a.scope.resolve(rt, globals)? };
                let runner = runners.resolve(&a.runner).await?;
                emit.detail(support::to_value(&runner)?, rows(rt.term(), &runner))
            }
            Cmd::Enable(a) => toggle(rt, globals, &api, a, false).await,
            Cmd::Disable(a) => toggle(rt, globals, &api, a, true).await,
            Cmd::Delete(a) => {
                let runners = Runners { api: &api, scope: a.scope.resolve(rt, globals)? };
                delete(&runners, rt.term(), &a.runners, a.yes).await
            }
            Cmd::Token(a) => {
                let runners = Runners { api: &api, scope: a.scope.resolve(rt, globals)? };
                let token = runners.registration_token().await?;
                emit.line(&token)
            }
        }
    })
}

fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) | Cmd::View(_) => RUNNER_FIELDS,
        Cmd::Enable(_) | Cmd::Disable(_) | Cmd::Delete(_) => FieldTable::Prose(
            "this command reports what it changed on stderr and prints no document",
        ),
        Cmd::Token(_) => FieldTable::Prose("this command prints the token alone"),
    }
}

/// The runner routes of one scope: the only place [`OwnerScope`] meets them.
pub(crate) struct Runners<'a> {
    pub api: &'a Api,
    pub scope: OwnerScope,
}

impl Runners<'_> {
    /// Every runner at the scope (the routes are not paged), and the count the server gave.
    pub(crate) async fn list(&self, disabled: bool) -> Result<(Vec<ActionRunner>, i64)> {
        let only = disabled.then_some(true);
        let got = match &self.scope {
            OwnerScope::Repo(slug) => {
                let q = query::GetRepoRunnersQuery { disabled: only };
                self.api.repo().get_repo_runners(&slug.owner, &slug.name, &q).await?
            }
            OwnerScope::Org(org) => {
                let q = query::GetOrgRunnersQuery { disabled: only };
                self.api.org().get_org_runners(org, &q).await?
            }
            OwnerScope::Me => {
                let q = query::GetUserRunnersQuery { disabled: only };
                self.api.user().get_user_runners(&q).await?
            }
            OwnerScope::Global => {
                let q = query::GetAdminRunnersQuery { disabled: only };
                self.api.admin().get_admin_runners(&q).await?
            }
        };
        Ok((got.runners, got.total_count))
    }

    /// The API route of the scope's runners, as a printed `gea api` command names it.
    fn collection(&self) -> String {
        match &self.scope {
            OwnerScope::Repo(slug) => format!("repos/{slug}/actions/runners"),
            OwnerScope::Org(org) => format!("orgs/{org}/actions/runners"),
            OwnerScope::Me => "user/actions/runners".to_owned(),
            OwnerScope::Global => "admin/actions/runners".to_owned(),
        }
    }

    async fn get(&self, id: i64) -> Result<ActionRunner> {
        let id = id.to_string();
        match &self.scope {
            OwnerScope::Repo(slug) => {
                self.api.repo().get_repo_runner(&slug.owner, &slug.name, &id).await
            }
            OwnerScope::Org(org) => self.api.org().get_org_runner(org, &id).await,
            OwnerScope::Me => self.api.user().get_user_runner(&id).await,
            OwnerScope::Global => self.api.admin().get_admin_runner(&id).await,
        }
    }

    async fn set_disabled(&self, id: i64, disabled: bool) -> Result<ActionRunner> {
        let (id, body) = (id.to_string(), EditActionRunnerOption { disabled });
        match &self.scope {
            OwnerScope::Repo(slug) => {
                self.api.repo().update_repo_runner(&slug.owner, &slug.name, &id, &body).await
            }
            OwnerScope::Org(org) => self.api.org().update_org_runner(org, &id, &body).await,
            OwnerScope::Me => self.api.user().update_user_runner(&id, &body).await,
            OwnerScope::Global => self.api.admin().update_admin_runner(&id, &body).await,
        }
    }

    async fn delete(&self, id: i64) -> Result<()> {
        let id = id.to_string();
        match &self.scope {
            OwnerScope::Repo(slug) => {
                self.api.repo().delete_repo_runner(&slug.owner, &slug.name, &id).await
            }
            OwnerScope::Org(org) => self.api.org().delete_org_runner(org, &id).await,
            OwnerScope::Me => self.api.user().delete_user_runner(&id).await,
            OwnerScope::Global => self.api.admin().delete_admin_runner(&id).await,
        }
    }

    /// A registration token, read from the `token` field of the server's answer.
    async fn registration_token(&self) -> Result<String> {
        let answer = match &self.scope {
            OwnerScope::Repo(slug) => {
                self.api.repo().create_runner_registration_token(&slug.owner, &slug.name).await?
            }
            OwnerScope::Org(org) => self.api.org().create_runner_registration_token(org).await?,
            OwnerScope::Me => self.api.user().create_runner_registration_token().await?,
            OwnerScope::Global => self.api.admin().create_runner_registration_token().await?,
        };
        answer
            .get("token")
            .and_then(serde_json::Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| usage(format!("{} answered without a registration token", self.scope)))
    }

    /// The runner `r` names: by id, read directly; by name, the one runner of the scope that
    /// has it.
    pub(crate) async fn resolve(&self, r: &RunnerRef) -> Result<ActionRunner> {
        match r {
            RunnerRef::Id(id) => self.get(*id).await,
            RunnerRef::Name(name) => {
                let (all, _) = self.list(false).await?;
                pick(&all, name, |r| r.name.as_str(), Matching::Exact).cloned().map_err(|miss| {
                    miss.into_error(RUNNER, name, &self.scope, &self.collection(), |r| {
                        r.id.to_string()
                    })
                })
            }
        }
    }
}

/// `runner list`, and what `run runners` and `admin runner list` print.
pub(crate) async fn list(
    runners: &Runners<'_>,
    term: &Term,
    emit: &mut Emit,
    globals: &GlobalOpts,
    args: &ListArgs,
) -> Result<()> {
    let (mut items, total) = runners.list(args.disabled).await?;
    // Filtered here because no runner route takes a status.
    if let Some(want) = &args.status {
        items.retain(|r| r.status.eq_ignore_ascii_case(want.as_str()));
    }
    let window = Window::new(args.limit, globals);
    window.apply_vec(&mut items);
    let total = u64::try_from(total).ok().filter(|_| args.status.is_none());
    emit.list_value(
        support::to_value(&items)?,
        items.len(),
        Shown::truncated("runners").total(total),
        |t| {
            t.headers(["ID", "NAME", "STATUS", "LABELS", "BUSY", "DISABLED"]);
            for r in &items {
                t.row([
                    r.id.to_string(),
                    defang_line(&r.name),
                    support::render::state_cell(term, defang_line(&r.status)),
                    defang_line(&labels(r)),
                    support::render::yes_no(r.busy, YesNo::YesBlank).to_owned(),
                    support::render::yes_no(r.disabled, YesNo::YesBlank).to_owned(),
                ]);
            }
        },
    )?;
    if items.is_empty() && !window.skips() && matches!(runners.scope, OwnerScope::Repo(_)) {
        support::note(
            term,
            "no runner is registered against this repository. Gitea lists organization and \
             instance runners separately — try `gea runner list --org <owner>` or `--admin` — and \
             if none of those carry the labels your workflows' `runs-on:` values name, jobs will \
             wait forever. Register one with `gea runner token` and `act_runner register`.",
        );
    }
    Ok(())
}

/// A runner's label names as `a, b`, or a dash: in a runner table an empty label set is itself
/// the thing being looked for.
pub(crate) fn labels(r: &ActionRunner) -> String {
    let names: Vec<String> = r.labels.iter().map(|l| l.name.clone()).collect();
    crate::cmd::run::labels(&names)
}

fn rows(term: &Term, r: &ActionRunner) -> Vec<(String, String)> {
    vec![
        ("id".to_owned(), r.id.to_string()),
        fact("name", &r.name),
        ("status".to_owned(), support::render::state_cell(term, defang_line(&r.status))),
        ("busy".to_owned(), support::render::yes_no(r.busy, YesNo::YesNo).to_owned()),
        ("disabled".to_owned(), support::render::yes_no(r.disabled, YesNo::YesNo).to_owned()),
        ("ephemeral".to_owned(), support::render::yes_no(r.ephemeral, YesNo::YesNo).to_owned()),
        fact("labels", labels(r)),
    ]
}

/// `enable` and `disable`. A runner already in the asked state is a note, and nothing is sent.
async fn toggle(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &OneArgs,
    disable: bool,
) -> Result<()> {
    let runners = Runners { api, scope: args.scope.resolve(rt, globals)? };
    let runner = runners.resolve(&args.runner).await?;
    let word = if disable { "disabled" } else { "enabled" };
    if runner.disabled == disable {
        support::note(
            rt.term(),
            &format!("runner {} (id {}) is already {word}", runner.name, runner.id),
        );
        return Ok(());
    }
    runners.set_disabled(runner.id, disable).await?;
    support::note(
        rt.term(),
        &format!("{word} runner {} (id {}) of {}", runner.name, runner.id, runners.scope),
    );
    Ok(())
}

/// Resolve every runner, confirm once, unregister each. Shared with `admin runner delete`.
pub(crate) async fn delete(
    runners: &Runners<'_>,
    term: &Term,
    targets: &[RunnerRef],
    yes: YesArg,
) -> Result<()> {
    let plan =
        Plan::resolve(targets, async |r: &RunnerRef| runners.resolve(r).await, |r| r.id).await?;
    plan.confirm(yes, |r| {
        format!("unregister runner {} (id {}) from {}", r.name, r.id, runners.scope)
    })?;
    plan.run(async |r| {
        runners.delete(r.id).await?;
        support::note(
            term,
            &format!(
                "unregistered runner {} (id {}); its process keeps running but gets no new jobs",
                r.name, r.id
            ),
        );
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests;
