//! Turning a name somebody typed into the thing it names.
//!
//! A porcelain flag takes a label's name, a milestone's title, a team's name or a job's name,
//! because those are what a human has; the API wants an id. Every such lookup goes through
//! [`pick`], which applies the caller's [`Matching`] rule and refuses to guess: when there is
//! not exactly one hit it returns a [`Miss`], and the caller turns that into its error.
//!
//! The lookups themselves live here too, one per kind of thing, so that `gea issue`, `gea pr`
//! and `gea label` cannot drift apart on what `-l bug` means.

use std::fmt;

use futures::StreamExt;
use futures::TryStreamExt;
use gitea_client::Api;
use gitea_core::context::GitCtx;
use gitea_core::error::{Error, ErrorKind, Resource, Result};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::{LabelId, MilestoneId};
use gitea_model::{Label, Milestone, Team};

use super::usage;
use crate::args::StateFilter;

/// How a typed name is matched against what exists. Each caller states its rule; nothing is
/// guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matching {
    /// Byte-for-byte: `Roadmap` and `roadmap` are different project boards, and different
    /// columns of one.
    Exact,
    /// Ignoring case, for display names people retype (`Bug` for `bug`). When several items
    /// match, the one that matches exactly as typed wins; with no such single item the name is
    /// ambiguous.
    IgnoreCase,
    /// [`Matching::IgnoreCase`] first; when that finds nothing, the items whose name contains
    /// the typed text, ignoring case. A job called `build` is reached by `build` even though
    /// `build (linux)` also contains it, and `linux` reaches `build (linux)` alone.
    IgnoreCaseThenUniqueSubstring,
}

/// Why [`pick`] found no single item.
#[derive(Debug)]
pub enum Miss<'a, T> {
    /// Nothing matched. `known` is every item's name, in the order the items came.
    None {
        /// The names there are, for the "it has: …" half of the message.
        known: Vec<&'a str>,
    },
    /// Several matched, and nothing tells them apart.
    Ambiguous {
        /// The items that matched, in the order they came.
        hits: Vec<&'a T>,
    },
}

/// The item of `items` whose name (`key`) is `name` under `rule`.
pub fn pick<'a, T>(
    items: &'a [T],
    name: &str,
    key: impl Fn(&T) -> &str,
    rule: Matching,
) -> std::result::Result<&'a T, Miss<'a, T>> {
    let hits: Vec<&T> = match rule {
        Matching::Exact => items.iter().filter(|item| key(item) == name).collect(),
        Matching::IgnoreCase => ignoring_case(items, name, &key),
        Matching::IgnoreCaseThenUniqueSubstring => {
            let whole = ignoring_case(items, name, &key);
            if whole.is_empty() {
                let want = name.to_lowercase();
                items.iter().filter(|item| key(item).to_lowercase().contains(&want)).collect()
            } else {
                whole
            }
        }
    };
    match hits.as_slice() {
        [one] => Ok(one),
        [] => Err(Miss::None { known: items.iter().map(key).collect() }),
        _ => Err(Miss::Ambiguous { hits }),
    }
}

/// The items whose name is `name` ignoring case, narrowed to the one typed exactly when that
/// tells several apart.
fn ignoring_case<'a, T>(items: &'a [T], name: &str, key: &impl Fn(&T) -> &str) -> Vec<&'a T> {
    let want = name.to_lowercase();
    let hits: Vec<&T> = items.iter().filter(|item| key(item).to_lowercase() == want).collect();
    if hits.len() > 1 {
        let exact: Vec<&T> = hits.iter().copied().filter(|item| key(item) == name).collect();
        if exact.len() == 1 {
            return exact;
        }
    }
    hits
}

/// What a lookup was for, in the words its refusals use.
#[derive(Debug, Clone, Copy)]
pub struct Noun {
    /// One of them: `label`.
    pub one: &'static str,
    /// Several: `labels`.
    pub many: &'static str,
    /// How one is called: `named`, `titled`.
    pub called: &'static str,
    /// What it is called by, plural: `names`, `titles`.
    pub keys: &'static str,
}

