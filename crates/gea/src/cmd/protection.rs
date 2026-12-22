//! Branch and tag protection rules, named by the pattern they protect.
//!
//! Gitea keeps a rule as a glob over branch or tag names: `main`, `release/*`, `v*`. Branch rules
//! are addressed by that pattern; tag rules only by a database id nobody knows. Both groups let
//! the user name a rule by what they would type, and this module turns that into the rule:
//!
//! * [`RulePattern`] is the pattern a rule is created with. A rule for **one** branch escapes
//!   the glob metacharacters in its name ([`RulePattern::exactly`]), because Gitea reads every
//!   rule name as a glob: a rule `feat{a,b}` protects `feata` and `featb`, not `feat{a,b}`.
//! * [`find`] and [`require`] find an existing rule by the pattern typed, or by the escaped form
//!   of a branch name, through the one matcher every name lookup uses
//!   (`support::resolve::pick`), and refuse to guess between two rules with the same pattern.
//! * [`check_teams`] checks every `ORG/TEAM` of an allow-list before anything is written: only a
//!   team of the organization that owns the repository can be on one.

use std::fmt;
use std::str::FromStr;

use gitea_client::Api;
use gitea_core::error::Result;
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::TagProtectionId;
use gitea_model::{BranchProtection, TagProtection};

use crate::args::{Principal, RefName, Refusal, UserArg, resolve_users};
use crate::cmd::support::resolve::{self, Matching, Miss, Noun};
use crate::cmd::support::set_edit::{Compare, SetEdit};
use crate::cmd::support::usage;

/// The characters Gitea's glob matcher gives a meaning to, which a rule for one exact name has to
/// escape.
const GLOB_META: &[char] = &['*', '?', '[', ']', '{', '}', '\\'];

/// A protection rule's pattern as Gitea stores it: a glob over branch or tag names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RulePattern(String);

impl RulePattern {
    /// A glob as typed (`--pattern 'release/*'`, `tag protect 'v*'`), kept verbatim. Empty or
    /// whitespace-only is refused: it would match nothing, or everything, depending on the server.
    pub fn glob(raw: &str) -> std::result::Result<Self, Refusal> {
        if raw.trim().is_empty() {
            return Err(Refusal::new("the pattern is empty; pass a name or a glob such as 'v*'"));
        }
        Ok(Self(raw.to_owned()))
    }

    /// The rule for exactly this name: `*?[]{}\` escaped with `\`, so the glob matches the name
    /// and nothing else.
    pub fn exactly(name: &RefName) -> Self {
        Self(escape(name.as_str()))
    }

    /// Whether this is the rule [`RulePattern::exactly`] makes for `name`.
    pub fn is_exactly(pattern: &str, name: &str) -> bool {
        pattern == escape(name)
    }

    /// The pattern as Gitea stores it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for RulePattern {
    type Err = Refusal;

    fn from_str(raw: &str) -> std::result::Result<Self, Refusal> {
        Self::glob(raw)
    }
}

