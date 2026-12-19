//! `gea branch protect` and `gea branch unprotect`.
//!
//! # Create or patch, and never lose a setting
//!
//! `protect` makes a rule when the branch or pattern has none and edits the one there is
//! otherwise. An edit sends **only** the fields a flag named: `--required-approvals 2` on a rule
//! that requires `ci/build` leaves `ci/build` required. Lists change through `--add-X` and
//! `--remove-X`, applied to the rule's current list, never by replacing it, because replacing a
//! set silently drops whatever another admin added.
//!
//! A **new** rule follows `gt`'s defaults rather than Gitea's (0 approvals, pushes allowed): one
//! approval is required and nobody pushes directly, unless the flags say otherwise. A rule that
//! protects nothing is not worth creating.
//!
//! # One branch, one rule
//!
//! `gea branch protect main` makes a rule for exactly `main`. Gitea reads every rule name as a
//! glob, so a branch name with a glob character in it gets those characters escaped
//! ([`RulePattern::exactly`]); `--pattern 'release/*'` is the way to ask for a glob.

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::error::{Resource, Result};
use gitea_core::types::RepoSlug;
use gitea_model::{BranchProtection, CreateBranchProtectionOption, EditBranchProtectionOption};

use super::read::{pushers, rule_rows, rules};
use crate::args::{Principal, RefName, Switch, YesArg, resolve_users};
use crate::cmd::protection::{self, Rule, RulePattern};
use crate::cmd::support::set_edit::{Compare, SetEdit};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// What a new rule requires when `--required-approvals` is not given.
const DEFAULT_APPROVALS: i64 = 1;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Protect branches, or change how they are protected.

Each BRANCH gets a rule of its own; --pattern protects every branch matching a glob. A rule
that exists is edited, and only the settings named by a flag change. A new rule requires 1
approval and allows no direct pushes unless the flags say otherwise.

Adding or removing pushers turns the allow-list on (only those listed may push directly), or,
when it ends up empty, turns direct pushes off.

  gea branch protect main
  gea branch protect main --required-approvals 2 --add-status-check ci/build
  gea branch protect main --add-pusher alice --add-pusher acme/release
  gea branch protect --pattern 'release/*' --block-on-rejected-reviews
  gea branch protect main --remove-status-check ci/build")]
pub struct ProtectArgs {
    /// Branches to protect, each with a rule of its own
    #[arg(value_name = "BRANCH", conflicts_with = "pattern")]
    pub branches: Vec<RefName>,

    /// Protect every branch matching this glob, e.g. 'release/*'
    #[arg(long, value_name = "GLOB")]
    pub pattern: Option<RulePattern>,

    /// Approving reviews a pull request needs (a new rule defaults to 1)
    #[arg(long, value_name = "N")]
    pub required_approvals: Option<u32>,

    /// Let this user or ORG/TEAM push directly. Repeatable
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub add_pusher: Vec<Principal>,

    /// Stop letting this user or ORG/TEAM push directly. Repeatable
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub remove_pusher: Vec<Principal>,

    /// Require this status check (a context, or a glob of them) to pass. Repeatable
    #[arg(long, value_name = "CONTEXT")]
    pub add_status_check: Vec<String>,

    /// Stop requiring this status check. Repeatable
    #[arg(long, value_name = "CONTEXT")]
    pub remove_status_check: Vec<String>,

    /// Block merging while a review requests changes
    #[arg(long, overrides_with = "no_block_on_rejected_reviews")]
    pub block_on_rejected_reviews: bool,

    /// Allow merging while a review requests changes
    #[arg(long, overrides_with = "block_on_rejected_reviews")]
    pub no_block_on_rejected_reviews: bool,

    /// Dismiss approvals when new commits are pushed
    #[arg(long, overrides_with = "no_dismiss_stale_approvals")]
    pub dismiss_stale_approvals: bool,