/// A repository's or organization's label, called by its name.
pub const LABEL: Noun = Noun { one: "label", many: "labels", called: "named", keys: "names" };

/// A repository's milestone, called by its title.
pub const MILESTONE: Noun =
    Noun { one: "milestone", many: "milestones", called: "titled", keys: "titles" };

impl<T> Miss<'_, T> {
    /// The convention's refusal (`docs/porcelain-conventions.md`): a `Usage` error naming
    /// `place` and, when nothing matched, every name there is, sorted.
    ///
    /// `Usage` rather than `ResourceNotFound` because nothing was sent: this is a name the user
    /// typed that does not exist, discovered locally, and the list of what does exist is the
    /// useful part. `id_of` names each of several hits, so the user can tell them apart.
    pub fn into_error(
        self,
        noun: Noun,
        name: &str,
        place: &dyn fmt::Display,
        id_of: impl Fn(&T) -> String,
    ) -> Error {
        match self {
            Miss::None { mut known } => {
                known.sort_unstable();
                usage(format!(
                    "{place} has no {} {} {name:?}; it has: {}",
                    noun.one,
                    noun.called,
                    if known.is_empty() { "none".to_owned() } else { known.join(", ") }
                ))
            }
            Miss::Ambiguous { hits } => usage(format!(
                "{place} has {} {} {} {name:?} (ids {}); Gitea does not require {} to be \
                 unique, so rename or delete one — gea will not guess which you meant",
                hits.len(),
                noun.many,
                noun.called,
                hits.iter().map(|hit| id_of(hit)).collect::<Vec<_>>().join(", "),
                noun.keys,
            )),
        }
    }
}

// ----------------------------------------------------------------------------------- labels

/// Whether a label lives on a repository or on an organization.
///
/// Gitea has both, and they are different objects with different ids on different routes —
/// a fact `gh` has no equivalent for, and the reason `--org` exists on every `label`
/// subcommand.
#[derive(Debug, Clone)]
pub enum LabelScope {
    /// A repository's own labels.
    Repo(RepoSlug),
    /// An organization's labels, which its repositories share.
    Org(String),
}

impl fmt::Display for LabelScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repo(slug) => write!(f, "{slug}"),
            Self::Org(org) => write!(f, "organization {org}"),
        }
    }
}

/// Every label in a scope, following pagination to the end.
pub async fn labels(api: &Api, scope: &LabelScope) -> Result<Vec<Label>> {
    match scope {
        LabelScope::Repo(slug) => {
            let q = gitea_client::query::IssueListLabelsQuery::default();
            api.issue().list_labels(&slug.owner, &slug.name, &q).try_collect().await
        }
        LabelScope::Org(org) => {
            let q = gitea_client::query::OrgListLabelsQuery::default();
            api.org().list_labels(org, &q).try_collect().await
        }
    }
}

/// The label of `scope` called `name`, ignoring case: label names are display strings, and
/// `Bug` vs `bug` is not a distinction worth a refusal.
pub async fn label(api: &Api, scope: &LabelScope, name: &str) -> Result<Label> {
    let all = labels(api, scope).await?;
    pick(&all, name, label_name, Matching::IgnoreCase)
        .cloned()
        .map_err(|miss| miss.into_error(LABEL, name, scope, |l| l.id.to_string()))
}

