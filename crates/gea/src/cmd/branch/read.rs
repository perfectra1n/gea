//! `gea branch list`, `view`, and `protection list|view`.

use clap::{Args as ClapArgs, Subcommand};
use gitea_core::error::{Resource, Result};
use gitea_core::http::encode;
use gitea_core::types::CommitSha;
use gitea_core::types::sha::abbreviate;
use gitea_model::{Branch, BranchProtection};

use crate::args::RefName;
use crate::cmd::protection::{self, RuleLookup};
use crate::cmd::support::render::{Blank, YesNo, ago, dash, fact_name, fact_prose, yes_no};
use crate::cmd::support::{self, Emit, Shown, resolve};
use crate::global::GlobalOpts;
use crate::output::table::Cell;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the repository's branches, marking the default and the protected ones.

  gea branch list
  gea branch list -S release
  gea branch list --json name,protected --jq '.[] | select(.protected) | .name'")]
pub struct ListArgs {
    /// Only branches whose name contains this text
    #[arg(short = 'S', long, value_name = "TEXT")]
    pub search: Option<String>,

    /// Maximum number of branches (also settable as --limit)
    #[arg(short = 'L', value_name = "N")]
    pub limit: Option<usize>,

    /// Open the repository's branches page in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a branch: its tip, its protection, and whether you may push to it or merge into it.

Without BRANCH, shows the branch you are on, or the default branch outside a checkout.

  gea branch view
  gea branch view main --json name,protected,user_can_push
  gea branch view release/1.2 -w")]
pub struct ViewArgs {
    /// The branch. Defaults to the branch you are on
    #[arg(value_name = "BRANCH")]
    pub branch: Option<RefName>,

    /// Open the branch in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ProtectionArgs {
    #[command(subcommand)]
    pub command: ProtectionCmd,
}

#[derive(Debug, Subcommand)]
pub enum ProtectionCmd {
    /// List the repository's branch protection rules
    #[command(long_about = "\
List the repository's branch protection rules.

  gea branch protection list
  gea branch protection list --json rule_name,required_approvals")]
    List,
    /// Show one branch protection rule
    View(ProtectionViewArgs),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show one branch protection rule, named by the branch it protects or by its pattern.

  gea branch protection view main
  gea branch protection view 'release/*' --json status_check_contexts")]
pub struct ProtectionViewArgs {
    /// The branch the rule protects, or the rule's pattern
    #[arg(value_name = "BRANCH|PATTERN")]
    pub rule: String,
}

pub async fn list(rt: &Runtime, globals: &GlobalOpts, a: &ListArgs, emit: &mut Emit) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    if a.web {
        return support::Interact::of(rt)
            .open(&support::WebUrl::root(rt).repo(&slug)?.segment("branches")?);
    }
    let api = support::api(rt);
    let query =
        gitea_client::query::RepoListBranchesQuery { q: a.search.clone(), ..Default::default() };
    let ops = api.repo();
    let branches =
        support::fetch(globals, a.limit, ops.list_branches(&slug.owner, &slug.name, &query), |p| {
            ops.list_branches_page(&slug.owner, &slug.name, &query, p)
        })
        .await?;
    let shown = branches.counted("branches");
    let branches = branches.items;
    // Only the human view marks the default branch, so only it pays for asking which that is.
    let default =
        if emit.machine() { String::new() } else { resolve::default_branch(&api, &slug).await? };
    emit.list(&branches, shown, |table| {
        table.headers(["BRANCH", "COMMIT", "UPDATED", ""]);
        for b in &branches {
            let commit = b.commit.as_ref();
            table.name_row([
                b.name.clone(),
                commit.map(|c| abbreviate(&c.id, CommitSha::SHORT).to_owned()).unwrap_or_default(),
                ago(commit.and_then(|c| c.timestamp.as_ref()), Blank::Empty),
                marks(b, &default),
            ]);
        }
    })
}

/// `default`, `protected`, both, or nothing: the last column of the list.
fn marks(b: &Branch, default: &str) -> String {
    let mut marks = Vec::new();
    if b.name == default {
        marks.push("default");
    }
    if b.protected {
        marks.push("protected");
    }
    marks.join(", ")
}

pub async fn view(rt: &Runtime, globals: &GlobalOpts, a: &ViewArgs, emit: &mut Emit) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = ctx.slug.clone();
    let api = support::api(rt);
    let here = a.branch.is_none() && resolve::checkout_is_of(rt, ctx).await?;
    let name = match &a.branch {
        Some(b) => b.to_string(),
        // The checkout's branch says something only about the checkout's repository.
        None if here => resolve::current_or_default_branch(rt.git(), &api, &slug).await?,
        None => resolve::default_branch(&api, &slug).await?,
    };
    if a.web {
        return support::Interact::of(rt).open(
            // A branch's `/` stays a `/`, as Gitea writes its own links.
            &support::WebUrl::root(rt)
                .repo(&slug)?
                .segment("src")?
                .segment("branch")?
                .path(&encode::path_like(&name)?),
        );
    }
    let branch = api
        .repo()
        .get_branch(&slug.owner, &slug.name, &name)
        .await
        .map_err(|e| resolve::retarget_missing(e, Resource::Branch, &name, &slug))?;
    emit.detail(support::to_value(&branch)?, branch_rows(&branch))
}

