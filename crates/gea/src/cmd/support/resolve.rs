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

use futures::{StreamExt, TryStreamExt};
use gitea_client::Api;
use gitea_core::context::{GitCtx, RepoSource};
use gitea_core::dry_run::shell_word;
use gitea_core::error::{Error, ErrorKind, NotFound, Resource, Result};
use gitea_core::types::ids::{LabelId, MilestoneId};
/// Whether two names are one name, ignoring case: the one case rule every name comparison in
/// `gea` uses, [`pick`]'s [`Matching::IgnoreCase`] and `SetEdit`'s
/// [`Compare::IgnoreCase`](super::set_edit::Compare::IgnoreCase) included. Unicode aware, so
/// `Ärger` is `ärger`.
pub use gitea_core::types::same_name_ci;
use gitea_core::types::{AbbrevSha, CommitSha, RepoSlug};
use gitea_model::{Label, Milestone, PullRequest, StateType, Team};

use super::set_edit::SetEdit;
use super::{not_found, usage};
use crate::args::StateFilter;
use crate::output::table::defang_line;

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

/// The items whose name is `name` under [`same_name_ci`], narrowed to the one typed exactly when
/// that tells several apart.
fn ignoring_case<'a, T>(items: &'a [T], name: &str, key: &impl Fn(&T) -> &str) -> Vec<&'a T> {
    let hits: Vec<&T> = items.iter().filter(|item| same_name_ci(key(item), name)).collect();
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
    /// The API field that holds what it is called by: `name`, `title`.
    pub field: &'static str,
    /// Whether what it is called by is prose (a title, which keeps the joiners and marks a
    /// writer meant) rather than a name (every invisible character shown).
    pub prose: bool,
}

impl Noun {
    /// `text`, one of these called by it, quoted as a message shows it: as prose for a title,
    /// as a name otherwise.
    fn quoted(self, text: &str) -> String {
        if self.prose {
            crate::output::table::defang_quoted_prose(text)
        } else {
            crate::output::table::defang_quoted(text)
        }
    }

    /// `text`, one of these called by it, defanged as it is listed.
    fn listed(self, text: &str) -> String {
        if self.prose {
            crate::output::table::defang_prose_line(text)
        } else {
            crate::output::table::defang_line(text)
        }
    }
}

/// A repository's or organization's label, called by its name.
pub const LABEL: Noun = Noun {
    one: "label",
    many: "labels",
    called: "named",
    keys: "names",
    field: "name",
    prose: false,
};

/// A repository's milestone, called by its title.
pub const MILESTONE: Noun = Noun {
    one: "milestone",
    many: "milestones",
    called: "titled",
    keys: "titles",
    field: "title",
    prose: true,
};

impl<T> Miss<'_, T> {
    /// The convention's refusal (`docs/porcelain-conventions.md`): a `Usage` error naming
    /// `place` and, when nothing matched, every name there is, sorted.
    ///
    /// `Usage` rather than `ResourceNotFound` because nothing was sent: this is a name the user
    /// typed that does not exist, discovered locally, and the list of what does exist is the
    /// useful part. `id_of` names each of several hits, so the user can tell them apart, and
    /// [`by_id`] how to reach one of them at `collection`, the API route the hits live at.
    pub fn into_error(
        self,
        noun: Noun,
        name: &str,
        place: &dyn fmt::Display,
        collection: &str,
        id_of: impl Fn(&T) -> String,
    ) -> Error {
        match self {
            Miss::None { known } => {
                // The names are the server's, and so are whatever control characters they hold.
                let mut known: Vec<String> = known.into_iter().map(|k| noun.listed(k)).collect();
                known.sort_unstable();
                usage(format!(
                    "{place} has no {} {} {}; it has: {}",
                    noun.one,
                    noun.called,
                    noun.quoted(name),
                    if known.is_empty() { "none".to_owned() } else { known.join(", ") }
                ))
            }
            Miss::Ambiguous { hits } => {
                // Ids are server text (a rule's id is its pattern), so defanged like any.
                let ids: Vec<String> =
                    hits.iter().map(|hit| crate::output::table::defang_line(&id_of(hit))).collect();
                usage(format!(
                    "{place} has {} {} {} {} (ids {}); Gitea does not require {} to be \
                     unique, and gea will not guess which you meant. {}",
                    hits.len(),
                    noun.many,
                    noun.called,
                    noun.quoted(name),
                    ids.join(", "),
                    noun.keys,
                    by_id(noun, collection, ids.first().map_or("", String::as_str)),
                ))
            }
        }
    }
}

/// The way out of two items sharing a name: rename or delete one by its id, at `collection`,
/// spelled out for `id`, the first of them, so each command pastes as it is.
///
/// Not `label edit` or `milestone delete`, which look the item up by the same name and are
/// refused the same way. The commands go to the instance this command runs against.
pub fn by_id(noun: Noun, collection: &str, id: &str) -> String {
    let api = |words: String| {
        gitea_core::error::render::command(&words, crate::session::instance().as_deref(), None)
    };
    let item = shell_word(&format!("{collection}/{id}"));
    let field = noun.field;
    let new = shell_word(&format!("NEW {}", field.to_uppercase()));
    format!(
        "Rename or delete one by its id, as in: `{}` or `{}`",
        api(format!("api -X PATCH {item} -f {field}={new}")),
        api(format!("api -X DELETE {item}")),
    )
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

impl LabelScope {
    /// The API route of the scope's labels: `repos/o/r/labels` or `orgs/o/labels`.
    pub fn collection(&self) -> String {
        match self {
            Self::Repo(slug) => format!("repos/{slug}/labels"),
            Self::Org(org) => format!("orgs/{org}/labels"),
        }
    }

    /// Who owns the labels: the repository's owner, or the organization.
    pub fn owner(&self) -> &str {
        match self {
            Self::Repo(slug) => &slug.owner,
            Self::Org(org) => org,
        }
    }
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
    pick(&all, name, label_name, Matching::IgnoreCase).cloned().map_err(|miss| {
        miss.into_error(LABEL, name, scope, &scope.collection(), |l| l.id.to_string())
    })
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
    let (repo, org) = usable_labels(api, slug, names).await?;
    ids_among(&repo, &org, slug, names)
}

/// The labels a create puts on a new issue or pull request: the ids `given` (`-l`) names, and
/// those of `template` (an issue template's) that are left once `given` is settled, with notes
/// about any left out.
///
/// Two of `given` that exclude each other (exclusive, one scope) are refused: Gitea keeps one
/// of them without a word. A template's label of the scope of one of `given` is dropped, as
/// `-l` replaces it, and so is one `given` already names; of the template's labels that are
/// left, the first of each scope is kept, with a note for the rest. With `lenient`, `given`
/// (a recovered draft's, which holds a template's labels with `-l`'s) is taken that way too.
/// Only for a write: a list filter of two such labels is a fine question.
pub async fn labels_to_write(
    api: &Api,
    slug: &RepoSlug,
    (given, template): (&[String], &[String]),
    lenient: bool,
) -> Result<(Vec<LabelId>, Vec<LabelId>, Vec<String>)> {
    if given.is_empty() && template.is_empty() {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }
    let names: Vec<String> = given.iter().chain(template).cloned().collect();
    let (repo, org) = usable_labels(api, slug, &names).await?;
    let mut notes = Vec::new();
    let mut given_ids = ids_among(&repo, &org, slug, given)?;
    if lenient {
        given_ids = first_of_each_scope(&repo, &org, given_ids, &[], &mut notes);
    } else {
        refuse_exclusive_pairs(&labels_of(&repo, &org, &given_ids))?;
    }
    let template_ids = ids_among(&repo, &org, slug, template)?
        .into_iter()
        .filter(|id| !given_ids.contains(id))
        .collect();
    let template_ids = first_of_each_scope(&repo, &org, template_ids, &given_ids, &mut notes);
    Ok((given_ids, template_ids, notes))
}

/// Of `ids`, each that excludes none of `kept` or of the ones kept before it: the first of each
/// exclusive scope, with a note in `notes` for each left out.
fn first_of_each_scope(
    repo: &[Label],
    org: &[Label],
    ids: Vec<LabelId>,
    kept: &[LabelId],
    notes: &mut Vec<String>,
) -> Vec<LabelId> {
    let mut chosen: Vec<LabelId> = kept.to_vec();
    let mut out = Vec::new();
    for id in ids {
        let Some(label) = labels_of(repo, org, &[id]).first().copied() else { continue };
        let clash = exclusive_scope(label).and_then(|scope| {
            labels_of(repo, org, &chosen).into_iter().find(|c| exclusive_scope(c) == Some(scope))
        });
        match clash {
            Some(other) => {
                notes.push(format!(
                    "label {} left out: it excludes {}, which the issue carries",
                    crate::output::table::defang_quoted(&label.name),
                    crate::output::table::defang_quoted(&other.name)
                ));
            }
            None => {
                chosen.push(id);
                out.push(id);
            }
        }
    }
    out
}

/// The ids of the labels `names` name among `repo` and `org`, the labels [`usable_labels`] read:
/// the repository's first, then the organization's.
fn ids_among(
    repo: &[Label],
    org: &[Label],
    slug: &RepoSlug,
    names: &[String],
) -> Result<Vec<LabelId>> {
    let in_repo = LabelScope::Repo(slug.clone());
    let in_org = LabelScope::Org(slug.owner.clone());
    names
        .iter()
        .map(|name| {
            // The scope the miss is in, for the route a refusal of two same-named labels names.
            let hit = match pick(repo, name, label_name, Matching::IgnoreCase) {
                Err(Miss::None { .. }) => {
                    pick(org, name, label_name, Matching::IgnoreCase).map_err(|miss| match miss {
                        // Name both scopes' labels: either would have done.
                        Miss::None { .. } => (no_label(repo, org), &in_repo),
                        ambiguous @ Miss::Ambiguous { .. } => (ambiguous, &in_org),
                    })
                }
                found => found.map_err(|miss| (miss, &in_repo)),
            };
            hit.map(|l| l.id).map_err(|(miss, scope)| {
                miss.into_error(LABEL, name, slug, &scope.collection(), |l| l.id.to_string())
            })
        })
        .collect()
}

/// The labels of `ids` among `repo` and `org`.
fn labels_of<'a>(repo: &'a [Label], org: &'a [Label], ids: &[LabelId]) -> Vec<&'a Label> {
    ids.iter().filter_map(|id| repo.iter().chain(org).find(|l| l.id == *id)).collect()
}

/// The scope of an exclusive label, as Gitea reads it (`Label.ExclusiveScope`): its name up to
/// its last `/`, when that is neither its first nor its last character; `None` for a label that
/// is not exclusive.
fn exclusive_scope(label: &Label) -> Option<&str> {
    if !label.exclusive {
        return None;
    }
    let at = label.name.rfind('/')?;
    (at > 0 && at < label.name.len() - 1).then(|| &label.name[..at])
}

/// Refuse two of `labels` that exclude each other: exclusive, in one scope. Gitea keeps one of
/// them without a word (the last in name order, or the last added), so asking for both says
/// nothing that will be done.
fn refuse_exclusive_pairs(labels: &[&Label]) -> Result<()> {
    for (i, a) in labels.iter().enumerate() {
        let Some(scope) = exclusive_scope(a) else { continue };
        if let Some(b) =
            labels[i + 1..].iter().find(|b| b.id != a.id && exclusive_scope(b) == Some(scope))
        {
            return Err(usage(format!(
                "labels {} and {} exclude each other (scope {}); an issue carries one of them, \
                 so pass one",
                crate::output::table::defang_quoted(&a.name),
                crate::output::table::defang_quoted(&b.name),
                crate::output::table::defang_quoted(scope)
            )));
        }
    }
    Ok(())
}

/// The labels `slug`'s issues can carry, as far as `names` need: the repository's, and its
/// organization's only when one of `names` is not among the repository's.
///
/// Only pay for the organization's labels if a name is still unaccounted for. On a user-owned
/// repository the `/orgs/{owner}` call is a guaranteed 404, which means "no organization
/// labels"; any other failure (a 401, a 500, a dropped connection) is reported, rather than
/// passed off as a label that does not exist.
async fn usable_labels(
    api: &Api,
    slug: &RepoSlug,
    names: &[String],
) -> Result<(Vec<Label>, Vec<Label>)> {
    let repo = labels(api, &LabelScope::Repo(slug.clone())).await?;
    let missing = |name: &String| {
        matches!(pick(&repo, name, label_name, Matching::IgnoreCase), Err(Miss::None { .. }))
    };
    if !names.iter().any(missing) {
        return Ok((repo, Vec::new()));
    }
    match labels(api, &LabelScope::Org(slug.owner.clone())).await {
        Ok(org) => Ok((repo, org)),
        Err(e) if e.is_not_found() => Ok((repo, Vec::new())),
        Err(e) => Err(e),
    }
}

/// The miss for a label name neither scope has, naming every label of both.
fn no_label<'a>(repo: &'a [Label], org: &'a [Label]) -> Miss<'a, Label> {
    Miss::None { known: repo.iter().chain(org).map(label_name).collect() }
}

fn label_name(label: &Label) -> &str {
    &label.name
}

/// An `--add-label`/`--remove-label` edit, worked out against the labels an issue or pull request
/// carries now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelChange {
    /// The `--add-label` labels it does not carry yet, resolved as [`label_ids`] resolves them.
    pub add: Vec<LabelId>,
    /// The labels it carries whose name a `--remove-label` names.
    pub remove: Vec<LabelId>,
    /// The names of [`remove`](Self::remove)'s labels as they are called, one each.
    pub remove_names: Vec<String>,
    /// The set after the edit: the current ids less [`remove`](Self::remove), then
    /// [`add`](Self::add).
    pub result: Vec<LabelId>,
}