/// Resolve label **names** to the ids `CreateIssueOption.labels` and
/// `CreatePullRequestOption.labels` want.
///
/// The create endpoint takes ids only, so a porcelain `-l bug` has to look them up; without
/// this, `gea issue create -l bug` would be `gea issue create -l 4`, which nobody can type
/// from memory. The repository's labels are searched first, then the owning organization's,
/// because that is the order Gitea's own UI offers them in; a repository label shadows an
/// organization label of the same name.
///
/// `gea pr` uses this too: Gitea models a pull request *as* an issue — same index space, same
/// labels, same `/issues/{index}` route. A copy that searched only the repository's own labels
/// once made `gea pr create -l <an org label>` fail for a label the server would have accepted.
pub async fn label_ids(api: &Api, slug: &RepoSlug, names: &[String]) -> Result<Vec<LabelId>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let repo = labels(api, &LabelScope::Repo(slug.clone())).await?;
    let in_repo = |name: &str| pick(&repo, name, label_name, Matching::IgnoreCase);
    // Only pay for the organization's labels if a name is still unaccounted for: on a
    // user-owned repository the `/orgs/{owner}` call is a guaranteed 404, so a failure here
    // means "no organization labels", not an error.
    let org = if names.iter().any(|n| matches!(in_repo(n), Err(Miss::None { .. }))) {
        labels(api, &LabelScope::Org(slug.owner.clone())).await.unwrap_or_default()
    } else {
        Vec::new()
    };

    names
        .iter()
        .map(|name| {
            let hit = match in_repo(name) {
                Err(Miss::None { .. }) => {
                    pick(&org, name, label_name, Matching::IgnoreCase).map_err(|miss| match miss {
                        // Name both scopes' labels: either would have done.
                        Miss::None { .. } => {
                            Miss::None { known: repo.iter().chain(&org).map(label_name).collect() }
                        }
                        ambiguous @ Miss::Ambiguous { .. } => ambiguous,
                    })
                }
                found => found,
            };
            hit.map(|l| l.id)
                .map_err(|miss| miss.into_error(LABEL, name, slug, |l| l.id.to_string()))
        })
        .collect()
}

fn label_name(label: &Label) -> &str {
    &label.name
}

// ------------------------------------------------------------------------------- milestones

/// Whether a `-m/--milestone` that is a number is taken as the milestone's id.
///
/// Only `gea pr` does, as it always has: somebody who already has the id should not be forced
/// to look up a title for it. Everywhere else a milestone is named by title, so that `-m 2024`
/// means the milestone titled `2024`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdFallback {
    /// A number is the id, unchecked; anything else is a title.
    Accept,
    /// Always a title.
    Refuse,
}

/// Every milestone of `slug`, open and closed: closing a milestone must not stop
/// `gea issue list -m 1.0` from working.
async fn milestones(api: &Api, slug: &RepoSlug) -> Result<Vec<Milestone>> {
    let q = gitea_client::query::IssueGetMilestonesListQuery::default()
        .with_state(StateFilter::All.as_query());
    api.issue().get_milestones_list(&slug.owner, &slug.name, &q).try_collect().await
}

/// The milestone of `slug` titled `title`, ignoring case.
///
/// **Two milestones may share a title.** Gitea does not enforce uniqueness — creating `1.0`
/// twice succeeds and yields two ids — so an ambiguous title is refused rather than resolved to
/// whichever one the server listed first. Silently picking one is the same class of bug as
/// confusing an `IssueIndex` with an `IssueId`: it succeeds, and it operates on the wrong
/// object.
pub async fn milestone(api: &Api, slug: &RepoSlug, title: &str) -> Result<Milestone> {
    let all = milestones(api, slug).await?;
    pick(&all, title, milestone_title, Matching::IgnoreCase)
        .cloned()
        .map_err(|miss| miss.into_error(MILESTONE, title, slug, |m| m.id.to_string()))
}