/// A branch as a detail view: its tip, its protection, and what the caller may do on it. Every
/// value is defanged by the table ([`fact_name`], [`fact_prose`]): the message is prose.
pub(crate) fn branch_rows(b: &Branch) -> Vec<(String, Cell)> {
    let commit = b.commit.as_ref();
    let row = |k: &str, v: String| if k == "message" { fact_prose(k, v) } else { fact_name(k, v) };
    vec![
        row("branch", b.name.clone()),
        row("commit", commit.map(|c| c.id.clone()).unwrap_or_default()),
        row(
            "message",
            commit.and_then(|c| c.message.lines().next()).unwrap_or_default().to_owned(),
        ),
        row(
            "author",
            commit.and_then(|c| c.author.as_ref()).map(|u| u.name.clone()).unwrap_or_default(),
        ),
        row("updated", ago(commit.and_then(|c| c.timestamp.as_ref()), Blank::Dash)),
        row(
            "protected",
            if b.protected { dash(&b.effective_branch_protection_name) } else { "no".to_owned() },
        ),
        row("required approvals", b.required_approvals.to_string()),
        row("status checks", required_checks(b.enable_status_check, &b.status_check_contexts)),
        row("you can push", yes_no(b.user_can_push, YesNo::YesNo).to_owned()),
        row("you can merge", yes_no(b.user_can_merge, YesNo::YesNo).to_owned()),
    ]
}

/// Every branch protection rule of the repository; the route returns them all at once.
pub(crate) async fn rules(
    api: &gitea_client::Api,
    slug: &gitea_core::types::RepoSlug,
) -> Result<Vec<BranchProtection>> {
    api.repo().list_branch_protection(&slug.owner, &slug.name).await
}

pub async fn protection_list(rt: &Runtime, globals: &GlobalOpts, emit: &mut Emit) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let all = rules(&support::api(rt), &slug).await?;
    let shown = Shown::counted("branch protection rules").total(Some(all.len() as u64));
    emit.list(&all, shown, |table| {
        table.headers(["RULE", "APPROVALS", "PUSH", "STATUS CHECKS", "PRIORITY"]);
        for r in &all {
            table.name_row([
                protection::Rule::pattern(r).to_owned(),
                r.required_approvals.to_string(),
                pushers(r),
                required_checks(r.enable_status_check, &r.status_check_contexts),
                r.priority.to_string(),
            ]);
        }
    })
}

pub async fn protection_view(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &ProtectionViewArgs,
    emit: &mut Emit,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let all = rules(&support::api(rt), &slug).await?;
    let rule = protection::require(&all, RuleLookup::LiteralBranch(&a.rule), &slug)?;
    emit.detail(support::to_value(rule)?, rule_rows(rule))
}

/// The status checks a rule (or a branch's effective rule) requires, in words: `not required`
/// when checks are switched off, whatever contexts the server still keeps, else the contexts.
/// The one reading for the list, the branch view and the rule view.
pub(crate) fn required_checks(enabled: bool, contexts: &[String]) -> String {
    if enabled { dash(&contexts.join(", ")) } else { "not required".to_owned() }
}

/// Who may push straight to a protected branch.
///
/// Decided from the rule's switches, never from the words it prints: a user named `no` on the
/// allow-list prints as `no` too, and reads nothing like "no direct pushes".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pushers {
    /// Pushing is switched off.
    Nobody,
    /// Pushing is on with no allow-list: everyone with write access.
    AnyoneWithWrite,
    /// Only the allow-list's users and teams, as `alice, team core` (`-` when it is empty).
    Only(String),
}

impl Pushers {
    pub(crate) fn of(r: &BranchProtection) -> Self {
        if !r.enable_push {
            return Self::Nobody;
        }
        if !r.enable_push_whitelist {
            return Self::AnyoneWithWrite;
        }
        let names: Vec<String> = r
            .push_whitelist_usernames
            .iter()
            .cloned()
            .chain(r.push_whitelist_teams.iter().map(|t| format!("team {t}")))
            .collect();
        Self::Only(dash(&names.join(", ")))
    }
}

/// In words: `no`, `anyone with write`, or the names.
impl std::fmt::Display for Pushers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nobody => f.write_str("no"),
            Self::AnyoneWithWrite => f.write_str("anyone with write"),
            Self::Only(names) => f.write_str(names),
        }
    }
}

/// Who may push straight to a protected branch, in words: [`Pushers`]'s `Display`.
pub(crate) fn pushers(r: &BranchProtection) -> String {
    Pushers::of(r).to_string()
}

/// A protection rule as a detail view: what it protects and every setting gea can change, every
/// value defanged by the table as a name ([`fact_name`]).
pub(crate) fn rule_rows(r: &BranchProtection) -> Vec<(String, Cell)> {
    let row = |k: &str, v: String| fact_name(k, v);
    let mut rows = vec![
        row("rule", protection::Rule::pattern(r).to_owned()),
        row("required approvals", r.required_approvals.to_string()),
        row("direct pushes", pushers(r)),
        row("status checks", required_checks(r.enable_status_check, &r.status_check_contexts)),
        row(
            "block on rejected reviews",
            yes_no(r.block_on_rejected_reviews, YesNo::YesNo).to_owned(),
        ),
        row("dismiss stale approvals", yes_no(r.dismiss_stale_approvals, YesNo::YesNo).to_owned()),
        row("require signed commits", yes_no(r.require_signed_commits, YesNo::YesNo).to_owned()),
        row("priority", r.priority.to_string()),
    ];
    if !r.protected_file_patterns.is_empty() {
        rows.push(row("protected files", r.protected_file_patterns.clone()));
    }
    rows
}