/// The label edit `labels` makes to an issue or pull request carrying `current`, in `slug`, and
/// the notes to print about it.
///
/// Only the names being added are looked up. A label already attached is kept by its id, as it
/// is: looking its name up again would read an organization label as the repository label of the
/// same name (swapping one for the other), and would refuse a name two attached labels share. A
/// removal matches the attached labels by name, ignoring case, so it takes off every attached
/// label called that. A removal that matches no attached label is looked up as an added name is:
/// a label there is but not attached removes nothing, with a note; a name no label has is
/// refused, as a typo would otherwise be ignored in silence. Everything is settled before the
/// caller writes. `gea issue edit` and `gea pr edit` both go through here.
///
/// The notes are handed back rather than printed, for the caller to print once its last write
/// has gone through, so a failed edit never notes a change it did not make. The labels there are
/// are read at most once (the repository's, then the organization's only when a name needs
/// them), however many names are removed and added.
pub async fn plan_label_change(
    api: &Api,
    slug: &RepoSlug,
    current: &[Label],
    labels: SetEdit<'_>,
) -> Result<(LabelChange, Vec<String>)> {
    let attached = |name: &String| current.iter().any(|l| same_name_ci(name, &l.name));
    let removed: Vec<&Label> =
        current.iter().filter(|l| labels.remove.iter().any(|n| same_name_ci(n, &l.name))).collect();
    let remove: Vec<LabelId> = removed.iter().map(|l| l.id).collect();
    let remove_names: Vec<String> = removed.iter().map(|l| l.name.clone()).collect();
    let unattached: Vec<String> = labels.remove.iter().filter(|n| !attached(n)).cloned().collect();
    let missing: Vec<String> = labels.add.iter().filter(|n| !attached(n)).cloned().collect();
    let mut result: Vec<LabelId> =
        current.iter().map(|l| l.id).filter(|id| !remove.contains(id)).collect();
    let looked_up: Vec<String> = unattached.iter().chain(&missing).cloned().collect();
    if looked_up.is_empty() {
        return Ok((LabelChange { add: Vec::new(), remove, remove_names, result }, Vec::new()));
    }
    let (repo, org) = usable_labels(api, slug, &looked_up).await?;

    // A `--remove-label` that matches no attached label: a note for each label there is, and a
    // refusal for a name no label has.
    let exists = |name: &String| repo.iter().chain(&org).any(|l| same_name_ci(name, &l.name));
    if let Some(name) = unattached.iter().find(|n| !exists(n)) {
        let labels = LabelScope::Repo(slug.clone()).collection();
        return Err(
            no_label(&repo, &org).into_error(LABEL, name, slug, &labels, |l| l.id.to_string())
        );
    }
    let mut add = Vec::new();
    for id in ids_among(&repo, &org, slug, &missing)? {
        if !result.contains(&id) {
            result.push(id);
            add.push(id);
        }
    }
    // Two added that exclude each other: Gitea would keep one of them in silence.
    refuse_exclusive_pairs(&labels_of(&repo, &org, &add))?;
    let notes = unattached
        .iter()
        .map(|name| {
            format!(
                "label {} is not attached; nothing to remove",
                crate::output::table::defang_quoted(name)
            )
        })
        .collect();
    Ok((LabelChange { add, remove, remove_names, result }, notes))
}

// ------------------------------------------------------------------------------- milestones

/// Whether a `-m/--milestone` may name the milestone's id.
///
/// Only `gea pr` does, as it always has: somebody who already has the id should not be forced
/// to look up a title for it. Everywhere else a milestone is named by title alone. Either way
/// `-m 2024` is the milestone titled `2024` when there is one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdFallback {
    /// `id:N` is the id, unchecked, as a board's is; bare digits are a title first, and the id
    /// only when no milestone has them as its title.
    Accept,
    /// Always a title.
    Refuse,
}

/// Every milestone of `slug`, open and closed: closing a milestone must not stop
/// `gea issue list -m 1.0` from working.
pub async fn milestones(api: &Api, slug: &RepoSlug) -> Result<Vec<Milestone>> {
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
    pick(&all, title, milestone_title, Matching::IgnoreCase).cloned().map_err(|miss| {
        miss.into_error(MILESTONE, title, slug, &milestones_route(slug), |m| m.id.to_string())
    })
}

/// [`milestone`], for a verb that changes or deletes it (`edit`, `close`, `reopen`, `delete`):
/// the title must match exactly, case included. `milestone delete v2 --yes` run a second time
/// must not find `V2`, which a case-blind match would, and delete it. A title that matches only
/// ignoring case is refused, naming the milestone it would have been.
pub async fn milestone_exactly(api: &Api, slug: &RepoSlug, title: &str) -> Result<Milestone> {
    let all = milestones(api, slug).await?;
    let miss = match pick(&all, title, milestone_title, Matching::Exact) {
        Ok(hit) => return Ok(hit.clone()),
        Err(miss) => miss,
    };
    let near: Vec<String> = all
        .iter()
        .filter(|m| same_name_ci(title, &m.title))
        .map(|m| crate::output::table::defang_quoted_prose(&m.title))
        .collect();
    if matches!(miss, Miss::None { .. }) && !near.is_empty() {
        return Err(usage(format!(
            "{slug} has no milestone titled exactly {}; did you mean {}?",
            crate::output::table::defang_quoted_prose(title),
            near.join(" or ")
        )));
    }
    Err(miss.into_error(MILESTONE, title, slug, &milestones_route(slug), |m| m.id.to_string()))
}

/// The milestone titled exactly `title`, case included, or `None` when there is none: whether a
/// title is taken, for `milestone create`. A title differing only in case is another milestone,
/// so creating `beta` beside `Beta` is not refused, and `--update-existing` never changes `Beta`.
/// Two with that exact title are refused as [`milestone`] refuses them. Addressing an existing
/// milestone ignores case ([`milestone`]).
pub async fn milestone_titled_exactly(
    api: &Api,
    slug: &RepoSlug,
    title: &str,
) -> Result<Option<Milestone>> {
    let all = milestones(api, slug).await?;
    match pick(&all, title, milestone_title, Matching::Exact) {
        Ok(hit) => Ok(Some(hit.clone())),
        Err(Miss::None { .. }) => Ok(None),
        Err(miss @ Miss::Ambiguous { .. }) => {
            Err(miss
                .into_error(MILESTONE, title, slug, &milestones_route(slug), |m| m.id.to_string()))
        }
    }
}

