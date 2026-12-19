//! `gea tag protect` and `gea tag unprotect`.
//!
//! A tag protection rule says who may create (and delete) tags matching a pattern; everybody
//! else is refused. So a rule with nobody on its allow-list blocks every matching tag, for every
//! user, admins included: `protect` refuses to create one, and refuses an edit that would empty
//! one, pointing at `unprotect` instead. The allow-list changes through `--add-allowed` and
//! `--remove-allowed` on what the rule holds now.

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_model::{CreateTagProtectionOption, EditTagProtectionOption, TagProtection};

use super::read::{rule_rows, rules};
use crate::args::{Principal, YesArg};
use crate::cmd::protection::{self, AllowListEdit, Rule, RuleLookup, RulePattern};
use crate::cmd::support::set_edit::{Compare, SetEdit};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Protect tags matching a pattern, or change who may create them.

Only the users and ORG/TEAMs on a rule's allow-list may create or delete matching tags, so a
new rule needs at least one --add-allowed: a rule that allows nobody blocks every tag it
matches.

  gea tag protect 'v*' --add-allowed @me
  gea tag protect 'v*' --add-allowed acme/release --remove-allowed alice
  gea tag protect 'release-*' 'v*' --add-allowed bob")]
pub struct ProtectArgs {
    /// Tag names or globs, each with a rule of its own
    #[arg(value_name = "PATTERN", required = true, num_args = 1..)]
    pub patterns: Vec<RulePattern>,

    /// Let this user or ORG/TEAM create matching tags. Repeatable
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub add_allowed: Vec<Principal>,

    /// Stop letting this user or ORG/TEAM create matching tags. Repeatable
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub remove_allowed: Vec<Principal>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Remove tag protection rules, named by their pattern. Every rule is found before any is removed.

  gea tag unprotect 'v*'
  gea tag unprotect 'v*' 'release-*' --yes")]
pub struct UnprotectArgs {
    /// The rules' patterns
    #[arg(value_name = "PATTERN", required = true, num_args = 1..)]
    pub patterns: Vec<RulePattern>,

    #[command(flatten)]
    pub yes: YesArg,
}

/// The allow-list edit `protect` was given, checked before the runtime.
pub fn check(a: &ProtectArgs) -> Result<SetEdit<'_, Principal>> {
    let allowed = SetEdit::new(&a.add_allowed, &a.remove_allowed);
    allowed.validate("allowed", Compare::IgnoreCase)?;
    Ok(allowed)
}

/// One checked `protect` target: the rule to edit, or the pattern of the one to create, and the
/// allow-list it ends up with.
#[derive(Debug)]
struct Target {
    pattern: RulePattern,
    existing: Option<TagProtection>,
    users: Vec<String>,
    teams: Vec<String>,
}

pub async fn protect(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &ProtectArgs,
    allowed: SetEdit<'_, Principal>,
    emit: &mut Emit,
) -> Result<()> {
    let slug = rt.repo(globals)?.slug.clone();
    let api = support::api(rt);
    let all = rules(&api, &slug).await?;
    let principals: Vec<&Principal> = allowed.add.iter().chain(allowed.remove).collect();
    protection::check_teams(&api, &slug, &principals).await?;
    let edit = AllowListEdit::resolve(&api, allowed).await?;
    // Every refusal happens here, before the first write.
    let plan = Plan::resolve(
        &a.patterns,
        async |pattern: &RulePattern| {
            let existing = protection::find(&all, RuleLookup::Pattern(pattern), &slug)?.cloned();
            let (users, teams) = match &existing {
                Some(r) => {
                    let absent = edit.absent_removals(&r.whitelist_usernames, &r.whitelist_teams);
                    if !absent.is_empty() {
                        return Err(usage(format!(
                            "{} cannot create tags matching {pattern} now, so removing them \
                             changes nothing",
                            absent.join(", ")
                        )));
                    }
                    edit.apply(&r.whitelist_usernames, &r.whitelist_teams)
                }
                None if edit.removes() => {
                    return Err(usage(format!(
                        "{pattern} has no protection rule yet, so there is nothing to remove; \
                         drop --remove-allowed"
                    )));
                }
                None => edit.apply(&[], &[]),
            };
            if users.is_empty() && teams.is_empty() && !(existing.is_some() && allowed.is_empty()) {
                return Err(usage(match existing {
                    None => format!(
                        "a rule that allows nobody blocks every tag matching {pattern}; add \
                         --add-allowed USER or ORG/TEAM"
                    ),
                    Some(_) => format!(
                        "that would leave nobody allowed, which blocks every tag matching \
                         {pattern}; `gea tag unprotect '{pattern}'` removes the rule instead"
                    ),
                }));
            }
            Ok(Target { pattern: pattern.clone(), existing, users, teams })
        },
        // `protect 'v*' 'v*'` acts once.
        |t: &Target| t.pattern.clone(),
    )
    .await?;
    plan.run(async |t| {
        apply_one(&api, &slug, allowed.is_empty(), edit.added_users(), t, emit).await
    })
    .await
}