impl fmt::Display for RulePattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `name` with every glob metacharacter escaped.
fn escape(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    for c in name.chars() {
        if GLOB_META.contains(&c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A server-side protection rule, keyed the way its routes address it.
pub trait Rule {
    /// What the edit and delete routes take: the rule name (branch) or the id (tag).
    type Key: Clone + fmt::Display;
    /// The rule in the words a refusal uses.
    const NOUN: Noun;
    /// The route segment under `repos/{owner}/{repo}` its rules live at, for the `gea api`
    /// command an ambiguity names: `None` when the key is the pattern itself, so two rules
    /// for one pattern share it and no route can tell them apart.
    const ROUTE: Option<&'static str>;
    /// The pattern the rule protects.
    fn pattern(&self) -> &str;
    /// What the edit and delete routes take.
    fn key(&self) -> Self::Key;
}

impl Rule for BranchProtection {
    type Key = String;
    const NOUN: Noun = Noun {
        one: "branch protection rule",
        many: "branch protection rules",
        called: "for",
        keys: "patterns",
        field: "rule_name",
        prose: false,
    };
    /// A branch rule is addressed by its name, which is the pattern: two of them are one key.
    const ROUTE: Option<&'static str> = None;

    /// `rule_name`. The deprecated `branch_name` is not read: Gitea fills it with the same
    /// value, and rules made before rule names existed were migrated to one.
    fn pattern(&self) -> &str {
        &self.rule_name
    }

    fn key(&self) -> String {
        self.pattern().to_owned()
    }
}

impl Rule for TagProtection {
    type Key = TagProtectionId;
    const NOUN: Noun = Noun {
        one: "tag protection rule",
        many: "tag protection rules",
        called: "for",
        keys: "patterns",
        field: "name_pattern",
        prose: false,
    };
    const ROUTE: Option<&'static str> = Some("tag_protections");

    fn pattern(&self) -> &str {
        &self.name_pattern
    }

    fn key(&self) -> TagProtectionId {
        TagProtectionId::new(self.id)
    }
}

/// What a typed name is looked up as. The two are different questions, so they are different
/// variants rather than a flag: a glob must never be read as a branch name, or `--pattern
/// 'feat{a,b}'` would find (and edit) the rule for the one branch called `feat{a,b}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleLookup<'a> {
    /// What `branch unprotect` and `branch protection view` take, a branch name or a pattern: the
    /// rule whose pattern is exactly what was typed, else the rule for exactly that branch
    /// ([`RulePattern::exactly`]'s escaped form), so `unprotect 'feat{a,b}'` finds the rule
    /// `feat\{a,b\}` that `protect 'feat{a,b}'` made.
    LiteralBranch(&'a str),
    /// A pattern (`--pattern`, `branch protect BRANCH`'s escaped rule, every tag rule): only the
    /// rule with exactly this pattern.
    Pattern(&'a RulePattern),
}

impl RuleLookup<'_> {
    /// The patterns to try, in order.
    fn tries(self) -> Vec<String> {
        match self {
            Self::Pattern(p) => vec![p.as_str().to_owned()],
            Self::LiteralBranch(typed) => {
                let escaped = escape(typed);
                if escaped == typed { vec![escaped] } else { vec![typed.to_owned(), escaped] }
            }
        }
    }
}

impl fmt::Display for RuleLookup<'_> {
    /// As typed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LiteralBranch(typed) => f.write_str(typed),
            Self::Pattern(p) => f.write_str(p.as_str()),
        }
    }
}

/// The rule `lookup` means among `slug`'s `rules`, or `None`. Two rules with the same pattern are
/// refused, listing their keys, rather than guessed between.
pub fn find<'a, R: Rule>(
    rules: &'a [R],
    lookup: RuleLookup<'_>,
    slug: &RepoSlug,
) -> Result<Option<&'a R>> {
    for name in lookup.tries() {
        match resolve::pick(rules, &name, |r| r.pattern(), Matching::Exact) {
            Ok(rule) => return Ok(Some(rule)),
            Err(Miss::None { .. }) => {}
            Err(miss @ Miss::Ambiguous { .. }) => {
                return Err(match R::ROUTE {
                    Some(route) => miss.into_error(
                        R::NOUN,
                        &name,
                        slug,
                        &format!("repos/{slug}/{route}"),
                        |r: &R| r.key().to_string(),
                    ),
                    // Gitea keeps branch rule names unique, so this is a damaged database:
                    // nothing gea or the API can send picks one of them.
                    None => usage(format!(
                        "{slug} has several {} {} {}, and the routes address them by that \
                         pattern, so no command can tell them apart; ask the instance's \
                         administrator to remove the duplicates",
                        R::NOUN.many,
                        R::NOUN.called,
                        crate::output::table::defang_quoted(&name),
                    )),
                });
            }
        }
    }
    Ok(None)
}

