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
use gitea_client::Api;
use gitea_core::error::{Error, Result};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::LabelId;
use gitea_model::Label;

use super::usage;

/// How a typed name is matched against what exists. Each caller states its rule; nothing is
/// guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matching {
    /// Byte-for-byte, for names the server itself compares exactly (project boards and their
    /// columns).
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
    let mut out = Vec::new();
    match scope {
        LabelScope::Repo(slug) => {
            let q = gitea_client::query::IssueListLabelsQuery::default();
            let mut stream = api.issue().list_labels(&slug.owner, &slug.name, &q);
            while let Some(item) = stream.next().await {
                out.push(item?);
            }
        }
        LabelScope::Org(org) => {
            let q = gitea_client::query::OrgListLabelsQuery::default();
            let mut stream = api.org().list_labels(org, &q);
            while let Some(item) = stream.next().await {
                out.push(item?);
            }
        }
    }
    Ok(out)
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
}