/// The id a `-m/--milestone` names: [`milestone`]'s, or under [`IdFallback::Accept`] the
/// number itself. An ambiguous title is refused either way.
pub async fn milestone_id(
    api: &Api,
    slug: &RepoSlug,
    title: &str,
    ids: IdFallback,
) -> Result<MilestoneId> {
    match ids {
        IdFallback::Refuse => Ok(milestone(api, slug, title).await?.id),
        IdFallback::Accept => {
            if let Ok(id) = title.parse::<i64>() {
                return Ok(MilestoneId::new(id));
            }
            let all = milestones(api, slug).await?;
            pick(&all, title, milestone_title, Matching::IgnoreCase).map(|m| m.id).map_err(|miss| {
                match miss {
                    Miss::None { known } => usage(format!(
                        "{slug} has no milestone called {title:?}.\nit has: {}",
                        if known.is_empty() { "none at all".to_owned() } else { known.join(", ") }
                    )),
                    // Naming the ids is the way out here: `-m <id>` picks one.
                    Miss::Ambiguous { hits } => usage(format!(
                        "{slug} has {} milestones titled {title:?} (ids {}); Gitea does not \
                         require titles to be unique, so pass one of the ids with -m <id>, or \
                         rename or delete one — gea will not guess which you meant",
                        hits.len(),
                        hits.iter().map(|m| m.id.to_string()).collect::<Vec<_>>().join(", ")
                    )),
                }
            })
        }
    }
}

fn milestone_title(milestone: &Milestone) -> &str {
    &milestone.title
}

// ------------------------------------------------------------------------------------ teams

/// How many teams to walk when resolving a name. An organization with more than this many teams
/// exists, but a name that is not in the first thousand is better reported as "not found" than
/// paged for forever.
const TEAM_SCAN: usize = 1000;

/// An organization's teams, the first [`TEAM_SCAN`] of them.
pub async fn teams(api: &Api, org: &str) -> Result<Vec<Team>> {
    let q = gitea_client::query::OrgListTeamsQuery::default();
    api.org().list_teams(org, &q).take(TEAM_SCAN).try_collect().await
}