/// [`find`], with no rule a usage error that names `slug` and lists every pattern it has.
pub fn require<'a, R: Rule>(
    rules: &'a [R],
    lookup: RuleLookup<'_>,
    slug: &RepoSlug,
) -> Result<&'a R> {
    find(rules, lookup, slug)?.ok_or_else(|| {
        Miss::<R>::None { known: rules.iter().map(Rule::pattern).collect() }.into_error(
            R::NOUN,
            &lookup.to_string(),
            slug,
            // A miss lists patterns, never a route.
            "",
            |r: &R| r.key().to_string(),
        )
    })
}

/// Refuse, before any write, an `ORG/TEAM` that cannot be on an allow-list of `slug`: one of an
/// organization other than the owner, any team at all when a user owns the repository, or a team
/// that does not exist. Users are left to the server. No request is made when no team is named.
pub async fn check_teams(api: &Api, slug: &RepoSlug, principals: &[&Principal]) -> Result<()> {
    check_teams_for(api, slug, principals, TeamUse::AllowList).await
}

/// What the teams [`check_teams_for`] checks are named for, in its refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamUse {
    /// A branch or tag protection's allow-list.
    AllowList,
    /// A review request on a pull request.
    Review,
}

/// [`check_teams`], for any use a team of the repository's owner can be put to.
pub async fn check_teams_for(
    api: &Api,
    slug: &RepoSlug,
    principals: &[&Principal],
    purpose: TeamUse,
) -> Result<()> {
    let role = match purpose {
        TeamUse::AllowList => format!("be on {slug}'s allow-lists"),
        TeamUse::Review => format!("review pull requests in {slug}"),
    };
    let teams: Vec<_> = principals
        .iter()
        .filter_map(|p| match p {
            Principal::Team(t) => Some(t),
            Principal::User(_) => None,
        })
        .collect();
    if teams.is_empty() {
        return Ok(());
    }
    if let Some(foreign) = teams.iter().find(|t| !resolve::same_name_ci(t.org(), &slug.owner)) {
        return Err(usage(format!(
            "{foreign} is a team of {}, and only a team of {} can {role}",
            foreign.org(),
            slug.owner
        )));
    }
    if let Err(e) = api.org().get(&slug.owner).await {
        // Say "a user owns it" only when that is known: a missing organization may also be
        // one this token cannot see.
        let owner_is_user = e.answered_not_found() && api.user().get(&slug.owner).await.is_ok();
        return Err(if owner_is_user {
            usage(format!(
                "{slug} belongs to the user {}, which has no teams; name users instead of \
                 ORG/TEAM",
                slug.owner
            ))
        } else {
            e.with_hint(format!(
                "could not read the organization {} to check its teams; name users instead of \
                 ORG/TEAM, or check that this token can read {}",
                slug.owner, slug.owner
            ))
        });
    }
    for t in teams {
        resolve::team(api, t.org(), t.team()).await?;
    }
    Ok(())
}

/// An allow-list edit (`--add-pusher`/`--remove-pusher`, `--add-allowed`/`--remove-allowed`)
/// with `@me` resolved: the logins and team names to add and to remove.
///
/// Gitea keeps an allow-list as two lists, logins and team names (without the organization,
/// which [`check_teams`] has already held to the repository's owner).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AllowListEdit {
    add_users: Vec<String>,
    remove_users: Vec<String>,
    add_teams: Vec<String>,
    remove_teams: Vec<String>,
}

