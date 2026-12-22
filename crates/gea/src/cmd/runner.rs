//! `gea runner` — Actions runners at the scope they are registered at: this repository's, an
//! organization's (`--org`), your own (`--user`), or the whole instance's (`--admin`).
//!
//! # A runner is named by its id or its name
//!
//! Every verb but `list` and `token` takes RUNNER: its numeric id, or its exact name within the
//! scope. Gitea does not require runner names to be unique, so a name that two runners share is
//! refused with both ids rather than guessed, and told apart by id or by deleting one: Gitea
//! cannot rename a runner. A name may be all digits, so bare digits are read both ways and
//! refused when they are one runner's id and another's name; `id:12` and `name:12` say which.
//!
//! # The older spellings
//!
//! `gea run runners` and `gea admin runner list|delete` came first, and stay: they print through
//! this module, so the three cannot drift apart.
//!
//! # The runner routes page, though the specification says they do not
//!
//! Gitea reads `page` and `limit` on every runner listing, and its specification declares
//! neither, so the listing request is built by hand (`run::list_runners`) and walked to the end.

use std::fmt;
use std::str::FromStr;

use clap::{Args as ClapArgs, Subcommand};
use gitea_client::Api;
use gitea_core::error::Result;
use gitea_core::error::render::{Command, command_with};
use gitea_model::{ActionRunner, EditActionRunnerOption};

use crate::args::{OwnerScope, Refusal, RunnerStatus, YesArg, open_enum};
use crate::cmd::support::render::YesNo;
use crate::cmd::support::resolve::{Matching, Miss, Noun, pick};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Scan, Scanned, Shown, Window, usage};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::Cell;
use crate::output::table::defang_line;
use crate::runtime::Runtime;

/// The field table of one runner, for `list` and `view`.
pub(crate) const RUNNER_FIELDS: FieldTable = FieldTable::Op("getRepoRunner");

/// A runner, called by its name.
const RUNNER: Noun = Noun {
    one: "runner",
    many: "runners",
    called: "named",
    keys: "names",
    field: "name",
    prose: false,
};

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
    /// The runner: its id or its name (`id:12` or `name:12` when digits could be either)
    #[arg(value_name = "RUNNER")]
    pub runner: RunnerRef,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The runners: each an id or a name (`id:12` or `name:12` when digits could be either)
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

/// A runner as typed: its id, its exact name within the scope, or digits that may be either.
///
/// A runner's name is whatever it registered with, digits included, so bare digits are read
/// both ways and refused when they name two runners; `id:12` and `name:12` say which is meant.
/// Only bare ASCII digits are digits: `+7` is a name, and `007` is matched as a name as typed,
/// never as `7`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunnerRef {
    /// `id:12`: only the id.
    Id(i64),
    /// `name:12`, or anything that is not all digits: only the name.
    Name(String),
    /// `12`: the runner with that id or the one named `typed`, refused when they differ.
    Digits { id: i64, typed: String },
    /// `admin runner delete 12`: the runner with that id, read alone; the one named `typed`
    /// only when no runner has the id. The id meaning that command has always had, kept cheap.
    IdFirst { id: i64, typed: String },
}

impl RunnerRef {
    /// [`RunnerRef::IdFirst`] for bare digits spelled as the id they parse to (`12`, not `012`),
    /// which cannot be meant as anything else as plausibly; anything else unchanged.
    pub(crate) fn id_first(self) -> Self {
        match self {
            Self::Digits { id, typed } if typed == id.to_string() => Self::IdFirst { id, typed },
            other => other,
        }
    }
}

/// Bare ASCII digits, as an id: `None` for anything else (`+7`, ` 7`, `٧`), or digits too long
/// for one.
fn bare_digits(s: &str) -> Option<i64> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten()
}