    /// Keep approvals when new commits are pushed
    #[arg(long, overrides_with = "dismiss_stale_approvals")]
    pub no_dismiss_stale_approvals: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Remove branch protection rules, named by the branch they protect or by their pattern. Every
rule is found before any is removed.

A branch protected only by a pattern rule is refused, naming that rule: removing it would
unprotect every branch it matches.

  gea branch unprotect main
  gea branch unprotect 'release/*' main --yes")]
pub struct UnprotectArgs {
    /// The branch a rule protects, or a rule's pattern
    #[arg(value_name = "BRANCH|PATTERN", required = true, num_args = 1..)]
    pub rules: Vec<String>,

    #[command(flatten)]
    pub yes: YesArg,
}

/// Everything `protect` was asked to change, checked before the runtime.
#[derive(Debug, Clone, Copy)]
pub struct ProtectionChange<'a> {
    approvals: Option<u32>,
    pushers: SetEdit<'a, Principal>,
    checks: SetEdit<'a, String>,
    block_on_rejected: Switch,
    dismiss_stale: Switch,
}

/// The pushers of a change with `@me` resolved: logins and team names, to add and to remove.
#[derive(Debug, Default)]
pub struct Pushers {
    add_users: Vec<String>,
    remove_users: Vec<String>,
    add_teams: Vec<String>,
    remove_teams: Vec<String>,
}

impl<'a> ProtectionChange<'a> {
    /// The change the flags describe. No BRANCH and no `--pattern`, or the same value added and
    /// removed, is a usage error.
    pub fn check(a: &'a ProtectArgs) -> Result<Self> {
        // Not a clap requirement, so a bare `--json` can list the fields first.
        if a.branches.is_empty() && a.pattern.is_none() {
            return Err(usage("pass the BRANCH to protect, or --pattern GLOB"));
        }
        let pushers = SetEdit::new(&a.add_pusher, &a.remove_pusher);
        pushers.validate("pusher", Compare::IgnoreCase)?;
        let checks = SetEdit::new(&a.add_status_check, &a.remove_status_check);
        checks.validate("status-check", Compare::Exact)?;
        Ok(Self {
            approvals: a.required_approvals,
            pushers,
            checks,
            block_on_rejected: Switch::from_flags(
                a.block_on_rejected_reviews,
                a.no_block_on_rejected_reviews,
            ),
            dismiss_stale: Switch::from_flags(
                a.dismiss_stale_approvals,
                a.no_dismiss_stale_approvals,
            ),
        })
    }

    /// No flag named a setting.
    pub fn is_empty(&self) -> bool {
        self.approvals.is_none()
            && self.pushers.is_empty()
            && self.checks.is_empty()
            && self.block_on_rejected == Switch::Untouched
            && self.dismiss_stale == Switch::Untouched
    }

    /// Whether the change removes anything, which a rule that does not exist yet cannot have.
    fn removes(&self) -> bool {
        !self.pushers.remove.is_empty() || !self.checks.remove.is_empty()
    }