/// The id a `-m/--milestone` names: [`milestone`]'s, or under [`IdFallback::Accept`] an
/// `id:N`, or digits no title has. An ambiguous title is refused either way.
pub async fn milestone_id(
    api: &Api,
    slug: &RepoSlug,
    title: &str,
    ids: IdFallback,
) -> Result<MilestoneId> {
    match ids {
        IdFallback::Refuse => Ok(milestone(api, slug, title).await?.id),
        IdFallback::Accept => {
            if let Some(id) = title.trim().strip_prefix("id:") {
                return id.trim().parse::<i64>().map(MilestoneId::new).map_err(|_| {
                    usage(format!(
                        "{} is not a milestone id; write it as id:12",
                        crate::output::table::defang_quoted_prose(title)
                    ))
                });
            }
            let all = milestones(api, slug).await?;
            let digits = title.trim().parse::<i64>().ok();
            pick(&all, title, milestone_title, Matching::IgnoreCase)
                .map(|m| m.id)
                .or_else(|miss| match miss {
                    Miss::None { .. } if let Some(id) = digits => Ok(MilestoneId::new(id)),
                    miss => Err(miss),
                })
                .map_err(|miss| {
                    match miss {
                        Miss::None { known } => usage(format!(
                            "{slug} has no milestone called {}.\nit has: {}",
                            crate::output::table::defang_quoted_prose(title),
                            if known.is_empty() {
                                "none at all".to_owned()
                            } else {
                                // The server's titles, each quoted and defanged as prose, so a comma in one
                                // cannot pass for two.
                                known
                                    .iter()
                                    .map(|t| crate::output::table::defang_quoted_prose(t))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            }
                        )),
                        // Naming the ids is the way out here: `-m` with one of them picks it.
                        Miss::Ambiguous { hits } => {
                            let ids: Vec<String> = hits.iter().map(|m| m.id.to_string()).collect();
                            let first = ids.first().map_or("", String::as_str);
                            usage(format!(
                                "{slug} has {} milestones titled {} (ids {}); Gitea does \
                             not require titles to be unique, and gea will not guess which you \
                             meant. Pass one of the ids with -m, as in `-m id:{first}`. {}",
                                hits.len(),
                                crate::output::table::defang_quoted_prose(title),
                                ids.join(", "),
                                by_id(MILESTONE, &milestones_route(slug), first),
                            ))
                        }
                    }
                })
        }
    }
}

// ------------------------------------------------------------- filters of an issue list

/// The names a `-l` or `-m` filter holds, as Gitea reads them: the routes take one
/// comma-separated value, so `-l a,b` is two names, as `-l a -l b` is. A space around a name is
/// not part of it (`-l "a, b"`): Gitea splits the value on commas and would look for ` b`.
///
/// A list without any name (`-l ""`, from a variable that was not set) is refused: it would
/// filter nothing.
pub fn filter_names(flag: &str, list: &[String]) -> Result<Vec<String>> {
    let names: Vec<String> = list
        .iter()
        .flat_map(|l| l.split(','))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    match names.is_empty() && !list.is_empty() {
        true => Err(usage(format!("{flag} was given no name"))),
        false => Ok(names),
    }
}

/// The labels `names` of a list of `slug`'s issues (`GET /repos/{owner}/{repo}/issues`), as
/// the repository spells them.
///
/// Gitea looks the names up among the repository's own labels and drops any it does not find
/// (`ListIssues`, routers/api/v1/repo/issue.go), so a typo, or an organization's label, would
/// list every issue as if it carried the label. So each is looked up first, ignoring case, and
/// one the repository does not have is refused. A name several labels share is refused too:
/// Gitea takes every label of it and lists the issues that carry all of them
/// (`applyLabelsCondition`, models/issues/issue_search.go), and the route takes names only.
pub async fn listed_label_names(
    api: &Api,
    slug: &RepoSlug,
    names: &[String],
) -> Result<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let scope = LabelScope::Repo(slug.clone());
    let repo = labels(api, &scope).await?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let spelled = one_spelling(repo.iter().map(label_name), name).or_else(|| {
            pick(&repo, name, label_name, Matching::IgnoreCase).ok().map(|l| l.name.clone())
        });
        if let Some(spelled) = spelled {
            let exact: Vec<String> =
                repo.iter().filter(|l| l.name == spelled).map(|l| l.id.to_string()).collect();
            if let [_, _, ..] = exact.as_slice() {
                // raw on purpose: the name the user typed, quoted
                return Err(usage(format!(
                    "{spelled:?} is the name of {} labels of {slug} (ids {}), and Gitea lists \
                     only the issues that carry every label of a name, which it takes by name \
                     alone: rename all but one of them to filter by it",
                    exact.len(),
                    exact.join(", ")
                )));
            }
            // Names that differ in case alone are one on MySQL, whose collation ignores case,
            // and two elsewhere: the one typed is sent, and the others named.
            let twins: Vec<String> = repo
                .iter()
                .filter(|l| l.name != spelled && same_name_ci(&l.name, &spelled))
                // raw on purpose: quoted, and `warn` makes its line inert
                .map(|l| format!("{:?}", l.name))
                .collect();
            if !twins.is_empty() {
                // raw on purpose: names the repository holds, quoted
                super::warn(&format!(
                    "warning: on MySQL Gitea also matches {} for the label {spelled:?}, and then \
                     lists only the issues that carry all of them",
                    twins.join(" and ")
                ));
            }
            out.push(spelled);
            continue;
        }
        let Err(miss) = pick(&repo, name, label_name, Matching::IgnoreCase) else {
            continue;
        };
        if matches!(miss, Miss::None { .. }) {
            let org = match labels(api, &LabelScope::Org(slug.owner.clone())).await {
                Ok(org) => org,
                // A user's repository: there is no organization. Or labels this login may not
                // read: either way, all that can be said is that the repository has none.
                Err(e)
                    if e.is_not_found()
                        || matches!(
                            e.kind(),
                            ErrorKind::Forbidden { .. } | ErrorKind::InsufficientScope { .. }
                        ) =>
                {
                    Vec::new()
                }
                Err(e) => return Err(e),
            };
            if pick(&org, name, label_name, Matching::IgnoreCase).is_ok() {
                // raw on purpose: the name the user typed, quoted
                return Err(usage(format!(
                    "{name:?} is a label of the organization {}, and Gitea filters a list of \
                     {slug}'s issues by the repository's own labels only: it would ignore it and \
                     list every issue. Search the organization instead: `gea search issues \
                     --owner {} -l {}`",
                    slug.owner,
                    shell_word(&slug.owner),
                    shell_word(name),
                )));
            }
        }
        return Err(miss.into_error(LABEL, name, &scope, &scope.collection(), |l| l.id.to_string()));
    }
    Ok(out)
}

/// The milestones `names` of a list of `slug`'s issues, as Gitea finds them: the title as the
/// repository spells it, or the id of one whose title it is not.
///
/// Gitea looks a name up as a title, then as an id, and drops one it does not find, so a typo
/// would list every issue as if it were in the milestone. So each is looked up first, a title
/// ignoring case, and one the repository does not have is refused. A title several milestones
/// have is sent as their ids, since Gitea takes a title as one milestone of it
/// (`GetMilestoneByRepoIDANDName`); only titles that differ from it in case alone are
/// ambiguous.
pub async fn listed_milestone_names(
    api: &Api,
    slug: &RepoSlug,
    names: &[String],
) -> Result<Vec<String>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let all = milestones(api, slug).await?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let spelled = one_spelling(all.iter().map(milestone_title), name).or_else(|| {
            pick(&all, name, milestone_title, Matching::IgnoreCase).ok().map(|m| m.title.clone())
        });
        if let Some(spelled) = spelled {
            out.extend(titled(&all, &spelled, slug)?);
            continue;
        }
        match pick(&all, name, milestone_title, Matching::IgnoreCase) {
            Ok(m) => out.push(m.title.clone()),
            Err(Miss::None { .. })
                if let Ok(id) = name.parse::<i64>()
                    && all.iter().any(|m| m.id.get() == id) =>
            {
                out.push(id.to_string());
            }
            Err(miss) => {
                return Err(miss.into_error(MILESTONE, name, slug, &milestones_route(slug), |m| {
                    m.id.to_string()
                }));
            }
        }
    }
    Ok(out)
}

/// What to send for the milestones of `all` titled `title`: the title, when one has it in any
/// case; otherwise the ids of those titled exactly so (or, with none, of those titled so in
/// another case), since MySQL takes titles that differ in case alone as one and Gitea takes one
/// milestone of a title. Gitea reads them as ids unless a milestone is titled so.
fn titled(all: &[Milestone], title: &str, slug: &RepoSlug) -> Result<Vec<String>> {
    let ids_of = |exact: bool| -> Vec<String> {
        all.iter()
            .filter(|m| if exact { m.title == title } else { same_name_ci(&m.title, title) })
            .map(|m| m.id.to_string())
            .collect()
    };
    let (exact, cased) = (ids_of(true), ids_of(false));
    if cased.len() < 2 {
        return Ok(vec![title.to_owned()]);
    }
    // The milestones titled exactly so, when there are any; those of another case only without.
    let one_exact = exact.len() == 1;
    let ids = if exact.is_empty() { cased } else { exact };
    if let Some(clash) = all.iter().find(|m| ids.contains(&m.title)) {
        // One milestone titled exactly so: its title finds it, though MySQL, whose collation
        // ignores case, may take its twin in case instead.
        if one_exact {
            // raw on purpose: names the repository holds, quoted
            super::warn(&format!(
                "warning: the id {} of the milestone {title:?} is another milestone's title, so \
                 it is sent by title; on MySQL Gitea may take a milestone titled so in another \
                 case instead",
                ids.join(", ")
            ));
            return Ok(vec![title.to_owned()]);
        }
        // raw on purpose: names the repository holds, quoted
        return Err(usage(format!(
            "{title:?} is the title of milestones {} of {slug}, which Gitea takes one of by \
             title, and the id {:?} is another milestone's title: rename one of them",
            ids.join(", "),
            clash.title
        )));
    }
    Ok(ids)
}