/// Create the target's rule, or edit its allow-list, or say there was nothing to change.
async fn apply_one(
    api: &Api,
    slug: &RepoSlug,
    unchanged: bool,
    asked: &[String],
    t: Target,
    emit: &mut Emit,
) -> Result<()> {
    let ops = api.repo();
    let rule = match t.existing {
        Some(current) if unchanged => {
            support::warn(&format!(
                "{} of {slug} is already protected; pass --add-allowed or --remove-allowed to \
                 change who may create its tags",
                t.pattern
            ));
            return emit.detail(support::to_value(&current)?, rule_rows(&current));
        }
        Some(current) => {
            let body = EditTagProtectionOption {
                name_pattern: None,
                whitelist_usernames: Some(t.users),
                whitelist_teams: Some(t.teams),
            };
            let id = i32::try_from(current.key())?;
            let rule = ops.edit_tag_protection(&slug.owner, &slug.name, id, &body).await?;
            emit.done(&format!("Updated the protection of tags {} of {slug}", t.pattern));
            rule
        }
        None => {
            let body = CreateTagProtectionOption {
                name_pattern: Some(t.pattern.to_string()),
                whitelist_usernames: Some(t.users),
                whitelist_teams: Some(t.teams),
            };
            let rule = ops.create_tag_protection(&slug.owner, &slug.name, &body).await?;
            emit.done(&format!("Protected tags {} of {slug}", t.pattern));
            rule
        }
    };
    warn_dropped(asked, &rule);
    emit.detail(support::to_value(&rule)?, rule_rows(&rule))
}

/// Gitea keeps only users who can read the repository on an allow-list and drops the rest
/// without an error; say which were dropped, as `gt` does.
fn warn_dropped(asked: &[String], rule: &TagProtection) {
    for login in asked {
        if !rule.whitelist_usernames.iter().any(|kept| kept.eq_ignore_ascii_case(login)) {
            support::warn(&format!(
                "warning: Gitea did not keep {login} on the allow-list of {}; a user must be \
                 able to read the repository",
                rule.name_pattern
            ));
        }
    }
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
        &a.patterns,
        async |pattern: &RulePattern| {
            let rule = protection::require(&all, RuleLookup::Pattern(pattern), &slug)?;
            Ok((rule.pattern().to_owned(), i32::try_from(rule.key())?))
        },
        |(_, id): &(String, i32)| *id,
    )
    .await?;
    plan.confirm(a.yes, |(pattern, _)| {
        format!("remove tag protection rule {pattern} from {slug}")
    })?;
    plan.run(async |(pattern, id)| {
        api.repo().delete_tag_protection(&slug.owner, &slug.name, id).await?;
        emit.done(&format!("Removed tag protection rule {pattern} from {slug}"));
        Ok(())
    })
    .await
}