impl AllowListEdit {
    /// `edit` with `@me` resolved, in one `GET /user` however many say it (none when nobody
    /// does). Call [`SetEdit::validate`] on `edit` first.
    ///
    /// `@me` and a login can name one user, so the resolved lists are checked again: the same
    /// user or team added and removed is the cancel-out usage error `flag` names (`pusher`).
    pub async fn resolve(api: &Api, edit: SetEdit<'_, Principal>, flag: &str) -> Result<Self> {
        let side = async |list: &[Principal]| -> Result<(Vec<String>, Vec<String>)> {
            let (users, teams) = Principal::split(list);
            let users: Vec<UserArg> = users.into_iter().cloned().collect();
            let teams = teams.iter().map(|t| t.team().to_owned()).collect();
            Ok((resolve_users(api, &users).await?, teams))
        };
        let (add_users, add_teams) = side(edit.add).await?;
        let (remove_users, remove_teams) = side(edit.remove).await?;
        SetEdit::new(&add_users, &remove_users).validate(flag, Compare::IgnoreCase)?;
        SetEdit::new(&add_teams, &remove_teams).validate(flag, Compare::IgnoreCase)?;
        Ok(Self { add_users, remove_users, add_teams, remove_teams })
    }

    /// The `(logins, teams)` an allow-list holds after this edit, from what it holds now (empty
    /// for a new rule). Logins and team names compare ignoring case, as Gitea's do.
    pub fn apply(&self, users: &[String], teams: &[String]) -> (Vec<String>, Vec<String>) {
        (
            SetEdit::new(&self.add_users, &self.remove_users)
                .apply(users.to_vec(), Compare::IgnoreCase),
            SetEdit::new(&self.add_teams, &self.remove_teams)
                .apply(teams.to_vec(), Compare::IgnoreCase),
        )
    }

    /// The values `--remove-X` names that the allow-list `(users, teams)` does not hold: a
    /// removal that would change nothing, which the caller refuses rather than reporting
    /// success for.
    pub fn absent_removals(&self, users: &[String], teams: &[String]) -> Vec<String> {
        let absent = |wanted: &[String], held: &[String]| -> Vec<String> {
            wanted
                .iter()
                .filter(|w| !held.iter().any(|h| resolve::same_name_ci(h, w)))
                .cloned()
                .collect()
        };
        let mut out = absent(&self.remove_users, users);
        out.extend(absent(&self.remove_teams, teams).into_iter().map(|t| format!("team {t}")));
        out
    }

    /// Whether the edit removes anything.
    pub fn removes(&self) -> bool {
        !(self.remove_users.is_empty() && self.remove_teams.is_empty())
    }

    /// The users and teams (`team NAME`) this edit added that the allow-list `(users, teams)`
    /// the server answered with does not hold.
    pub fn dropped(&self, users: &[String], teams: &[String]) -> Vec<String> {
        let kept =
            |held: &[String], name: &str| held.iter().any(|h| resolve::same_name_ci(h, name));
        self.add_users
            .iter()
            .filter(|u| !kept(users, u))
            .cloned()
            .chain(self.add_teams.iter().filter(|t| !kept(teams, t)).map(|t| format!("team {t}")))
            .collect()
    }