/// The name of `names` that `typed` is: itself when one is spelled so, or the one spelling the
/// names that match it ignoring case have. `None` when none matches, or several spellings do.
fn one_spelling<'a>(names: impl Iterator<Item = &'a str>, typed: &str) -> Option<String> {
    let matching: Vec<&str> = names.filter(|n| same_name_ci(n, typed)).collect();
    if matching.contains(&typed) {
        return Some(typed.to_owned());
    }
    let first = *matching.first()?;
    matching.iter().all(|n| *n == first).then(|| first.to_owned())
}

/// The API route of `slug`'s milestones.
fn milestones_route(slug: &RepoSlug) -> String {
    format!("repos/{slug}/milestones")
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

/// What an account name is, as `GET /orgs/{owner}` tells it.
#[derive(Debug)]
pub enum OwnerKind {
    /// An organization, by its name as the server spells it.
    Org(String),
    /// Not an organization: a user, or nothing at all (the 404 is the answer, not an error).
    User,
    /// The server would not say: a token that may not read organizations (403, or a missing
    /// scope). The error is kept for a caller that cannot go on without knowing; one that can
    /// treats the name as a user's, whose route such a token can read, and a real organization
    /// then fails there with its own not-found.
    Unknown(Error),
}

/// Whether `owner` names an organization: one `GET /orgs/{owner}`.
pub async fn owner_kind(api: &Api, owner: &str) -> Result<OwnerKind> {
    match api.org().get(owner).await {
        Ok(org) => Ok(OwnerKind::Org(org.name)),
        Err(e) if e.is_not_found() => Ok(OwnerKind::User),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::Forbidden { .. } | ErrorKind::InsufficientScope { .. }
            ) =>
        {
            Ok(OwnerKind::Unknown(e))
        }
        Err(e) => Err(e),
    }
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
            // `ResourceNotFound` rather than a `Usage` string: it exits 5, and its renderer
            // suggests `gea team list <org>` for the organization it carries.
            Miss::None { .. } => Error::new(ErrorKind::ResourceNotFound {
                kind: Resource::Team,
                id: name.to_owned(),
                // Not `slug`, which is a repository: filling it with an organization's name
                // printed `repository: acme  (found)`.
                slug: None,
                org: Some(org.to_owned()),
                // Discovered locally: there was no server reply to quote.
                server_message: None,
            }),
            Miss::Ambiguous { hits } => usage(format!(
                "organization {org} has {} teams named {} ({}); type the name with its exact \
             case — gea will not guess which you meant",
                hits.len(),
                crate::output::table::defang_quoted(name),
                hits.iter()
                    .map(|t| format!("{} (id {})", defang_line(&t.name), t.id))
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

/// The branch checked out in `rt`'s checkout, for a command about `repo`: refused when this is
/// not a checkout of `repo` ([`checkout_is_of`]), whose branch of the same name is another one.
/// `instead` is as for [`current_branch`].
pub async fn current_branch_of(
    rt: &crate::runtime::Runtime,
    repo: &gitea_core::context::RepoContext,
    instead: &str,
) -> Result<String> {
    let branch = current_branch(rt.git(), instead)?;
    in_checkout_of(rt, repo, instead).await?;
    Ok(branch)
}

/// Refuses to go by what is checked out in `rt`'s checkout when it is not one of `repo`
/// ([`checkout_is_of`]): `-R x/y` inside a checkout of `o/r` on `feat` means x/y, whose `feat`
/// is another branch.
pub async fn in_checkout_of(
    rt: &crate::runtime::Runtime,
    repo: &gitea_core::context::RepoContext,
    instead: &str,
) -> Result<()> {
    if checkout_is_of(rt, repo).await? {
        return Ok(());
    }
    Err(usage(format!(
        "this is not a checkout of {}, so what is checked out here does not say what to act on \
         there; pass {instead}",
        repo.slug
    )))
}

/// Whether `rt`'s checkout is one of `repo`: the one verdict every command that reads the
/// checkout for `repo` (its branch, its HEAD, its objects, its working directory) uses.
///
/// A remote here ties it ([`crate::cmd::repo::is_checkout_of`]), or `repo` was pinned with
/// `gea repo set-default` on a remote whose own repository is a fork of it, as the server says
/// (the fork whose `origin` is `me/r`, pinned to the upstream `o/r`). A pin the server says is
/// on no fork of it is no tie: `set-default p/q` in a checkout of `o/r` does not make what is
/// checked out here p/q's.
///
/// When the server cannot say, the pin counts: the user said this checkout is the
/// repository's, and a server failing is no reason to doubt it. A 404 for the remote's own
/// repository is such a case on purpose: a copy pushed somewhere the token cannot see, or not
/// pushed at all, is still the checkout the pin was made in. A token the server refuses (401,
/// 403) is no such case: it is said, as the command's error. Git that cannot be run is no
/// checkout.
pub async fn checkout_is_of(
    rt: &crate::runtime::Runtime,
    repo: &gitea_core::context::RepoContext,
) -> Result<bool> {
    let targets = rt.remote_targets();
    let tied = crate::cmd::repo::is_checkout_of(rt.git(), rt.remote_target(), &targets, repo)
        .unwrap_or(false);
    Ok(tied || fork_of_pinned(rt, repo).await?.unwrap_or(true))
}

/// Whether `repo` is pinned on a remote whose repository, on `rt`'s instance, the server says
/// is a fork of `repo`. A remote gea cannot place ties nothing. `None` when the server cannot
/// say (down, or no such repository to show), for a pin on a remote gea can place; a refused
/// token (401, 403) is the error.
async fn fork_of_pinned(
    rt: &crate::runtime::Runtime,
    repo: &gitea_core::context::RepoContext,
) -> Result<Option<bool>> {
    use gitea_core::context::{RepoSource, remote_url};
    let RepoSource::GitConfig { remote, .. } = &repo.source else { return Ok(Some(false)) };
    let Ok(remotes) = rt.git().remotes() else { return Ok(Some(false)) };
    let keys = [rt.remote_target()];
    let own = remotes.iter().filter(|r| &r.name == remote).flat_map(|r| r.urls()).find_map(|url| {
        match remote_url::resolve(url, &keys) {
            remote_url::Resolution::Matched { slug, .. } => Some(slug),
            _ => None,
        }
    });
    let Some(own) = own else { return Ok(Some(false)) };
    if own.same_repo(&repo.slug) {
        return Ok(Some(true));
    }
    let api = super::api(rt);
    let there = match api.repo().get(&own.owner, &own.name).await {
        Ok(there) => there,
        // A token the server refuses is the command's to say, not "the server cannot say".
        Err(e) if matches!(e.ctx.status, Some(401 | 403)) => return Err(e),
        Err(_) => return Ok(None),
    };
    Ok(Some(there.parent.as_deref().is_some_and(|parent| {
        let owner = parent.owner.as_ref().map(|o| o.login.as_str()).unwrap_or_default();
        RepoSlug::new(owner, parent.name.as_str()).same_repo(&repo.slug)
    })))
}

/// Whether `slug` has `branch`: asked of the server, which alone knows whether a local branch
/// was pushed there (and not deleted since).
///
/// A 404 is the answer `false` only once the repository itself is known to be there: Gitea
/// answers 404 for a private repository the caller cannot see too, and that is not "no such
/// branch". So a 404 costs one more request, for the repository, and its error is returned when
/// that fails as well.
pub async fn branch_exists(api: &Api, slug: &RepoSlug, branch: &str) -> Result<bool> {
    match api.repo().get_branch(&slug.owner, &slug.name, branch).await {
        Ok(_) => Ok(true),
        Err(e)
            if matches!(
                e.not_found(),
                Some(NotFound::Object | NotFound::Unprobed | NotFound::Route)
            ) =>
        {
            api.repo().get(&slug.owner, &slug.name).await.map(|_| false)
        }
        Err(e) => Err(e),
    }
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

// ------------------------------------------------------------------ the commit you are on

/// Where "here" is in a checkout, before anything is asked of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Here {
    /// On a branch. Its commit is the server's tip of that branch: see [`branch_tip`] and
    /// [`note_if_local_differs`].
    Branch(String),
    /// Detached, at this commit.
    Detached(CommitSha),
}

/// Where the checkout in `git` is: its branch, or the commit a detached HEAD is at.
///
/// Outside a checkout, and on a detached HEAD that names no commit, it is a usage error that
/// says what to pass instead: `instead` completes "pass …" (`a [TARGET]: a pull request (42), a
/// branch, or a commit SHA`).
pub fn here(git: &dyn GitCtx, instead: &str) -> Result<Here> {
    if git.git_dir()?.is_none() {
        return Err(usage(format!(
            "not inside a git checkout, so there is no current branch; pass {instead}"
        )));
    }
    if let Some(branch) = git.current_branch()? {
        return Ok(Here::Branch(branch));
    }
    let head = local_head(git).ok_or_else(|| {
        usage(format!("HEAD is detached and does not resolve to a commit; pass {instead}"))
    })?;
    Ok(Here::Detached(head))
}

/// `git rev-parse HEAD`, when it names a commit — `None` in a repository with no commits yet.
pub fn local_head(git: &dyn GitCtx) -> Option<CommitSha> {
    let out = git.try_run(&["rev-parse", "HEAD"]).ok()?;
    if !out.ok {
        return None;
    }
    out.stdout.parse().ok()
}

/// Whether the repository was inferred from the current checkout's remotes, so that the
/// checkout's branch and objects are that repository's.
///
/// `-R` and `$GEA_REPO` can name any repository; expanding a short SHA against the local clone
/// of a different one finds the wrong commit (or one the named repository does not have), and
/// its current branch says nothing about where to look.
pub fn from_checkout(source: &RepoSource) -> bool {
    matches!(source, RepoSource::Remote { .. } | RepoSource::GitConfig { .. })
}

/// The repository the user named outright for this command (`-R`, the environment, a
/// `gea repo set-default owner/name` choice), or `None` when the command has only the
/// checkout's remotes or nothing to go on: see [`gitea_core::context::named_repo`], which
/// resolves no remote, so a checkout that would not resolve is no name and no failure.
pub fn named_repo(
    rt: &crate::runtime::Runtime,
    globals: &crate::global::GlobalOpts,
) -> Result<Option<(RepoSlug, RepoSource)>> {
    gitea_core::context::named_repo(globals.repo.as_ref(), rt.git(), &crate::env::PROCESS)
}

/// The repository a command works in when it was given `typed`, a pull request or run URL
/// naming `slug` on the instance the command talks to: the one rule for both.
///
/// The URL names its own repository, and wins over the checkout's remotes and over a
/// `set-default` pin, both only defaults. A repository named for this command, by `-R` or the
/// environment, and the URL must agree, or the command is refused before any request, naming
/// both and the way out. A URL written with
/// `https://` is refused when the command reaches the instance over plain http.
pub fn repo_for_url(
    rt: &crate::runtime::Runtime,
    globals: &crate::global::GlobalOpts,
    typed: &str,
    slug: &RepoSlug,
) -> Result<gitea_core::context::RepoContext> {
    gitea_core::types::refuse_plain_http(typed, typed, rt.client().web_base())?;
    // A `set-default` pin is a default, which the URL overrides; `-R` and the environment
    // name a repository for this command, and must agree with it.
    let source = match named_repo(rt, globals)? {
        Some((named, source)) if source.is_named() && !named.same_repo(slug) => {
            let remedy = match &source {
                RepoSource::Env { var } => format!("unset {var}, or set it to {slug}"),
                _ => format!("pass -R {slug}, or drop -R"),
            };
            return Err(super::usage(format!(
                "{typed} is about {slug}, but {source} names {named}; they must agree: {remedy}"
            )));
        }
        Some((_, source)) if source.is_named() => source,
        // The URL's repository is the checkout's own: what the checkout says of it (its
        // branch, its `HEAD`) still speaks for it, so its source is kept.
        Some(_) | None => match rt.repo(globals) {
            Ok(here) if here.host == *rt.host() && here.slug.same_repo(slug) => {
                return Ok(here.clone());
            }
            _ => RepoSource::Url,
        },
    };
    Ok(gitea_core::context::RepoContext {
        host: rt.host().clone(),
        login: rt.login().map(str::to_owned),
        slug: slug.clone(),
        source,
    })
}

/// The commit at the tip of `branch` on the server. A branch that does not exist is
/// `ResourceNotFound` naming it.
pub async fn branch_tip(api: &Api, slug: &RepoSlug, branch: &str) -> Result<CommitSha> {
    let found = match api.repo().get_branch(&slug.owner, &slug.name, branch).await {
        Ok(b) => b,
        Err(e) if e.answered_not_found() => {
            return Err(not_found(
                Resource::Branch,
                gitea_core::types::shown(branch, gitea_core::types::echoed),
                slug,
            ));
        }
        Err(e) => return Err(e),
    };
    found.commit.and_then(|c| c.id.parse::<CommitSha>().ok()).ok_or_else(|| {
        not_found(
            Resource::Branch,
            gitea_core::types::shown(branch, gitea_core::types::echoed),
            slug,
        )
    })
}

/// Say so on stderr when the checkout's `HEAD` is not `server`, the server's tip of `branch`.
///
/// What the server has is what CI ran on and what other people see; "CI is green" about a
/// commit that is not the one on screen is how unpushed work gets merged untested.
pub fn note_if_local_differs(git: &dyn GitCtx, branch: &str, server: &CommitSha) {
    if let Some(local) = local_head(git).filter(|l| l != server) {
        super::warn(&format!(
            "note: local HEAD {} is not what the server has for {branch} ({}); showing the \
             server's. Push to run CI on your commits.",
            local.short(),
            server.short()
        ));
    }
}

/// A short SHA as a full one: local `git` first (when given), the server second.
///
/// Pass `git` only when the repository is the checkout's ([`from_checkout`]). `<sha>^{commit}`
/// rather than the bare SHA, because `git rev-parse --verify` succeeds for any well-formed 40-hex
/// string whether or not the object exists, and for a short one it would happily resolve a tree
/// or a blob. A local miss is not final — the commit may simply not have been fetched — so it
/// falls through to the server rather than failing.
///
/// Both answers must **start with what was typed**. `rev-parse` (and the server's commit lookup)
/// resolve ref names too, so a hex-looking branch `deadbeef` would otherwise come back as that
/// branch's tip — locally, possibly an unpushed one. A result that is not a prefix match is not
/// this commit, and is `ResourceNotFound` for it ([`Error::answered_not_found`] says so).
pub async fn expand_sha(
    git: Option<&dyn GitCtx>,
    api: &Api,
    slug: &RepoSlug,
    short: &AbbrevSha,
) -> Result<CommitSha> {
    let expands =
        |full: &str| full.parse::<CommitSha>().ok().filter(|full| short.is_prefix_of(full));
    if let Some(git) = git
        && git.git_dir()?.is_some()
    {
        let out = git.try_run(&["rev-parse", "--verify", &format!("{short}^{{commit}}")])?;
        if out.ok
            && let Some(full) = expands(&out.stdout)
        {
            return Ok(full);
        }
    }
    // Only the SHA is wanted, so skip the parts of the answer that cost the server most.
    let q = gitea_client::query::RepoGetSingleCommitQuery {
        files: Some(false),
        stat: Some(false),
        verification: Some(false),
    };
    let commit = api.repo().get_single_commit(&slug.owner, &slug.name, short.as_str(), &q).await?;
    expands(&commit.sha).ok_or_else(|| not_found(Resource::Commit, short, slug))
}

/// The commit `rev` names, asked of the server in the cheap form (no files, stats or signature).
/// A revision nothing has is `ResourceNotFound` naming it as typed, as a commit when it reads as
/// one and as a ref otherwise ([`ref_kind`]): the check a command makes before handing a REF to
/// a route that would answer an unknown one with a 500 or blame something else.
pub async fn commit_of(api: &Api, slug: &RepoSlug, rev: &crate::args::RevArg) -> Result<CommitSha> {
    let q = gitea_client::query::RepoGetSingleCommitQuery {
        files: Some(false),
        stat: Some(false),
        verification: Some(false),
    };
    let commit = api
        .repo()
        .get_single_commit(&slug.owner, &slug.name, rev.as_str(), &q)
        .await
        .map_err(|e| retarget_missing(e, ref_kind(rev.as_str()), rev, slug))?;
    commit.sha.parse().map_err(|_| not_found(Resource::Commit, rev, slug))
}

/// What a REF the server could not find is called in the error: a commit when it reads as a
/// commit id (`AbbrevSha::looks_like`), else a ref, a branch or a tag, which the error's advice
/// lists both of.
pub fn ref_kind(typed: &str) -> Resource {
    if AbbrevSha::looks_like(typed) { Resource::Commit } else { Resource::Ref }
}

/// A 404 for `id` re-pointed at the `kind` and `id` the user typed: [`Error::retarget_not_found`]
/// for an object or route 404 (keeping the server's words), and a local `ResourceNotFound` for a
/// repository 404 the client did not probe. Anything else is returned unchanged.
pub fn retarget_missing(e: Error, kind: Resource, id: impl fmt::Display, slug: &RepoSlug) -> Error {
    match e.not_found() {
        Some(NotFound::Object | NotFound::Route) => e.retarget_not_found(kind, id, Some(slug)),
        Some(NotFound::Unprobed) => not_found(kind, id, slug),
        Some(NotFound::Repository) | None => e,
    }
}

// --------------------------------------------------------------------- a branch's pull request

/// How [`pr_for_branch`] looks for a branch's pull request.
#[derive(Debug, Clone, Copy)]
pub struct PrForBranch {
    /// The states that count.
    pub states: StateFilter,
    /// Only a pull request whose head branch lives in the repository it targets. A fork opening
    /// a pull request from its own `main` has a head labelled `main` too, and is not "the pull
    /// request for `main`" when the question is about the base repository's branch.
    pub base_repo_only: bool,
    /// How many pull requests to scan, newest first. Gitea's list route has no `head` filter, so
    /// this is a scan, and an unbounded one would make a lookup on a repository with thousands
    /// of pull requests take a minute.
    pub scan: usize,
}

/// The pull request whose head is `branch`, if any: an open one over a closed one, and among
/// equals the highest number.
///
/// A branch that has been reused — merged once, then reopened for a follow-up — has several pull
/// requests, and acting on the merged one is a silent mistake. Newest-open-first is what a human
/// means by "the pull request for this branch".
pub async fn pr_for_branch(
    api: &Api,
    slug: &RepoSlug,
    branch: &str,
    how: PrForBranch,
) -> Result<Option<PullRequest>> {
    Ok(scan_for_branch(api, slug, branch, how).await?.pr)
}

/// What [`scan_for_branch`] found, and how much it looked at.
#[derive(Debug)]
pub struct BranchScan {
    /// The branch's pull request, chosen as [`pr_for_branch`] chooses.
    pub pr: Option<PullRequest>,
    /// Whether the scan stopped at [`PrForBranch::scan`] rather than at the end of the
    /// collection, so that an older pull request may have the branch as its head.
    pub capped: bool,
}

/// [`pr_for_branch`], saying also whether the scan reached its cap: what a "no pull request has
/// this branch" message needs, to claim only what was checked.
///
/// A scan that took exactly [`PrForBranch::scan`] pull requests counts as capped even when the
/// repository has no more; finding out would cost another page.
pub async fn scan_for_branch(
    api: &Api,
    slug: &RepoSlug,
    branch: &str,
    how: PrForBranch,
) -> Result<BranchScan> {
    let keep =
        |pr: &PullRequest| !how.base_repo_only || head_is_base(slug, pr) || head_id_is_base(pr);
    scan_for_branch_where(api, slug, branch, how, keep).await
}

/// [`scan_for_branch`], with the caller's own rule for which pull requests named so count
/// (`keep`) in place of [`PrForBranch::base_repo_only`].
pub async fn scan_for_branch_where(
    api: &Api,
    slug: &RepoSlug,
    branch: &str,
    how: PrForBranch,
    keep: impl Fn(&PullRequest) -> bool,
) -> Result<BranchScan> {
    let q =
        gitea_client::query::RepoListPullRequestsQuery::default().with_state(how.states.as_query());
    let scanned: Vec<PullRequest> = api
        .repo()
        .list_pull_requests(&slug.owner, &slug.name, &q)
        .take(how.scan)
        .try_collect()
        .await?;
    let capped = scanned.len() >= how.scan;
    let candidates =
        scanned.into_iter().filter(|pr| head_matches(pr, branch) && keep(pr)).collect();
    Ok(BranchScan { pr: newest_open_first(candidates), capped })
}

/// Whether a pull request's head is `branch`, by its `ref` or its `label`. Gitea and Forgejo
/// label a head, a fork's too, with the branch alone (`services/convert/pull.go` sets it to
/// `pr.HeadBranch`); a label of the GitHub-style `owner:branch` form is read too.
pub fn head_matches(pr: &PullRequest, branch: &str) -> bool {
    let Some(head) = &pr.head else { return false };
    head.r#ref == branch
        || head.label == branch
        // `owner:branch`, the GitHub-style label of a fork's head.
        || head.label.rsplit_once(':').is_some_and(|(_, b)| b == branch)
}

/// Whether the pull request arrived over AGit, with no branch in any repository.
///
/// Gitea's API has no field for this. What it does is blank the head's `label` (the branch
/// name) for an AGit pull request and point `ref` at `refs/pull/<n>/head`; an ordinary pull
/// request whose branch was since deleted keeps its `label`, which is what tells the two apart.
pub fn is_agit(pr: &PullRequest) -> bool {
    pr.head.as_ref().is_some_and(|h| h.label.is_empty() && h.r#ref.starts_with("refs/pull/"))
}

/// The repository a side of a pull request (its head or base) is in, as the pull request says:
/// its id, where known, and its full name.
fn repo_of(side: &gitea_model::PrBranchInfo) -> (Option<i64>, Option<&str>) {
    let repo = side.repo.as_ref();
    // Only ids above 0 are ids: Gitea says -1 for a head repository that is gone.
    let id = Some(side.repo_id)
        .filter(|id| *id > 0)
        .or_else(|| repo.map(|r| r.id.get()).filter(|id| *id > 0));
    let name = repo.map(|r| r.full_name.as_str()).filter(|n| !n.is_empty());
    (id, name)
}

/// Whether two sides of pull requests are in one repository, by what they say: by id where
/// both are known, else by full name; `None` when they do not say enough to tell.
pub fn same_repo(a: &gitea_model::PrBranchInfo, b: &gitea_model::PrBranchInfo) -> Option<bool> {
    match (repo_of(a), repo_of(b)) {
        ((Some(x), _), (Some(y), _)) => Some(x == y),
        ((_, Some(x)), (_, Some(y))) => Some(x.eq_ignore_ascii_case(y)),
        _ => None,
    }
}

/// Whether the pull request comes from its own base repository (`slug`, as it was found): "is
/// this pull request from the repository itself?". By what the pull request says of its head
/// and base, not by the name typed (`-R`, a remote): a renamed or redirected repository is still
/// itself. The name typed only when the pull request says neither.
///
/// False for AGit, which has no head branch, and for a head repository that is gone: a deleted
/// fork is foreign, the conservative direction for every caller — configuring a push, or
/// deleting a branch.
pub fn head_is_base(slug: &RepoSlug, pr: &PullRequest) -> bool {
    if is_agit(pr) {
        return false;
    }
    let Some((head, head_repo)) = pr.head.as_ref().and_then(|h| Some((h, h.repo.as_ref()?))) else {
        return false;
    };
    pr.base
        .as_ref()
        .and_then(|base| same_repo(head, base))
        .unwrap_or_else(|| slug.is_full_name(&head_repo.full_name))
}

/// Whether the pull request comes from `repo`, a repository other than (or not known to be) its
/// own base: "does this pull request come from repository X?", as a parent's pull request from a
/// fork's branch. By id where both are known (the head's repository's, or its `repo_id` alone),
/// else by full name against `repo`'s canonical one; `None` when the head says too little to
/// tell: no repository and no id that can be compared. A check before deleting a branch counts
/// `None` as a user: deleting it under an open pull request would close that pull request.
pub fn head_from(pr: &PullRequest, repo: &gitea_model::Repository) -> Option<bool> {
    if is_agit(pr) {
        return Some(false);
    }
    let Some(head) = pr.head.as_ref() else { return Some(false) };
    let (head_id, head_name) = repo_of(head);
    let id = Some(repo.id.get()).filter(|id| *id > 0);
    match (head_id, id) {
        (Some(h), Some(r)) => Some(h == r),
        _ => head_name
            .zip(Some(repo.full_name.as_str()).filter(|n| !n.is_empty()))
            .map(|(h, r)| h.eq_ignore_ascii_case(r)),
    }
}

/// Whether a pull request whose head says only its repository's id (no repository with it) is
/// from its base repository, by that id against the base's, where both are known: a server or
/// proxy that sends `repo_id` alone. [`head_is_base`] takes a head without a repository for a
/// deleted fork's, which is right for what it guards (a push, a delete) but would hide such a
/// pull request from the branch scan.
pub fn head_id_is_base(pr: &PullRequest) -> bool {
    let (Some(head), Some(base)) = (pr.head.as_ref(), pr.base.as_ref()) else { return false };
    !is_agit(pr) && head.repo.is_none() && head.repo_id > 0 && same_repo(head, base) == Some(true)
}

/// Open before closed; among equals, the highest number.
fn newest_open_first(candidates: Vec<PullRequest>) -> Option<PullRequest> {
    candidates.into_iter().min_by_key(|pr| {
        let closed = pr.state != StateType::Open;
        (closed, std::cmp::Reverse(pr.number.get()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a milestone title that matched nothing quoted with the name form,
    /// so a joined emoji or a direction mark in it came out escaped. A noun called by its title
    /// is prose; one called by its name is a name.
    #[test]
    fn a_title_noun_quotes_its_title_as_prose() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}";
        let title = format!("for the {family}");
        let miss: Miss<'_, ()> = Miss::None { known: vec![] };
        let e = miss.into_error(MILESTONE, &title, &"o/r", "milestones", |_| String::new());
        assert!(e.to_string().contains(&title), "{e}");
        let miss: Miss<'_, ()> = Miss::None { known: vec![] };
        let e = miss.into_error(LABEL, "bug\u{200b}", &"o/r", "labels", |_| String::new());
        assert!(e.to_string().contains("bug\\u{200b}"), "{e}");
    }

    fn names<'a>(items: &[&'a str]) -> Vec<&'a str> {
        items.to_vec()
    }

    fn picked<'a>(items: &'a [&'a str], name: &str, rule: Matching) -> Result<&'a str, String> {
        pick(items, name, |s| s, rule).copied().map_err(|miss| match miss {
            Miss::None { known } => format!("none of {known:?}"),
            Miss::Ambiguous { hits } => format!("ambiguous: {hits:?}"),
        })
    }

    /// Bug this prevents: `--add-label prio/high --add-label prio/low` (or `-l` twice on a
    /// create) leaving one of them in silence: Gitea keeps one label per exclusive scope. Two of
    /// one scope are refused; a label that is not exclusive, or of another scope, is not.
    #[test]
    fn two_labels_that_exclude_each_other_are_refused() {
        let label = |id: i64, name: &str, exclusive: bool| -> Label {
            serde_json::from_value(
                serde_json::json!({"id": id, "name": name, "exclusive": exclusive}),
            )
            .unwrap()
        };
        let repo = [
            label(1, "prio/high", true),
            label(2, "prio/low", true),
            label(3, "kind/bug", true),
            label(4, "area/ui", false),
            label(5, "area/api", false),
        ];
        let of = |ids: &[i64]| -> Vec<&Label> {
            ids.iter().filter_map(|id| repo.iter().find(|l| l.id.get() == *id)).collect()
        };
        let e = refuse_exclusive_pairs(&of(&[1, 2])).unwrap_err();
        assert!(e.to_string().contains("exclude each other"), "{e}");
        refuse_exclusive_pairs(&of(&[1, 3])).unwrap();
        refuse_exclusive_pairs(&of(&[4, 5])).unwrap();
        // A list filter of two of one scope is a fine question: the lookup does not refuse it.
        let slug = RepoSlug::new("o", "r");
        let names = ["prio/high".to_owned(), "prio/low".to_owned()];
        assert_eq!(ids_among(&repo, &[], &slug, &names).unwrap().len(), 2);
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

    /// Bug this prevents: every failure to read the organization's labels taken as "it has
    /// none", so a 500 or an expired token surfaced as `no label named "x"`. Only a 404 (the
    /// owner is a user, not an organization) means that.
    #[tokio::test]
    async fn only_a_missing_organization_means_no_organization_labels() {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let with_org = |reply: Canned| {
            let fake =
                testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/labels", |c| {
                    testing::paged(c, r#"[{"id":1,"name":"bug"}]"#)
                });
            testing::api(std::sync::Arc::new(testing::on(
                fake,
                "GET",
                "/api/v1/orgs/o/labels",
                reply,
            )))
        };
        let slug = RepoSlug::new("o", "r");
        let names = ["nope".to_owned()];

        let api = with_org(Canned::json(
            404,
            r#"{"message":"GetOrgByName","url":"https://git.example.org/api/swagger"}"#,
        ));
        let e = label_ids(&api, &slug, &names).await.unwrap_err();
        assert!(e.to_string().contains(r#"no label named "nope""#), "{e}");

        let api = with_org(Canned::json(500, r#"{"message":"database is locked"}"#));
        let e = label_ids(&api, &slug, &names).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::ServerError { .. }), "{e:?}");
    }

    fn attached(labels: &[(i64, &str)]) -> Vec<Label> {
        labels
            .iter()
            .map(|(id, name)| Label {
                id: LabelId::new(*id),
                name: (*name).to_owned(),
                ..Label::default()
            })
            .collect()
    }

    /// Bug this prevents: two labels or milestones sharing a name refused with "rename or delete
    /// one", which sends the user to `label edit` or `label delete`, and those look the item up by
    /// the same name and are refused the same way. The way out goes by id, on the route of the
    /// scope the two were found in: the repository's labels, the organization's, or the
    /// milestones.
    #[tokio::test]
    async fn two_items_with_one_name_are_reached_by_id() {
        let slug = RepoSlug::new("o", "r");
        let dup = attached(&[(4, "bug"), (9, "Bug")]);
        let e = ids_among(&dup, &[], &slug, &["BUG".to_owned()]).unwrap_err().to_string();
        assert!(e.contains("(ids 4, 9)"), "{e}");
        assert!(e.contains("`gea api -X PATCH repos/o/r/labels/4 -f name='NEW NAME'`"), "{e}");
        assert!(e.contains("`gea api -X DELETE repos/o/r/labels/4`"), "{e}");
        assert!(!e.contains('<'), "a shell reads <id> as a redirect: {e}");
        assert!(!e.contains("label edit") && !e.contains("label delete"), "{e}");

        let e = ids_among(&[], &dup, &slug, &["BUG".to_owned()]).unwrap_err().to_string();
        assert!(e.contains("`gea api -X DELETE orgs/o/labels/4`"), "{e}");

        let api = two_milestones_titled_one_point_oh();
        let e = milestone(&api, &slug, "1.0").await.unwrap_err().to_string();
        assert!(
            e.contains("`gea api -X PATCH repos/o/r/milestones/7 -f title='NEW TITLE'`"),
            "{e}"
        );
        let e = milestone_id(&api, &slug, "1.0", IdFallback::Accept).await.unwrap_err().to_string();
        assert!(e.contains("`-m id:7`"), "{e}");
        assert!(e.contains("`gea api -X DELETE repos/o/r/milestones/7`"), "{e}");
        assert!(!e.contains('<'), "a shell reads <id> as a redirect: {e}");
    }

    /// Bug this prevents: an edit that re-resolved the labels already attached by name. An
    /// organization label (`Bug`, 10) was swapped for the repository label of the same name (1),
    /// and two attached labels sharing a name (`dup`, 2 and 3) made every edit fail as ambiguous.
    #[tokio::test]
    async fn a_label_edit_keeps_the_attached_ids_and_resolves_only_what_it_adds() {
        use crate::cmd::support::testing;
        let fake = label_routes();
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("o", "r");
        let current = attached(&[(10, "Bug"), (2, "dup"), (3, "dup")]);
        let change = |add: &[&str], remove: &[&str]| {
            let add: Vec<String> = add.iter().map(|s| (*s).to_owned()).collect();
            let remove: Vec<String> = remove.iter().map(|s| (*s).to_owned()).collect();
            let (api, slug, current) = (&api, &slug, &current);
            async move {
                plan_label_change(api, slug, current, SetEdit::new(&add, &remove))
                    .await
                    .map(|(change, _)| change)
            }
        };
        let ids = |ids: &[i64]| ids.iter().copied().map(LabelId::new).collect::<Vec<_>>();

        let c = change(&["org-only"], &[]).await.unwrap();
        assert_eq!(c.result, ids(&[10, 2, 3, 11]));
        assert_eq!((c.add, c.remove), (ids(&[11]), ids(&[])));

        // Removing by name takes off every attached label called that, and reads nothing.
        let before = fake.calls().len();
        let c = change(&[], &["DUP"]).await.unwrap();
        assert_eq!((c.result, c.add, c.remove), (ids(&[10]), ids(&[]), ids(&[2, 3])));
        assert_eq!(fake.calls().len(), before, "a removal needs no lookup");

        // Adding a name already attached is a no-op, rather than an ambiguous `dup`; removing a
        // label that exists but is not attached removes nothing.
        let c = change(&["dup", "bug"], &["org-only"]).await.unwrap();
        assert_eq!((c.result, c.add, c.remove), (ids(&[10, 2, 3]), ids(&[]), ids(&[])));

        // Removing a name no label has is refused, naming the labels there are.
        let err = change(&[], &["nope"]).await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(
            err.to_string()
                .contains(r#"o/r has no label named "nope"; it has: Bug, bug, dup, dup, org-only"#),
            "{err}"
        );
    }

    /// Bug this prevents: an edit that removed a label it did not carry and added another read
    /// the labels twice, and printed "not attached" for the removal before refusing a later
    /// name, so the note described an edit that never happened.
    #[tokio::test]
    async fn a_label_edit_reads_the_labels_once_and_notes_only_an_edit_it_makes() {
        use crate::cmd::support::testing;
        let current = attached(&[(10, "Bug")]);
        let owned = |names: &[&str]| names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        // A listing is read from its first page on; a page past the first is the same read.
        let reads = |fake: &gitea_core::http::FakeTransport| {
            let first = |path| {
                let calls = testing::calls(fake, "GET", path);
                calls.iter().filter(|c| !c.query.contains("page=")).count()
            };
            (first("/api/v1/repos/o/r/labels"), first("/api/v1/orgs/o/labels"))
        };
        let slug = RepoSlug::new("o", "r");

        // Removing a label that is attached (`bug`, as `Bug`) and one that is not, and adding an
        // organization label: one read of each scope, and a note for the one not attached.
        let fake = label_routes();
        let api = testing::api(fake.clone());
        let (remove, add) = (owned(&["dup", "bug"]), owned(&["org-only"]));
        let (c, notes) =
            plan_label_change(&api, &slug, &current, SetEdit::new(&add, &remove)).await.unwrap();
        assert_eq!((c.add, c.remove), (vec![LabelId::new(11)], vec![LabelId::new(10)]));
        assert_eq!(reads(&fake), (1, 1), "{:?}", fake.calls());
        assert_eq!(notes, [r#"label "dup" is not attached; nothing to remove"#]);

        // Names the repository has: its labels only, once.
        let fake = label_routes();
        let api = testing::api(fake.clone());
        let (remove, add) = (owned(&["dup"]), owned(&["bug"]));
        plan_label_change(&api, &slug, &current, SetEdit::new(&add, &remove)).await.unwrap();
        assert_eq!(reads(&fake), (1, 0), "{:?}", fake.calls());

        // A later name refused, whether a removal or an addition: an error, and no note for the
        // removal before it.
        for (remove, add) in [(&["dup", "nope"][..], &[][..]), (&["dup"][..], &["nope"][..])] {
            let fake = label_routes();
            let api = testing::api(fake.clone());
            let (remove, add) = (owned(remove), owned(add));
            let err = plan_label_change(&api, &slug, &current, SetEdit::new(&add, &remove))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(r#"no label named "nope""#), "{err}");
            assert_eq!(reads(&fake), (1, 1), "{:?}", fake.calls());
        }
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
        assert_eq!(
            err.to_string(),
            "o/r has no milestone called \"3.0\".\nit has: \"1.0\", \"1.0\", \"2.0\""
        );
    }

    /// **Security.** Bug this prevents: a milestone title that matched nothing answered with
    /// the repository's titles as the server sent them, so one holding an escape sequence
    /// drove the terminal from the error. The titles are listed defanged, as prose.
    #[tokio::test]
    async fn a_missing_milestone_lists_the_titles_defanged() {
        use crate::cmd::support::testing;
        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/milestones", |c| {
                testing::paged(c, r#"[{"id":7,"title":"1.0\u001b]0;x\u0007"}]"#)
            });
        let api = testing::api(std::sync::Arc::new(fake));
        let slug = RepoSlug::new("o", "r");
        let err = milestone_id(&api, &slug, "3.0", IdFallback::Accept).await.unwrap_err();
        let said = err.to_string();
        assert!(said.contains("1.0^[]0;x^G") && !said.contains('\u{1b}'), "{said:?}");
        // Each title is quoted, so a comma inside one cannot split it into two.
        assert!(said.contains("\"1.0^[]0;x^G\""), "{said:?}");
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

    /// Bug this prevents: a team no organization has advising `gea team list`, which refuses to
    /// run without the organization it lists. The way out names the one that was searched.
    #[tokio::test]
    async fn a_missing_team_points_at_its_organizations_teams() {
        use crate::cmd::support::testing;
        use gitea_core::error::render::{Color, render};
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/orgs/acme/teams", |c| {
            testing::paged(c, r#"[{"id":1,"name":"Owners"}]"#)
        });
        let api = testing::api(std::sync::Arc::new(fake));
        let err = team(&api, "acme", "devs").await.unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        let text = render(&err, Color::Never);
        assert!(text.contains("there is no team devs in acme"), "{text}");
        assert!(text.contains("gea team list acme"), "{text}");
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

    // ---------------------------------------------------------------- a branch's pull request

    fn pr(json: &str) -> PullRequest {
        serde_json::from_str(json).unwrap()
    }

    fn on_branch(number: i64, state: &str, head: &str) -> PullRequest {
        pr(&format!(
            r#"{{"number":{number},"state":"{state}","head":{{"ref":"{head}","label":"{head}"}}}}"#
        ))
    }

    /// Bug this prevents: `gea pr merge` acting on the *merged* pull request for a reused branch
    /// instead of the open one. That is silent — the command succeeds against the wrong object.
    #[test]
    fn an_open_pull_request_wins_over_a_merged_one_on_the_same_branch() {
        let chosen = newest_open_first(vec![
            on_branch(9, "closed", "feature"),
            on_branch(4, "open", "feature"),
        ]);
        assert_eq!(chosen.unwrap().number.get(), 4);
    }

    /// With nothing open, the newest closed one is the answer — not the oldest.
    #[test]
    fn among_closed_ones_the_newest_wins() {
        let chosen = newest_open_first(vec![
            on_branch(4, "closed", "feature"),
            on_branch(9, "closed", "feature"),
        ]);
        assert_eq!(chosen.unwrap().number.get(), 9);
        assert!(newest_open_first(Vec::new()).is_none());
    }

    /// Bug this prevents: a pull request from a fork not being found by its branch name, because
    /// its head is labelled `contributor:branch` rather than `branch`.
    #[test]
    fn a_forks_head_label_still_matches_the_branch_name() {
        let forked = pr(r#"{"number":1,"head":{"ref":"x","label":"contributor:feature"}}"#);
        assert!(head_matches(&forked, "feature"));
        assert!(!head_matches(&forked, "other"));
    }

    /// Without ids, the head repository's name decides, and it is compared case-insensitively
    /// as Gitea's names are.
    #[test]
    fn the_head_repository_is_matched_by_id_else_by_name() {
        let slug = RepoSlug::new("o", "r");
        let same = pr(
            r#"{"number":1,"base":{"repo_id":1},"head":{"ref":"main","repo_id":1,"repo":{"id":1}}}"#,
        );
        let fork = pr(
            r#"{"number":1,"base":{"repo_id":1},"head":{"ref":"main","repo_id":2,"repo":{"id":2}}}"#,
        );
        let named = pr(r#"{"number":1,"head":{"ref":"x","repo":{"full_name":"O/R"}}}"#);
        let other = pr(r#"{"number":1,"head":{"ref":"x","repo":{"full_name":"them/r"}}}"#);
        let unknown = pr(r#"{"number":1,"head":{"ref":"x"}}"#);
        assert!(head_is_base(&slug, &same));
        assert!(!head_is_base(&slug, &fork));
        assert!(head_is_base(&slug, &named));
        assert!(!head_is_base(&slug, &other));
        assert!(!head_is_base(&slug, &unknown), "unknown is not ours");
    }

    /// Bug this prevents: `-R o/old`, a repository since renamed `o/r`, losing its own pull
    /// requests to `base_repo_only`, as the base's id was read from `repo_id` alone and, that
    /// missing, the head's name was compared with the name typed. Both sides say their
    /// repository's id in `repo.id`: the same repository, whatever it was called.
    #[tokio::test]
    async fn a_renamed_repository_keeps_its_own_pull_requests_in_the_branch_scan() {
        use crate::cmd::support::testing;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/old/pulls", |c| {
            testing::paged(
                c,
                r#"[{"number":3,"state":"open","base":{"ref":"main","repo":{"id":1,"full_name":"o/r"}},"head":{"ref":"topic","label":"topic","repo":{"id":1,"full_name":"o/r"}}}]"#,
            )
        });
        let api = testing::api(std::sync::Arc::new(fake));
        let how = PrForBranch { states: StateFilter::Open, base_repo_only: true, scan: 200 };
        let found = pr_for_branch(&api, &RepoSlug::new("o", "old"), "topic", how).await.unwrap();
        assert_eq!(found.map(|pr| pr.number.get()), Some(3));
    }

    /// Bug this prevents: under `base_repo_only`, a pull request whose head says only its
    /// repository's id (no repository with it) dropped from the branch scan, as a deleted
    /// fork's is. Its id against the base's decides.
    #[tokio::test]
    async fn a_head_with_only_its_repositorys_id_is_matched_by_it_in_the_scan() {
        use crate::cmd::support::testing;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", |c| {
            testing::paged(
                c,
                r#"[{"number":9,"state":"open","base":{"repo_id":1},"head":{"ref":"main","label":"main","repo_id":2}},
                    {"number":3,"state":"open","base":{"repo_id":1},"head":{"ref":"main","label":"main","repo_id":1}}]"#,
            )
        });
        let api = testing::api(std::sync::Arc::new(fake));
        let how = PrForBranch { states: StateFilter::Open, base_repo_only: true, scan: 200 };
        let found = pr_for_branch(&api, &RepoSlug::new("o", "r"), "main", how).await.unwrap();
        assert_eq!(found.map(|pr| pr.number.get()), Some(3));
    }

    /// The scan keeps only the branch's pull requests, and with `base_repo_only` only those
    /// whose head is in the base repository.
    #[tokio::test]
    async fn a_forks_pull_request_counts_only_when_forks_are_allowed() {
        use crate::cmd::support::testing;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", |c| {
            testing::paged(
                c,
                r#"[{"number":9,"state":"open","base":{"repo_id":1},"head":{"ref":"main","label":"main","repo_id":2,"repo":{"id":2}}},
                    {"number":3,"state":"open","base":{"repo_id":1},"head":{"ref":"main","label":"main","repo_id":1,"repo":{"id":1}}},
                    {"number":5,"state":"open","base":{"repo_id":1},"head":{"ref":"other","label":"other","repo_id":1,"repo":{"id":1}}}]"#,
            )
        });
        let api = testing::api(std::sync::Arc::new(fake));
        let slug = RepoSlug::new("o", "r");
        let how = PrForBranch { states: StateFilter::Open, base_repo_only: true, scan: 200 };
        let found = pr_for_branch(&api, &slug, "main", how).await.unwrap();
        assert_eq!(found.unwrap().number.get(), 3);
        let how = PrForBranch { base_repo_only: false, ..how };
        let found = pr_for_branch(&api, &slug, "main", how).await.unwrap();
        assert_eq!(found.unwrap().number.get(), 9);
        let found = pr_for_branch(&api, &slug, "gone", how).await.unwrap();
        assert!(found.is_none());
    }

    // -------------------------------------------------------------- the commit you are on

    use gitea_core::context::git::{FakeGit, GitOutput};

    const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";

    fn sha() -> CommitSha {
        SHA.parse().expect("a whole commit id")
    }

    #[test]
    fn here_outside_a_checkout_is_a_usage_error_naming_the_positional() {
        let err = here(&FakeGit::not_a_repo(), "a [TARGET]").unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("[TARGET]"), "{err}");
    }

    #[test]
    fn here_on_a_detached_head_is_the_local_commit() {
        let git =
            FakeGit::repo().with_response(GitOutput::success().with_stdout(format!("{SHA}\n")));
        assert_eq!(here(&git, "x").unwrap(), Here::Detached(sha()));
        let git = FakeGit::repo().with_branch("main");
        assert_eq!(here(&git, "x").unwrap(), Here::Branch("main".into()));
    }

    /// An unborn HEAD names no commit, and a detached one there is refused naming what to pass.
    #[test]
    fn a_head_with_no_commit_has_no_local_head() {
        let git = FakeGit::repo().with_response(GitOutput::failure(128, "unknown revision"));
        assert_eq!(local_head(&git), None);
        let err = here(&git, "a [TARGET]").unwrap_err();
        assert!(err.to_string().contains("detached"), "{err}");
    }

    /// Only the checkout's own repository may use its branch and objects.
    #[test]
    fn only_a_repository_inferred_from_the_checkout_is_the_checkouts() {
        assert!(!from_checkout(&RepoSource::Flag));
        assert!(!from_checkout(&RepoSource::Env { var: "GEA_REPO".to_owned() }));
        assert!(from_checkout(&RepoSource::Remote { remote: "origin".into(), score: 3 }));
    }

    #[tokio::test]
    async fn a_branch_tip_is_the_servers_and_a_missing_branch_is_not_found() {
        use crate::cmd::support::testing::{self, on};
        use gitea_core::http::transport::Canned;
        let fake = std::sync::Arc::new(on(
            on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/branches/main",
                Canned::json(200, format!(r#"{{"name":"main","commit":{{"id":"{SHA}"}}}}"#)),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/nope",
            Canned::json(
                404,
                r#"{"message":"branch does not exist","url":"https://git.example.org/api/swagger"}"#,
            ),
        ));
        let api = testing::api(fake);
        let slug = RepoSlug::new("o", "r");
        assert_eq!(branch_tip(&api, &slug, "main").await.unwrap(), sha());
        let err = branch_tip(&api, &slug, "nope").await.unwrap_err();
        assert_eq!(err.exit_code(), 5);
        assert!(err.answered_not_found() && err.to_string().contains("branch nope"), "{err}");
    }

    /// A title several milestones share is sent as their ids, unless an id is another
    /// milestone's title, which Gitea would take instead.
    #[test]
    fn a_shared_title_is_sent_as_its_milestones_ids() {
        let of = |v: serde_json::Value| -> Vec<Milestone> { serde_json::from_value(v).unwrap() };
        let slug = RepoSlug::new("o", "r");
        let all = of(serde_json::json!([
            {"id": 7, "title": "v1"}, {"id": 8, "title": "v2"}, {"id": 9, "title": "v1"},
        ]));
        assert_eq!(titled(&all, "v1", &slug).unwrap(), ["7", "9"]);
        assert_eq!(titled(&all, "v2", &slug).unwrap(), ["v2"]);
        // Bug this prevents: titles that differ in case alone taken as two, where MySQL takes
        // one of them for either.
        let cased = of(serde_json::json!([{"id": 7, "title": "v1"}, {"id": 8, "title": "V1"}]));
        assert_eq!(titled(&cased, "v1", &slug).unwrap(), ["7"]);
        assert_eq!(titled(&cased, "V1", &slug).unwrap(), ["8"]);
        // Bug this prevents: the milestones of another case sent with the one typed exactly,
        // so an exact title listed another's issues too. Only without an exact one are they all.
        let twice = of(serde_json::json!([
            {"id": 7, "title": "v1"}, {"id": 8, "title": "V1"}, {"id": 9, "title": "v1"},
        ]));
        assert_eq!(titled(&twice, "v1", &slug).unwrap(), ["7", "9"]);
        let all = of(serde_json::json!([
            {"id": 7, "title": "v1"}, {"id": 9, "title": "v1"}, {"id": 10, "title": "9"},
        ]));
        let e = titled(&all, "v1", &slug).expect_err("an id is a title");
        assert_eq!(e.exit_code(), 2, "{e}");
        // Bug this prevents: one milestone titled exactly so refused because its id is another's
        // title, where its title, typed exactly, finds it (on MySQL, maybe its twin in case).
        let one = of(serde_json::json!([
            {"id": 7, "title": "v1"}, {"id": 8, "title": "V1"}, {"id": 12, "title": "7"},
        ]));
        assert_eq!(titled(&one, "v1", &slug).unwrap(), ["v1"]);
    }
}