impl FromStr for RunnerRef {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        if s.trim().is_empty() {
            return Err(Refusal::new("the runner is empty; pass its id or its name"));
        }
        if let Some(id) = s.strip_prefix("id:") {
            return bare_digits(id).map(Self::Id).ok_or_else(|| {
                Refusal::new(format!(
                    "{id:?} is not a runner id; id: takes the number `gea runner list` shows"
                ))
            });
        }
        if let Some(name) = s.strip_prefix("name:") {
            if name.is_empty() {
                return Err(Refusal::new("name: is empty; pass the runner's name after it"));
            }
            return Ok(Self::Name(name.to_owned()));
        }
        Ok(match bare_digits(s) {
            Some(id) => Self::Digits { id, typed: s.to_owned() },
            None => Self::Name(s.to_owned()),
        })
    }
}

impl fmt::Display for RunnerRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Id(id) => write!(f, "id:{id}"),
            Self::Digits { typed, .. } | Self::IdFirst { typed, .. } => f.write_str(typed),
            Self::Name(name) => f.write_str(name),
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    // A registration token registers runners until it is reset: `--output`'s file keeps it
    // from other users.
    let emit = if matches!(args.command, Cmd::Token(_)) { emit.secret() } else { emit };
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
                // The token is minted by asking for it: its destination first.
                emit.open_now()?;
                let token = runners.registration_token().await?;
                emit.credential(&token)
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

/// What a runner is resolved for: a delete never acts on a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// `view`, `enable`, `disable`.
    Read,
    /// `delete`.
    Delete,
}

/// The warning that digits were taken as an id because the listing that checks they are not
/// also a runner's name failed with `why`.
fn skipped_name_check(scope: &OwnerScope, typed: &str, why: &str, id: i64) -> String {
    format!(
        "warning: could not list the runners of {scope} to check whether {} is also a runner's \
         name ({why}); using runner {id} by its id",
        defang_line(typed)
    )
}

/// The runner routes of one scope: the only place [`OwnerScope`] meets them.
pub(crate) struct Runners<'a> {
    pub api: &'a Api,
    pub scope: OwnerScope,
}