    /// Every principal the change names, for [`protection::check_teams`].
    fn principals(&self) -> Vec<&'a Principal> {
        self.pushers.add.iter().chain(self.pushers.remove).collect()
    }

    /// The pushers with `@me` resolved (one `GET /user` however many say it).
    pub async fn pushers(&self, api: &Api) -> Result<Pushers> {
        let side = async |list: &[Principal]| -> Result<(Vec<String>, Vec<String>)> {
            let (users, teams) = Principal::split(list);
            let users: Vec<crate::args::UserArg> = users.into_iter().cloned().collect();
            Ok((
                resolve_users(api, &users).await?,
                teams.iter().map(|t| t.team().to_owned()).collect(),
            ))
        };
        let (add_users, add_teams) = side(self.pushers.add).await?;
        let (remove_users, remove_teams) = side(self.pushers.remove).await?;
        Ok(Pushers { add_users, remove_users, add_teams, remove_teams })
    }

    /// The body that creates a rule for `pattern`, with the defaults the module docs give.
    pub fn create_body(
        &self,
        pushers: &Pushers,
        pattern: &RulePattern,
    ) -> CreateBranchProtectionOption {
        let may_push = !(pushers.add_users.is_empty() && pushers.add_teams.is_empty());
        let checks = !self.checks.add.is_empty();
        CreateBranchProtectionOption {
            rule_name: Some(pattern.to_string()),
            required_approvals: Some(self.approvals.map_or(DEFAULT_APPROVALS, i64::from)),
            enable_push: Some(may_push),
            enable_push_whitelist: Some(may_push),
            push_whitelist_usernames: may_push.then(|| pushers.add_users.clone()),
            push_whitelist_teams: may_push.then(|| pushers.add_teams.clone()),
            enable_status_check: Some(checks),
            status_check_contexts: checks.then(|| self.checks.add.to_vec()),
            block_on_rejected_reviews: self.block_on_rejected.get(),
            dismiss_stale_approvals: self.dismiss_stale.get(),
            ..Default::default()
        }
    }

    /// The body that edits `current`: only the fields this change names, with each list computed
    /// from the rule's current one.
    pub fn edit_body(
        &self,
        pushers: &Pushers,
        current: &BranchProtection,
    ) -> EditBranchProtectionOption {
        let mut body = EditBranchProtectionOption {
            required_approvals: self.approvals.map(i64::from),
            block_on_rejected_reviews: self.block_on_rejected.get(),
            dismiss_stale_approvals: self.dismiss_stale.get(),
            ..Default::default()
        };
        if !self.pushers.is_empty() {
            let users = SetEdit::new(&pushers.add_users, &pushers.remove_users)
                .apply(current.push_whitelist_usernames.clone(), Compare::IgnoreCase);
            let teams = SetEdit::new(&pushers.add_teams, &pushers.remove_teams)
                .apply(current.push_whitelist_teams.clone(), Compare::IgnoreCase);
            let may_push = !(users.is_empty() && teams.is_empty());
            body.enable_push = Some(may_push);
            body.enable_push_whitelist = Some(may_push);
            body.push_whitelist_usernames = Some(users);
            body.push_whitelist_teams = Some(teams);
        }
        if !self.checks.is_empty() {
            let contexts = self.checks.apply(current.status_check_contexts.clone(), Compare::Exact);
            body.enable_status_check = Some(!contexts.is_empty());
            body.status_check_contexts = Some(contexts);
        }
        body
    }
}

/// One `protect` target, checked: the pattern its rule has, and that rule when there is one.
#[derive(Debug)]
struct Target {
    pattern: RulePattern,
    existing: Option<BranchProtection>,
}

pub async fn protect(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &ProtectArgs,
    change: &ProtectionChange<'_>,
    emit: &mut Emit,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let api = support::api(rt);
    let all = rules(&api, &slug).await?;
    // Every check that can refuse happens here, before the first write.
    protection::check_teams(&api, &slug, &change.principals()).await?;
    let pushers = change.pushers(&api).await?;
    let check_one = async |pattern: RulePattern| -> Result<Target> {
        let existing = protection::find(&all, pattern.as_str(), &slug)?.cloned();
        if existing.is_none() && change.removes() {
            return Err(usage(format!(
                "{pattern} has no protection rule yet, so there is nothing to remove; drop \
                 --remove-pusher and --remove-status-check"
            )));
        }
        Ok(Target { pattern, existing })
    };
    let plan = match &a.pattern {
        Some(glob) => {
            Plan::resolve(
                std::slice::from_ref(glob),
                async |g: &RulePattern| check_one(g.clone()).await,
                |t: &Target| t.pattern.clone(),
            )
            .await?
        }
        None => {
            Plan::resolve(
                &a.branches,
                async |b: &RefName| {
                    api.repo()
                        .get_branch(&slug.owner, &slug.name, b.as_str())
                        .await
                        .map_err(|e| e.retarget_not_found(Resource::Branch, b, Some(&slug)))?;
                    check_one(RulePattern::exactly(b)).await
                },
                |t: &Target| t.pattern.clone(),
            )
            .await?
        }
    };
    plan.run(async |t| apply_one(&api, &slug, change, &pushers, t, emit).await).await
}