/// The team of `org` called `name`, ignoring case: Gitea's own team names are display-cased
/// (`Owners`) while people type `owners`. Of two teams differing only in case, the one typed
/// exactly wins.
///
/// Every team write route takes a numeric id, which is why this exists.
pub async fn team(api: &Api, org: &str, name: &str) -> Result<Team> {
    let all = teams(api, org).await?;
    pick(&all, name, |t| t.name.as_str(), Matching::IgnoreCase).cloned().map_err(
        |miss| match miss {
            // `ResourceNotFound` rather than a `Usage` string: it exits 5, and its renderer already
            // knows to suggest `gea team list`.
            Miss::None { .. } => Error::new(ErrorKind::ResourceNotFound {
                kind: Resource::Team,
                // The organization goes in the identifier: `slug` is a repository, and filling it
                // with an organization's name printed `repository: acme  (found)`.
                id: format!("{name} in {org}"),
                slug: None,
                // Discovered locally: there was no server reply to quote.
                server_message: None,
            }),
            Miss::Ambiguous { hits } => usage(format!(
                "organization {org} has {} teams named {name:?} ({}); type the name with its exact \
             case — gea will not guess which you meant",
                hits.len(),
                hits.iter()
                    .map(|t| format!("{} (id {})", t.name, t.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        },
    )
}

// --------------------------------------------------------------------------------- branches

/// The repository's default branch, as the server has it. One request.
pub async fn default_branch(api: &Api, slug: &RepoSlug) -> Result<String> {
    Ok(api.repo().get(&slug.owner, &slug.name).await?.default_branch)
}

/// The branch checked out in `git`.
///
/// There is none on a detached HEAD, or outside a git checkout, and then the error says what to
/// pass instead: `instead` completes "pass …" (`-H/--head`, `-b <branch>`).
pub fn current_branch(git: &dyn GitCtx, instead: &str) -> Result<String> {
    git.current_branch()?.ok_or_else(|| {
        usage(format!(
            "no branch is checked out (HEAD is detached, or this is not a git checkout); pass \
             {instead}"
        ))
    })
}

/// The branch checked out in `git`, else the repository's default branch.
///
/// The request is made only when there is no checked-out branch, so a command run inside a
/// checkout stays offline. Failing to ask git is the same as having no branch: the default is
/// still a good answer.
pub async fn current_or_default_branch(
    git: &dyn GitCtx,
    api: &Api,
    slug: &RepoSlug,
) -> Result<String> {
    if let Ok(Some(branch)) = git.current_branch() {
        return Ok(branch);
    }
    default_branch(api, slug).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names<'a>(items: &[&'a str]) -> Vec<&'a str> {
        items.to_vec()
    }

    fn picked<'a>(items: &'a [&'a str], name: &str, rule: Matching) -> Result<&'a str, String> {
        pick(items, name, |s| s, rule).map(|s| *s).map_err(|miss| match miss {
            Miss::None { known } => format!("none of {known:?}"),
            Miss::Ambiguous { hits } => format!("ambiguous: {hits:?}"),
        })
    }

    #[test]
    fn exact_matches_byte_for_byte_and_refuses_a_case_variant() {
        let items = names(&["Backlog", "Done", "done"]);
        assert_eq!(picked(&items, "Backlog", Matching::Exact), Ok("Backlog"));
        assert_eq!(picked(&items, "done", Matching::Exact), Ok("done"));
        assert_eq!(
            picked(&items, "backlog", Matching::Exact),
            Err(r#"none of ["Backlog", "Done", "done"]"#.to_owned())
        );
    }

    #[test]
    fn exact_refuses_two_items_with_the_same_name() {
        let items = names(&["1.0", "1.0", "2.0"]);
        assert_eq!(
            picked(&items, "1.0", Matching::Exact),
            Err(r#"ambiguous: ["1.0", "1.0"]"#.to_owned())
        );
    }

    #[test]
    fn ignore_case_finds_a_case_variant() {
        let items = names(&["Bug", "feature"]);
        assert_eq!(picked(&items, "bug", Matching::IgnoreCase), Ok("Bug"));
        assert_eq!(picked(&items, "FEATURE", Matching::IgnoreCase), Ok("feature"));
        assert_eq!(
            picked(&items, "bugs", Matching::IgnoreCase),
            Err(r#"none of ["Bug", "feature"]"#.to_owned())
        );
    }

    /// Two items differing only in case still resolve when one is exactly what was typed.
    #[test]
    fn ignore_case_prefers_the_single_exact_hit_among_case_variants() {
        let items = names(&["Owners", "owners"]);
        assert_eq!(picked(&items, "owners", Matching::IgnoreCase), Ok("owners"));
        assert_eq!(picked(&items, "Owners", Matching::IgnoreCase), Ok("Owners"));
        assert_eq!(
            picked(&items, "OWNERS", Matching::IgnoreCase),
            Err(r#"ambiguous: ["Owners", "owners"]"#.to_owned())
        );
    }

    #[test]
    fn ignore_case_refuses_two_items_with_the_same_name() {
        let items = names(&["1.0", "1.0"]);
        assert_eq!(
            picked(&items, "1.0", Matching::IgnoreCase),
            Err(r#"ambiguous: ["1.0", "1.0"]"#.to_owned())
        );
    }

    #[test]
    fn ignore_case_does_not_match_a_substring() {
        let items = names(&["build (linux)"]);
        assert!(picked(&items, "linux", Matching::IgnoreCase).is_err());
    }

    #[test]
    fn substring_is_tried_only_when_no_name_matches_whole() {
        let rule = Matching::IgnoreCaseThenUniqueSubstring;
        let items = names(&["build", "build (linux)", "build (macos)", "Fast Checks"]);
        assert_eq!(picked(&items, "BUILD", rule), Ok("build"));
        assert_eq!(picked(&items, "fast checks", rule), Ok("Fast Checks"));
        assert_eq!(picked(&items, "MacOS", rule), Ok("build (macos)"));
        assert_eq!(
            picked(&items, "build (", rule),
            Err(r#"ambiguous: ["build (linux)", "build (macos)"]"#.to_owned())
        );
        assert_eq!(
            picked(&items, "deploy", rule),
            Err(r#"none of ["build", "build (linux)", "build (macos)", "Fast Checks"]"#.to_owned())
        );
    }

    #[test]
    fn nothing_to_pick_from_is_a_miss_listing_nothing() {
        let items: Vec<&str> = Vec::new();
        for rule in [Matching::Exact, Matching::IgnoreCase, Matching::IgnoreCaseThenUniqueSubstring]
        {
            assert_eq!(picked(&items, "x", rule), Err("none of []".to_owned()));
        }
    }

    // ------------------------------------------------------------------------------- labels

    fn label_routes() -> std::sync::Arc<gitea_core::http::FakeTransport> {
        use crate::cmd::support::testing;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/labels", |c| {
            testing::paged(
                c,
                r#"[{"id":1,"name":"bug"},{"id":2,"name":"dup"},{"id":3,"name":"dup"}]"#,
            )
        });
        let fake = testing::on_fn(fake, "GET", "/api/v1/orgs/o/labels", |c| {
            testing::paged(c, r#"[{"id":10,"name":"Bug"},{"id":11,"name":"org-only"}]"#)
        });
        std::sync::Arc::new(fake)
    }

    /// A repository label shadows an organization label of the same name, and the organization's
    /// labels are fetched only for a name the repository lacks.
    #[tokio::test]
    async fn label_ids_search_the_repository_then_its_organization() {
        use crate::cmd::support::testing;
        let fake = label_routes();
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("o", "r");

        let ids = label_ids(&api, &slug, &["BUG".to_owned()]).await.unwrap();
        assert_eq!(ids, [LabelId::new(1)]);
        assert!(testing::calls(&fake, "GET", "/api/v1/orgs/o/labels").is_empty());

        let ids = label_ids(&api, &slug, &["bug".to_owned(), "org-only".to_owned()]).await.unwrap();
        assert_eq!(ids, [LabelId::new(1), LabelId::new(11)]);
    }

    /// Bug this prevents: `-l dup` attaching whichever of two labels called `dup` the server
    /// listed first.
    #[tokio::test]
    async fn label_ids_refuse_a_name_two_labels_share_and_list_every_name_on_a_miss() {
        use crate::cmd::support::testing;
        let api = testing::api(label_routes());
        let slug = RepoSlug::new("o", "r");

        let err = label_ids(&api, &slug, &["dup".to_owned()]).await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains(r#"o/r has 2 labels named "dup" (ids 2, 3)"#), "{err}");

        let err = label_ids(&api, &slug, &["nope".to_owned()]).await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(
            err.to_string()
                .contains(r#"o/r has no label named "nope"; it has: Bug, bug, dup, dup, org-only"#),
            "{err}"
        );
    }

    // --------------------------------------------------------------------------- milestones

    fn two_milestones_titled_one_point_oh() -> gitea_client::Api {
        use crate::cmd::support::testing;
        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/milestones", |c| {
                testing::paged(
                    c,
                    r#"[{"id":7,"title":"1.0"},{"id":8,"title":"1.0"},{"id":9,"title":"2.0"}]"#,
                )
            });
        testing::api(std::sync::Arc::new(fake))
    }

    /// Bug this prevents: `pr create/edit -m 1.0` attaching whichever of two milestones called
    /// `1.0` the server listed first. Gitea does not require titles to be unique, so a guess
    /// attaches the wrong milestone and reports success.
    #[tokio::test]
    async fn two_milestones_with_one_title_are_refused_rather_than_guessed() {
        let api = two_milestones_titled_one_point_oh();
        let slug = RepoSlug::new("o", "r");
        for ids in [IdFallback::Accept, IdFallback::Refuse] {
            let err = milestone_id(&api, &slug, "1.0", ids).await.unwrap_err();
            assert_eq!(err.exit_code(), 2, "{err}");
            assert!(err.to_string().contains("ids 7, 8"), "{err}");
        }
        let err = milestone(&api, &slug, "1.0").await.unwrap_err();
        assert!(
            err.to_string().contains(r#"o/r has 2 milestones titled "1.0" (ids 7, 8)"#),
            "{err}"
        );

        // `gea pr` takes a number as the id itself, which is the way out of the ambiguity.
        assert_eq!(
            milestone_id(&api, &slug, "8", IdFallback::Accept).await.unwrap(),
            MilestoneId::new(8)
        );
        assert!(milestone_id(&api, &slug, "8", IdFallback::Refuse).await.is_err());
        assert_eq!(milestone(&api, &slug, "2.0").await.unwrap().id, MilestoneId::new(9));
    }

    /// Each caller keeps its own wording for a title nothing has.
    #[tokio::test]
    async fn a_missing_title_lists_the_titles_there_are() {
        let api = two_milestones_titled_one_point_oh();
        let slug = RepoSlug::new("o", "r");
        let err = milestone(&api, &slug, "3.0").await.unwrap_err();
        assert_eq!(err.to_string(), r#"o/r has no milestone titled "3.0"; it has: 1.0, 1.0, 2.0"#);
        let err = milestone_id(&api, &slug, "3.0", IdFallback::Accept).await.unwrap_err();
        assert_eq!(err.to_string(), "o/r has no milestone called \"3.0\".\nit has: 1.0, 1.0, 2.0");
    }

    // -------------------------------------------------------------------------------- teams

    /// Two teams differing only in case resolve when one is typed exactly, and are refused
    /// with both listed when neither is.
    #[tokio::test]
    async fn a_team_typed_in_neither_case_of_two_is_refused() {
        use crate::cmd::support::testing;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/orgs/acme/teams", |c| {
            testing::paged(c, r#"[{"id":1,"name":"Owners"},{"id":2,"name":"owners"}]"#)
        });
        let api = testing::api(std::sync::Arc::new(fake));
        assert_eq!(team(&api, "acme", "owners").await.unwrap().id.get(), 2);
        assert_eq!(team(&api, "acme", "Owners").await.unwrap().id.get(), 1);
        let err = team(&api, "acme", "OWNERS").await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("Owners (id 1), owners (id 2)"), "{err}");
    }

    // ----------------------------------------------------------------------------- branches

    /// One message for a detached HEAD, naming what to pass instead.
    #[test]
    fn a_detached_head_names_what_to_pass_instead() {
        use gitea_core::context::git::FakeGit;
        assert_eq!(
            current_branch(&FakeGit::repo().with_branch("feature"), "-b <b>").unwrap(),
            "feature"
        );
        let err = current_branch(&FakeGit::repo(), "-H/--head").unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert_eq!(
            err.to_string(),
            "no branch is checked out (HEAD is detached, or this is not a git checkout); pass \
             -H/--head"
        );
    }

    /// The default branch costs a request, so it is asked for only without a checked-out one.
    #[tokio::test]
    async fn the_default_branch_is_asked_for_only_without_a_current_one() {
        use crate::cmd::support::testing;
        use gitea_core::context::git::FakeGit;
        use gitea_core::http::transport::Canned;
        let fake = std::sync::Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r",
            Canned::json(200, r#"{"default_branch":"main"}"#),
        ));
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("o", "r");
        let here = FakeGit::repo().with_branch("feature");
        assert_eq!(current_or_default_branch(&here, &api, &slug).await.unwrap(), "feature");
        assert_eq!(fake.call_count(), 0);
        assert_eq!(current_or_default_branch(&FakeGit::repo(), &api, &slug).await.unwrap(), "main");
        assert_eq!(fake.call_count(), 1);
    }
}