impl Runners<'_> {
    /// The runners at the scope that `judge` keeps, through `window`: every page, as
    /// [`crate::cmd::run::list_runners`] walks them.
    pub(crate) async fn list(
        &self,
        disabled: bool,
        window: Window,
        judge: impl FnMut(&ActionRunner) -> Scan,
    ) -> Result<Scanned<ActionRunner>> {
        crate::cmd::run::list_runners(self.api, &self.scope, disabled, window, judge).await
    }

    /// Every runner at the scope.
    async fn all(&self) -> Result<Vec<ActionRunner>> {
        let everything = Window::new(None, &GlobalOpts { paginate: true, ..GlobalOpts::default() });
        Ok(self.list(false, everything, |_| Scan::Keep).await?.items)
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

    /// The runner `r` names, to read or toggle: by id, read directly; by name, the one runner
    /// of the scope that has it; by digits, whichever of the two exists, refused when both do
    /// and differ (the id alone when the name check cannot be made, with a warning).
    pub(crate) async fn resolve(&self, r: &RunnerRef) -> Result<ActionRunner> {
        self.resolve_for(r, Purpose::Read).await
    }

    /// [`Runners::resolve`] for a delete, which never acts on a guess: digits whose name check
    /// cannot be made (the listing failed twice) are refused, with `id:N` as the way to skip it.
    pub(crate) async fn resolve_to_delete(&self, r: &RunnerRef) -> Result<ActionRunner> {
        self.resolve_for(r, Purpose::Delete).await
    }

    async fn resolve_for(&self, r: &RunnerRef, purpose: Purpose) -> Result<ActionRunner> {
        match r {
            RunnerRef::Id(id) => self.get(*id).await,
            RunnerRef::Name(name) => self.named(&self.all().await?, name),
            RunnerRef::Digits { id, typed } => {
                let (by_id, all) = futures::join!(self.get(*id), self.all());
                let all = match (all, &by_id, purpose) {
                    // A delete reads the listing once more before it gives up on the check.
                    (Err(_), Ok(_), Purpose::Delete) => self.all().await,
                    (all, _, Purpose::Read | Purpose::Delete) => all,
                };
                let (all, by_id) = match (all, by_id) {
                    (Ok(all), by_id) => (all, by_id),
                    // The id answered but the name check could not be made: to read or toggle,
                    // the id is what the digits most plainly say, so it is used, and the skipped
                    // check said. A delete does not act on that guess.
                    (Err(e), Ok(runner)) => {
                        return match purpose {
                            Purpose::Read => {
                                support::warn(&skipped_name_check(
                                    &self.scope,
                                    typed,
                                    &e.to_string(),
                                    runner.id,
                                ));
                                Ok(runner)
                            }
                            Purpose::Delete => Err(e.with_hint(format!(
                                "the runners of {} could not be listed to check whether {} is \
                                 also a runner's name, so nothing was deleted; pass `id:{}` to \
                                 delete runner {} by its id without that check",
                                self.scope,
                                defang_line(typed),
                                runner.id,
                                runner.id
                            ))),
                        };
                    }
                    (Err(e), Err(by_id)) if by_id.not_found().is_some() => return Err(e),
                    (Err(_), Err(by_id)) => return Err(by_id),
                };
                let named: Vec<String> =
                    all.iter().filter(|r| r.name == *typed).map(|r| r.id.to_string()).collect();
                match by_id {
                    Ok(runner) if named.iter().all(|n| *n == runner.id.to_string()) => Ok(runner),
                    Ok(runner) => Err(usage(format!(
                        "{} is both the id of runner {} ({}) and the name of runner {} in {}; \
                         pass `id:{typed}` or `name:{typed}` to say which",
                        defang_line(typed),
                        runner.id,
                        defang_line(&runner.name),
                        defang_line(&named.join(", ")),
                        self.scope
                    ))),
                    // The scope's listing answered, so a 404 here is the runner, even where the
                    // classifier cannot tell it from a missing repository.
                    Err(e) if e.not_found().is_some() && !named.is_empty() => {
                        self.named(&all, typed)
                    }
                    Err(e) => Err(e),
                }
            }
            RunnerRef::IdFirst { id, typed } => match self.get(*id).await {
                Ok(runner) => Ok(runner),
                Err(e) if e.not_found().is_some() => self.named(&self.all().await?, typed),
                Err(e) => Err(e),
            },
        }
    }

    /// The one runner in `all` called `name`. Several are refused with a way to tell them apart
    /// that works: by id, or by deleting one. Not [`Miss::into_error`]'s rename, because Gitea
    /// cannot rename a runner: its edit route takes only `disabled`, and a runner's name is the
    /// one it registered with.
    fn named(&self, all: &[ActionRunner], name: &str) -> Result<ActionRunner> {
        match pick(all, name, |r| r.name.as_str(), Matching::Exact) {
            Ok(runner) => Ok(runner.clone()),
            Err(miss @ Miss::None { .. }) => {
                Err(miss.into_error(RUNNER, name, &self.scope, &self.collection(), |r| {
                    r.id.to_string()
                }))
            }
            Err(Miss::Ambiguous { hits }) => {
                let ids: Vec<String> = hits.iter().map(|r| r.id.to_string()).collect();
                let first = ids.first().map_or("", String::as_str);
                Err(usage(format!(
                    "{} has {} runners named {} (ids {}); Gitea does not require runner names to \
                     be unique, and gea will not guess which you meant. Name one by its id, as in \
                     `{}`; to tell them apart for good, remove one with `{}` and register it \
                     again under another name (Gitea cannot rename a runner)",
                    self.scope,
                    hits.len(),
                    crate::output::table::defang_quoted(name),
                    ids.join(", "),
                    self.command(&format!("runner view id:{first}")),
                    self.command(&format!("runner delete id:{first}")),
                )))
            }
        }
    }

    /// `gea <words>` with the flags that select this scope, on this instance.
    fn command(&self, words: &str) -> Command {
        let host = crate::session::instance();
        let cmd = command_with(words, &[], host.as_deref(), None);
        match &self.scope {
            OwnerScope::Repo(slug) => cmd.with_repo(slug),
            OwnerScope::Org(org) => cmd.flag_value("--org", org),
            OwnerScope::Me => cmd.flag("--user"),
            OwnerScope::Global => cmd.flag("--admin"),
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
    // Filtered here because no runner route takes a status.
    let status = args.status.clone();
    let judge = |r: &ActionRunner| match &status {
        Some(want) if !r.status.eq_ignore_ascii_case(want.as_str()) => Scan::Skip,
        _ => Scan::Keep,
    };
    let window = Window::new(args.limit, globals);
    let found = runners.list(args.disabled, window, judge).await?;
    let items = found.items;
    let total = found.total.and_then(|t| u64::try_from(t).ok()).filter(|_| args.status.is_none());
    emit.list_value(
        support::to_value(&items)?,
        items.len(),
        Shown::truncated("runners").total(total),
        |t| {
            t.headers(["ID", "NAME", "STATUS", "LABELS", "BUSY", "DISABLED"]);
            for r in &items {
                t.row([
                    Cell::name(r.id.to_string()),
                    Cell::name(r.name.clone()),
                    support::render::state_cell(term, &r.status),
                    Cell::name(labels(r)),
                    Cell::name(support::render::yes_no(r.busy, YesNo::YesBlank)),
                    Cell::name(support::render::yes_no(r.disabled, YesNo::YesBlank)),
                ]);
            }
        },
    )?;
    // Only an unfiltered empty listing says nothing is registered: `--status` or `--disabled`
    // may have filtered out runners that are there.
    let unfiltered = args.status.is_none() && !args.disabled;
    if let OwnerScope::Repo(slug) = &runners.scope
        && items.is_empty()
        && unfiltered
        && !window.skips()
    {
        let host = crate::session::instance();
        let org =
            gitea_core::error::render::command("runner list --org <owner>", host.as_deref(), None);
        let token = gitea_core::error::render::command("runner token", host.as_deref(), Some(slug));
        support::note(
            term,
            &format!(
                "no runner is registered against this repository. Gitea lists organization and \
                 instance runners separately — try `{org}` or `--admin` — and if none of those \
                 carry the labels your workflows' `runs-on:` values name, jobs will wait \
                 forever. Register one with `{token}` and `act_runner register`."
            ),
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

fn rows(term: &Term, r: &ActionRunner) -> Vec<(String, Cell)> {
    vec![
        ("id".to_owned(), Cell::name(r.id.to_string())),
        ("name".to_owned(), Cell::name(r.name.clone())),
        ("status".to_owned(), support::render::state_cell(term, &r.status)),
        ("busy".to_owned(), Cell::name(support::render::yes_no(r.busy, YesNo::YesNo))),
        ("disabled".to_owned(), Cell::name(support::render::yes_no(r.disabled, YesNo::YesNo))),
        ("ephemeral".to_owned(), Cell::name(support::render::yes_no(r.ephemeral, YesNo::YesNo))),
        ("labels".to_owned(), Cell::name(labels(r))),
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
            &format!("runner {} (id {}) is already {word}", defang_line(&runner.name), runner.id),
        );
        return Ok(());
    }
    runners.set_disabled(runner.id, disable).await?;
    support::note(
        rt.term(),
        &format!(
            "{word} runner {} (id {}) of {}",
            defang_line(&runner.name),
            runner.id,
            runners.scope
        ),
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
        Plan::resolve(targets, async |r: &RunnerRef| runners.resolve_to_delete(r).await, |r| r.id)
            .await?;
    plan.confirm(yes, |r| {
        format!("unregister runner {} (id {}) from {}", defang_line(&r.name), r.id, runners.scope)
    })?;
    plan.run(async |r| {
        runners.delete(r.id).await?;
        support::note(
            term,
            &format!(
                "unregistered runner {} (id {}); its process keeps running but gets no new jobs",
                defang_line(&r.name),
                r.id
            ),
        );
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests;