/// Create the target's rule, or patch it, or say there was nothing to change.
async fn apply_one(
    api: &Api,
    slug: &RepoSlug,
    change: &ProtectionChange<'_>,
    pushers: &Pushers,
    t: Target,
    emit: &mut Emit,
) -> Result<()> {
    let ops = api.repo();
    let rule = match &t.existing {
        None => {
            let body = change.create_body(pushers, &t.pattern);
            let rule = ops.create_branch_protection(&slug.owner, &slug.name, &body).await?;
            emit.done(&format!("Protected {} of {slug} ({})", t.pattern, summary(&rule)));
            rule
        }
        Some(current) if change.is_empty() => {
            support::warn(&format!(
                "{} of {slug} is already protected; pass the settings to change",
                t.pattern
            ));
            return emit.detail(support::to_value(current)?, rule_rows(current));
        }
        Some(current) => {
            let body = change.edit_body(pushers, current);
            let rule =
                ops.edit_branch_protection(&slug.owner, &slug.name, &current.key(), &body).await?;
            emit.done(&format!(
                "Updated the protection of {} of {slug} ({})",
                t.pattern,
                summary(&rule)
            ));
            rule
        }
    };
    emit.detail(support::to_value(&rule)?, rule_rows(&rule))
}

/// The rule in a few words: `1 approval required, no direct pushes, checks ci/build`.
fn summary(r: &BranchProtection) -> String {
    let approvals = match r.required_approvals {
        1 => "1 approval required".to_owned(),
        n => format!("{n} approvals required"),
    };
    let push = match pushers(r).as_str() {
        "no" => "no direct pushes".to_owned(),
        who => format!("direct pushes: {who}"),
    };
    let mut parts = vec![approvals, push];
    if r.enable_status_check && !r.status_check_contexts.is_empty() {
        parts.push(format!("checks {}", r.status_check_contexts.join(", ")));
    }
    parts.join(", ")
}

pub async fn unprotect(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &UnprotectArgs,
    emit: &mut Emit,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let api = support::api(rt);
    let all = rules(&api, &slug).await?;
    let plan = Plan::resolve(
        &a.rules,
        async |typed: &String| match protection::require(&all, typed, &slug) {
            Ok(rule) => Ok(rule.key()),
            Err(e) => Err(match covered_by(&api, &slug, typed).await {
                Some(hint) => e.with_hint(hint),
                None => e,
            }),
        },
        String::clone,
    )
    .await?;
    plan.confirm(a.yes, |rule| format!("remove branch protection rule {rule} from {slug}"))?;
    plan.run(async |rule| {
        api.repo().delete_branch_protection(&slug.owner, &slug.name, &rule).await?;
        emit.done(&format!("Removed branch protection rule {rule} from {slug}"));
        Ok(())
    })
    .await
}

/// When `typed` is a branch that a pattern rule protects, the hint naming that rule. Any failure
/// to find out (no such branch, not a branch name) is no hint.
async fn covered_by(api: &Api, slug: &RepoSlug, typed: &str) -> Option<String> {
    let branch = api.repo().get_branch(&slug.owner, &slug.name, typed).await.ok()?;
    let rule = branch.effective_branch_protection_name;
    (branch.protected && !rule.is_empty()).then(|| {
        format!(
            "{typed} is covered by the rule {rule:?}, which protects every branch it matches: \
             `gea branch unprotect '{rule}'`"
        )
    })
}