    /// Warn (on stderr, always) about each of [`AllowListEdit::dropped`]: Gitea drops a user who
    /// cannot read the repository, and a team without access, without an error. `rule` names the
    /// rule in the warning, defanged with the rest.
    pub fn warn_dropped(&self, users: &[String], teams: &[String], rule: &str) {
        for name in self.dropped(users, teams) {
            crate::cmd::support::warn(&crate::output::table::defang_line(&format!(
                "warning: Gitea did not keep {name} on the allow-list of {rule}; a user must be \
                 able to read the repository, and a team must have access to it"
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing;

    fn branch_rule(rule_name: &str) -> BranchProtection {
        BranchProtection { rule_name: rule_name.to_owned(), ..BranchProtection::default() }
    }

    /// The repository the rules are looked up in.
    fn slug() -> RepoSlug {
        RepoSlug::new("o", "r")
    }

    fn tag_rule(id: i64, pattern: &str) -> TagProtection {
        TagProtection { id, name_pattern: pattern.to_owned(), ..TagProtection::default() }
    }

    fn name(s: &str) -> RefName {
        s.parse().expect("a valid name")
    }

    #[test]
    fn exactly_escapes_glob_metacharacters() {
        assert_eq!(RulePattern::exactly(&name("feat{a,b}")).as_str(), r"feat\{a,b\}");
        assert_eq!(escape("feat[1]"), r"feat\[1\]");
        assert_eq!(escape("a*b?"), r"a\*b\?");
        assert_eq!(RulePattern::exactly(&name("main")).as_str(), "main");
        assert!(RulePattern::glob("  ").is_err());
        assert_eq!(
            RulePattern::glob("release/*").map(|p| p.to_string()).ok().as_deref(),
            Some("release/*")
        );
    }

    #[test]
    fn find_prefers_the_exact_pattern_then_the_escaped_form() {
        let rules = [branch_rule("feat{a,b}"), branch_rule(r"feat\{a,b\}")];
        // Typed as stored, the glob rule is the one meant.
        let lit = RuleLookup::LiteralBranch;
        assert_eq!(
            find(&rules, lit("feat{a,b}"), &slug()).unwrap().map(Rule::pattern),
            Some("feat{a,b}")
        );
        let only_escaped = [branch_rule(r"feat\{a,b\}")];
        assert_eq!(
            find(&only_escaped, lit("feat{a,b}"), &slug()).unwrap().map(Rule::pattern),
            Some(r"feat\{a,b\}")
        );
        assert!(find(&only_escaped, lit("main"), &slug()).unwrap().is_none());
    }

    /// Bug this prevents: `--pattern 'feat{a,b}'` (a glob for `feata` and `featb`) finding the
    /// rule for the one branch called `feat{a,b}` and editing that instead of making its own.
    #[test]
    fn a_pattern_matches_only_exactly() {
        let only_escaped = [branch_rule(r"feat\{a,b\}")];
        let glob = RulePattern::glob("feat{a,b}").expect("a glob");
        assert!(find(&only_escaped, RuleLookup::Pattern(&glob), &slug()).unwrap().is_none());
        let exact = RulePattern::exactly(&name("feat{a,b}"));
        assert!(find(&only_escaped, RuleLookup::Pattern(&exact), &slug()).unwrap().is_some());
    }

    #[test]
    fn find_reports_ambiguity_with_every_key() {
        let rules = [tag_rule(3, "v*"), tag_rule(9, "v*")];
        let v = RulePattern::glob("v*").expect("a glob");
        let err =
            find(&rules, RuleLookup::Pattern(&v), &slug()).expect_err("two rules for one pattern");
        assert_eq!(err.exit_code(), 2);
        let text = err.to_string();
        assert!(text.contains('3') && text.contains('9'), "{text}");
        assert!(text.contains("repos/o/r/tag_protections/3"), "{text}");
    }

    /// Bug this prevents: two branch rules for one pattern answered with `gea api -X PATCH
    /// repos/o/r/branch_protections/<pattern> -f rule_name=…`, which reaches both (or neither)
    /// and renames nothing: a branch rule's key is its pattern.
    #[test]
    fn duplicate_branch_rules_are_refused_without_an_api_remedy() {
        let rules = [branch_rule("release/*"), branch_rule("release/*")];
        let p = RulePattern::glob("release/*").expect("a glob");
        let err = find(&rules, RuleLookup::Pattern(&p), &slug()).expect_err("ambiguous");
        assert_eq!(err.exit_code(), 2);
        let text = err.to_string();
        assert!(text.contains("no command can tell them apart"), "{text}");
        assert!(!text.contains("gea api"), "{text}");
    }

    #[test]
    fn require_misses_list_the_patterns_there_are() {
        let rules = [tag_rule(3, "v*"), tag_rule(4, "release-*")];
        let x = RulePattern::glob("x*").expect("a glob");
        let err = require(&rules, RuleLookup::Pattern(&x), &RepoSlug::new("o", "r"))
            .expect_err("no such rule");
        assert_eq!(err.exit_code(), 2);
        insta::assert_snapshot!(err.to_string(), @r#"o/r has no tag protection rule for "x*"; it has: release-*, v*"#);
    }

    fn principals(list: &[&str]) -> Vec<Principal> {
        list.iter().map(|s| s.parse().expect(s)).collect()
    }

    #[tokio::test]
    async fn check_teams_refuses_another_orgs_team_and_a_user_owned_repo_before_any_write() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/orgs/alice",
            Canned::json(
                404,
                r#"{"message":"org does not exist","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/users/alice",
            Canned::json(200, r#"{"id":2,"login":"alice"}"#),
        ));
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("alice", "r");

        // No team named: nothing to ask.
        let users = principals(&["bob", "@me"]);
        check_teams(&api, &slug, &users.iter().collect::<Vec<_>>()).await.unwrap();
        assert_eq!(fake.call_count(), 0);

        let other = principals(&["acme/release"]);
        let err = check_teams(&api, &slug, &other.iter().collect::<Vec<_>>()).await.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("acme"), "{err}");
        assert_eq!(fake.call_count(), 0, "another org's team is refused without asking");

        let own = principals(&["alice/release"]);
        let err = check_teams(&api, &slug, &own.iter().collect::<Vec<_>>()).await.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("belongs to the user alice"), "{err}");
        assert!(fake.calls().iter().all(|c| c.method == "GET"), "{:?}", fake.calls());
    }

    /// An organization that cannot be read is not called a user: the server's error stays, with
    /// a hint, unless the owner is known to be a user.
    #[tokio::test]
    async fn check_teams_does_not_call_an_unreadable_org_a_user() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/orgs/acme",
            Canned::json(
                404,
                r#"{"message":"org does not exist","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/users/acme",
            Canned::json(
                404,
                r#"{"message":"user does not exist","url":"https://git.example.org/api/swagger"}"#,
            ),
        ));
        let api = testing::api(fake);
        let teams = principals(&["acme/release"]);
        let err = check_teams(&api, &RepoSlug::new("acme", "r"), &teams.iter().collect::<Vec<_>>())
            .await
            .unwrap_err();
        let text = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(!text.contains("belongs to the user"), "{text}");
        assert!(text.contains("could not read the organization acme"), "{text}");
    }

    fn edit_of(add: &[&str], remove: &[&str]) -> AllowListEdit {
        let owned = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        AllowListEdit {
            add_users: owned(add),
            remove_users: owned(remove),
            add_teams: vec!["ops".to_owned()],
            remove_teams: vec![],
        }
    }

    /// What the server dropped from an allow-list is named, users and teams alike.
    #[test]
    fn dropped_names_each_addition_the_server_did_not_keep() {
        let edit = edit_of(&["alice", "bob"], &[]);
        assert_eq!(edit.dropped(&["ALICE".to_owned()], &[]), ["bob", "team ops"]);
        assert!(
            edit.dropped(&["alice".to_owned(), "bob".to_owned()], &["ops".to_owned()]).is_empty()
        );
    }

    /// `@me` and the login it resolves to cancel out like any other pair.
    #[tokio::test]
    async fn me_and_my_login_cancel_out_after_resolving() {
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/user",
            Canned::json(200, r#"{"id":1,"login":"tester"}"#),
        ));
        let add = principals(&["@me"]);
        let remove = principals(&["Tester"]);
        let err =
            AllowListEdit::resolve(&testing::api(fake), SetEdit::new(&add, &remove), "pusher")
                .await
                .unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("cancel out"), "{err}");
    }

    /// A pattern in a "no such rule" refusal is the server's text, defanged.
    #[test]
    fn a_miss_lists_the_patterns_defanged() {
        let rules = [tag_rule(3, "v\u{1b}]0;x\u{7}*")];
        let x = RulePattern::glob("x*").expect("a glob");
        let err = require(&rules, RuleLookup::Pattern(&x), &RepoSlug::new("o", "r")).unwrap_err();
        let text = err.to_string();
        assert!(!text.contains('\u{1b}') && text.contains("v^[]0;x^G*"), "{text:?}");
    }
}
