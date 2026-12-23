//! `gea pr close`, `reopen`, `ready`, `comment` and `edit`.
//!
//! # `ready` is a title edit
//!
//! Gitea has no draft field and no `ready` endpoint — a pull request is a draft when its title
//! carries a work-in-progress prefix (`WIP:` by default). So `gea pr ready` reads the title, strips
//! the prefix, and PATCHes it back, and `--undo` puts it on. Both are one call and would be a
//! two-step guessing game by hand, which is exactly what a porcelain command is for.
//!
//! # `edit` builds its own body, and mutates rather than replaces
//!
//! Two reasons, and both are load-bearing:
//!
//! 1. [`gitea_model::EditPullRequestOption`] cannot express an absent field — the same defect
//!    documented at length in [`crate::cmd::repo::edit`]. Worse here than there, because its
//!    `labels: Vec<i64>` serialises to `[]`, and Gitea reads a present-but-empty label list as
//!    "remove every label".
//! 2. `--add-label`/`--remove-label` rather than `--label`, because the API replaces the whole set.
//!    An edit with replace-semantics silently discards labels somebody else added between your read
//!    and your write. The labels are not in the `PATCH` at all: they go through the issue label
//!    routes, as `issue edit`'s do (`shared::side_writes`), because a whole set keeps one
//!    label per exclusive scope by name order rather than the one added.

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_core::types::RepoSlug;
use gitea_core::{Error, Result, http::Request, http::encode};
use gitea_model::{CreateIssueCommentOption, PullRequest};
use serde_json::{Map, Value};

use super::common;
use super::reviewers::Ask;
use crate::args::{OpenClosed, PrSelector, Principal, Switch, UserArg, resolve_users};
use crate::cmd::issue::meta::{self, DeadlineEdit, DependsEdit, ProjectsEdit};
use crate::cmd::issue::{attachment, comment, lock, shared, timeline};
use crate::cmd::support::follow_ups::{self, FollowUps};
use crate::cmd::support::resolve::IdFallback;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, BodyOpts, Compare, Emit, SetEdit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

// ------------------------------------------------------------------------------- close and reopen

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Close pull requests without merging.

Use -c/--comment to add a comment before closing. Every pull request named is
found before any is closed; with none named, the branch you are on picks it.

  gea pr close
  gea pr close 42 -c 'superseded by #45'
  gea pr close 42 43 -d")]
pub struct CloseArgs {
    /// Pull request numbers, URLs, or branches. Defaults to the branch you are on
    #[arg(value_name = "PR", num_args = 0..)]
    pub prs: Vec<PrSelector>,

    /// Leave this comment before closing
    #[arg(short = 'c', long, value_name = "TEXT")]
    pub comment: Option<String>,

    /// Delete the head branch as well
    #[arg(short = 'd', long)]
    pub delete_branch: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Reopen closed pull requests.

Merged pull requests cannot be reopened. Every pull request named is found
before any is reopened; with none named, the branch you are on picks it.

  gea pr reopen 42
  gea pr reopen 42 43")]
pub struct ReopenArgs {
    /// Pull request numbers, URLs, or branches. Defaults to the branch you are on
    #[arg(value_name = "PR", num_args = 0..)]
    pub prs: Vec<PrSelector>,
}

pub async fn run_close(rt: &Runtime, globals: &GlobalOpts, args: &CloseArgs) -> Result<()> {
    let api = support::api(rt);
    let plan = Plan::resolve(
        &Named::each(&args.prs),
        async |named: &Named<'_>| {
            let found = common::find(rt, globals, &api, named.0).await?;
            if found.pr.merged {
                return Err(usage(format!(
                    "#{} is merged, so there is nothing to close",
                    found.pr.number
                )));
            }
            Ok(found)
        },
        |found| found.pr.id,
    )
    .await?;
    // What the other repositories were found to hold, by repository and branch: two pull
    // requests from one branch walk its network once.
    let mut walked = Walked::default();
    plan.run(async |found| {
        // Already closed: neither the comment, which would explain a close that is not happening
        // now, nor the `PATCH` is sent. Said, as `issue close` says it, and counted as done.
        // `-d` still deletes the head branch, but only one still as the pull request left it.
        let was_closed = already(rt, &found.pr, OpenClosed::Closed);
        if was_closed && args.comment.is_some() {
            support::note(rt.term(), "the -c comment was not posted: there is no close to explain");
        }
        if !was_closed {
            // The comment goes first, so a failure to close does not leave an explanation for
            // something still open, and the explanation is never lost to a failed close.
            if let Some(text) = &args.comment {
                let body = CreateIssueCommentOption { body: text.clone() };
                api.issue()
                    .create_comment(&found.slug.owner, &found.slug.name, found.index(), &body)
                    .await?;
            }
            let state = serde_json::json!({ "state": "closed" });
            patch(rt, &found.slug, found.index(), state).await?;
            support::note(rt.term(), &format!("Closed #{}", found.pr.number));
        }

        if args.delete_branch {
            let since = if was_closed { Since::ClosedBefore } else { Since::JustClosed };
            delete_head_branch(rt, &api, &found.slug, &found.pr, (since, &mut walked)).await?;
        }
        Ok(())
    })
    .await
}

pub async fn run_reopen(rt: &Runtime, globals: &GlobalOpts, args: &ReopenArgs) -> Result<()> {
    let api = support::api(rt);
    let plan = Plan::resolve(
        &Named::each(&args.prs),
        async |named: &Named<'_>| {
            let found = common::find(rt, globals, &api, named.0).await?;
            if found.pr.merged {
                return Err(usage(format!(
                    "#{} was merged, and a merged pull request cannot be reopened; open a new one",
                    found.pr.number
                )));
            }
            Ok(found)
        },
        |found| found.pr.id,
    )
    .await?;
    plan.run(async |found| {
        if already(rt, &found.pr, OpenClosed::Open) {
            return Ok(());
        }
        patch(rt, &found.slug, found.index(), serde_json::json!({ "state": "open" })).await?;
        support::note(rt.term(), &format!("Reopened #{}", found.pr.number));
        Ok(())
    })
    .await
}

/// Whether `pr` is in `state` already, said beside the other notes when it is: `#9 is already
/// closed`.
fn already(rt: &Runtime, pr: &PullRequest, state: OpenClosed) -> bool {
    let here = OpenClosed::try_from(&pr.state).ok() == Some(state);
    if here {
        support::note(rt.term(), &format!("#{} is already {state}", pr.number));
    }
    here
}

// ---------------------------------------------------------------------- lock, unlock, timeline

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Lock the conversation on a pull request, so only collaborators can comment.

The reason is shown on the pull request: too-heated, off-topic, resolved, spam,
or your own words.

  gea pr lock 42 -r resolved")]
pub struct LockArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub reason: lock::ReasonArg,
}

#[derive(Debug, ClapArgs)]
pub struct UnlockArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show what happened on a pull request, oldest first: comments, reviews, pushes,
labels, state changes and references.

  gea pr timeline 42 --since 7d")]
pub struct TimelineArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub opts: timeline::TimelineOpts,
}

/// `pr lock` and `pr unlock`: the issue lock, on the pull request's issue.
pub async fn run_lock(
    rt: &Runtime,
    globals: &GlobalOpts,
    pr: Option<&PrSelector>,
    change: lock::Change<'_>,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, pr).await?;
    let issue = shared::get_issue(&api, &found.slug, found.pr.number).await?;
    let outcome = lock::apply(&api, &found.slug, issue, change).await?;
    let (done, state) = match change {
        lock::Change::Lock(_) => ("Locked", "locked"),
        lock::Change::Unlock => ("Unlocked", "unlocked"),
    };
    emit.one_text(&outcome, |_| outcome.line("pull request", done, state))
}

/// `pr timeline`: the issue timeline, on the pull request's number.
pub async fn run_timeline(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &TimelineArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    timeline::run(&api, &found.slug, found.pr.number, &args.opts, globals, emit).await
}

/// A pull request as the user named it, for a failure report: the selector they typed, or the
/// current branch's when they typed none.
struct Named<'a>(Option<&'a PrSelector>);

impl<'a> Named<'a> {
    /// Each pull request typed, or the current branch's alone when none was.
    fn each(prs: &'a [PrSelector]) -> Vec<Self> {
        if prs.is_empty() {
            vec![Named(None)]
        } else {
            prs.iter().map(|p| Named(Some(p))).collect()
        }
    }
}

impl std::fmt::Display for Named<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(selector) => selector.fmt(f),
            None => f.write_str("the current branch's pull request"),
        }
    }
}

/// When the pull request whose head branch `-d` deletes was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Since {
    /// By this command, so the branch is still where the pull request left it.
    JustClosed,
    /// Before this command: the branch may have moved on since.
    ClosedBefore,
}

/// Delete the head branch on the server after closing. Best-effort and quiet: a branch kept is
/// a note, as is a delete that failed. A delete a dry run withheld is returned, as every
/// withheld write is the command's answer.
///
/// An AGit pull request has no branch, and a fork's branch is not ours to delete, so both are
/// skipped with a note rather than producing a 403 that looks like a failure of the close. A
/// branch another open pull request uses, as head or as base, is kept: Gitea closes a pull
/// request whose base branch is deleted, and so is one an open pull request into another
/// repository comes from ([`pulls_from`]), which Gitea closes too. One
/// closed earlier ([`Since::ClosedBefore`]) is kept too
/// when it has moved past `refs/pull/N/head`, which Gitea leaves where the pull request was
/// (its `head.sha` follows the branch while it exists).
///
/// The minimal form of the checks `gea pr clean` makes before deleting a head branch
/// ([`super::cleanup::inspect_remote_head`]), reading the same [`super::cleanup::frozen_head`].
async fn delete_head_branch(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    pr: &PullRequest,
    (since, walked): (Since, &mut Walked),
) -> Result<()> {
    if common::is_agit(pr) {
        support::note(rt.term(), "no head branch to delete: this pull request arrived over AGit");
        return Ok(());
    }
    let Some(head) = pr.head.as_ref() else { return Ok(()) };
    // Gitea points the head at the pull request's own ref once its branch is deleted.
    if head.r#ref.starts_with("refs/pull/") {
        support::note(rt.term(), "its head branch is already deleted");
        return Ok(());
    }
    if !super::common::head_is_base(slug, pr) {
        support::note(rt.term(), "the head branch is in another repository, so it was left alone");
        return Ok(());
    }
    let branch = &head.r#ref;
    let (kept, notes) = kept(api, slug, pr, branch, (since, walked)).await;
    if let Some(notes) = &notes {
        notes.tell(rt.is_debug(), |line| support::note(rt.term(), line));
    }
    let said = match kept {
        Some(why) => why,
        None => match api.repo().delete_branch(&slug.owner, &slug.name, branch).await {
            Ok(()) => format!("deleted branch {branch}"),
            Err(e) if gitea_core::dry_run::withheld(&e) => return Err(e),
            Err(e) => format!("could not delete branch {branch}: {e}"),
        },
    };
    support::note(rt.term(), &crate::output::table::defang_line(&said));
    Ok(())
}

/// Why `branch`, the head of `pr`, is not to be deleted, said as a note (`None` to delete it),
/// and what [`pulls_from`] did not look into, to say once. It is kept when its tip cannot be
/// read, when it has moved past a pull request closed earlier, and when
/// [`super::cleanup::used_by`] finds another open pull request using it (here, or in another
/// repository it comes from) or cannot tell: this repository's open pull requests, a parent, or
/// a parent's open pull requests unread. A sibling that cannot be read, or forks too many to
/// read, are notes only: `-d` is a convenience, a lost branch is not, but a popular upstream
/// must still have one.
async fn kept(
    api: &Api,
    slug: &RepoSlug,
    pr: &PullRequest,
    branch: &str,
    (since, walked): (Since, &mut Walked),
) -> (Option<String>, Option<Notes>) {
    if let Some(why) = kept_here(api, slug, pr, branch, since).await {
        return (Some(why), None);
    }
    // Walked already for another pull request from this branch: its network, refreshed.
    let key = format!("{}\0{branch}", slug.to_string().to_lowercase());
    let network = walked.0.entry(key).or_default();
    let used = super::cleanup::used_by(api, slug, branch, Some(pr), network).await;
    let notes = network.untold();
    let why = match used {
        Ok(used) => in_use(branch, &used),
        Err(unchecked) => Some(unchecked.kept(branch)),
    };
    (why, notes)
}

/// The note for `branch` kept for the open pull requests `used` uses it, or `None` when none
/// does. The pull request being closed, found open again, is not another user.
fn in_use(branch: &str, used: &[super::cleanup::UsedBy]) -> Option<String> {
    use super::cleanup::Use;
    let here: Vec<String> = used
        .iter()
        .filter(|u| u.repo.is_none() && u.how != Use::Reopened)
        .map(|u| format!("#{}", u.number))
        .collect();
    let there: Vec<String> = used
        .iter()
        .filter_map(|u| u.repo.as_ref().map(|repo| format!("{repo}#{}", u.number)))
        .collect();
    let mut said = Vec::new();
    if !here.is_empty() {
        said.push(format!("open pull request {} still uses it", here.join(", ")));
    }
    if !there.is_empty() {
        said.push(format!("open pull request {} comes from it", there.join(", ")));
    }
    (!said.is_empty()).then(|| format!("kept branch {branch}: {}", said.join(", and ")))
}

/// What `pr close -d` found of the fork network of each repository and branch it has looked
/// at in this run, so the walk is made once.
#[derive(Debug, Default)]
struct Walked(std::collections::BTreeMap<String, super::cleanup::Network>);

/// Why `branch` is kept for its own state: its tip unreadable, or moved past the pull request
/// closed earlier.
async fn kept_here(
    api: &Api,
    slug: &RepoSlug,
    pr: &PullRequest,
    branch: &str,
    since: Since,
) -> Option<String> {
    let (o, r) = (&slug.owner, &slug.name);
    let tip = match api.repo().get_branch(o, r, branch).await {
        Ok(found) => match found.commit {
            Some(commit) => commit.id,
            None => return Some(format!("kept branch {branch}: its tip could not be read")),
        },
        Err(e) if e.not_found().is_some() => {
            return Some(format!("branch {branch} is already deleted"));
        }
        Err(e) => return Some(format!("kept branch {branch}: it could not be read ({e})")),
    };
    if since == Since::ClosedBefore {
        let name = format!("refs/pull/{}/head", pr.number);
        let frozen = match super::cleanup::frozen_head(api, slug, pr.number).await {
            Ok(frozen) => frozen,
            Err(e) => return Some(format!("kept branch {branch}: {name} could not be read ({e})")),
        };
        let Some(frozen) = frozen else {
            return Some(format!("kept branch {branch}: {name} is not there to compare with"));
        };
        if tip != frozen {
            let now: String = tip.chars().take(7).collect();
            return Some(format!(
                "kept branch {branch}: it has moved past the pull request (now at {now})"
            ));
        }
    }
    None
}

/// How far up a fork's parents [`pulls_from`] climbs, and how many repositories' forks it
/// reads (a listing longer than this is not read through, and is said in a note instead).
pub(super) const NETWORK_DEPTH: usize = 8;
pub(super) const NETWORK_REPOS: usize = 30;
/// How many repositories' open pull requests [`pulls_from`] reads at once.
const PARALLEL_READS: usize = 4;

/// The open pull requests in other repositories whose head is `branch` of `slug`, what keeps
/// the branch without one being found, and the notes about what was not looked into.
#[derive(Debug, Default)]
pub(super) struct Elsewhere {
    /// Each with the repository (`owner/name`) it was listed in.
    pub from: Vec<PullElsewhere>,
    /// A parent that could not be read, or whose open pull requests could not be (not a `404`):
    /// the likely place for a pull request from the branch, so it keeps the branch. What failed,
    /// and the error.
    pub unread_parent: Option<(String, String)>,
    /// What was not looked into, to say once.
    pub notes: Notes,
    /// The parents read, up to the root: the places [`refresh_parents`] reads again.
    pub parents: Vec<RepoSlug>,
    /// The repository whose branch it is, as its own read named it (by id, so a pull request
    /// from it is found under a name it was renamed to); named by `slug` alone when unread.
    pub this: gitea_model::Repository,
}

/// An open pull request in another repository whose head is the branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PullElsewhere {
    /// The repository it was listed in, as named there.
    pub repo: RepoSlug,
    pub number: gitea_core::types::ids::IssueIndex,
    /// Its id across the server, which says it is one pull request whichever name its
    /// repository was reached by.
    pub id: gitea_core::types::ids::PullRequestId,
}

/// What [`pulls_from`] did not look into, said as notes: they keep nothing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Notes {
    /// What else could not be looked into (a sibling fork, a list of forks too long to read in
    /// a fork), for a note; it does not keep the branch.
    pub note: Option<String>,
    /// The same for a repository that is no fork, whose forks are the only place a pull request
    /// from it into another repository can be, and rarely is: said under `--debug` only, as it
    /// would be on every delete in a popular repository.
    pub debug_note: Option<String>,
}

impl Notes {
    /// Say the notes: [`Notes::note`] with `say`, and [`Notes::debug_note`] with `say` too when
    /// `debug`.
    pub fn tell(&self, debug: bool, say: impl Fn(&str)) {
        if let Some(note) = &self.note {
            say(&crate::output::table::defang_line(note));
        }
        if debug && let Some(note) = &self.debug_note {
            say(&crate::output::table::defang_line(&format!("debug: {note}")));
        }
    }
}

/// The open pull requests of `place` whose head is `branch` of `slug`, each by `place` and
/// number. A `404` (pull requests switched off, the repository out of sight) is none.
async fn from_branch(
    api: &Api,
    this: &gitea_model::Repository,
    branch: &str,
    place: &RepoSlug,
) -> Result<Vec<PullElsewhere>> {
    Ok(heads_from(&open_in(api, place).await?, this, branch, place))
}

/// The open pull requests of `place`. A `404` (pull requests switched off, the repository out
/// of sight) is none.
async fn open_in(api: &Api, place: &RepoSlug) -> Result<Vec<PullRequest>> {
    use futures::TryStreamExt;

    let query = gitea_client::query::RepoListPullRequestsQuery::default()
        .with_state(crate::args::StateFilter::Open.as_query());
    let listed = api.repo().list_pull_requests(&place.owner, &place.name, &query);
    match listed.try_collect().await {
        Ok(open) => Ok(open),
        // Gitea's own 404 (pull requests switched off, the repository out of sight) is none; a
        // route's (a proxy's page) says nothing, and is the error.
        Err(e)
            if matches!(
                e.not_found(),
                Some(
                    gitea_core::error::NotFound::Object
                        | gitea_core::error::NotFound::Unprobed
                        | gitea_core::error::NotFound::Repository
                )
            ) =>
        {
            Ok(Vec::new())
        }
        Err(e) => Err(e),
    }
}

/// Those of `open`, the open pull requests of `place`, whose head is `branch` of `this`.
fn heads_from(
    open: &[PullRequest],
    this: &gitea_model::Repository,
    branch: &str,
    place: &RepoSlug,
) -> Vec<PullElsewhere> {
    open.iter()
        .filter(|pr| {
            // A head that says too little to tell whose it is counts: deleting the branch under
            // it would close it.
            pr.head.as_ref().is_some_and(|h| h.r#ref == branch)
                && super::common::head_from(pr, this).unwrap_or(true)
        })
        .map(|pr| PullElsewhere { repo: place.clone(), number: pr.number, id: pr.id })
        .collect()
}

/// `known`, what [`pulls_from`] found a while ago, with the parents' open pull requests read
/// again (where a pull request from the branch is likely to have been opened meanwhile), and
/// those of each other repository a pull request from it was found in (which may have been
/// closed since). A sibling that cannot be read again keeps what was found there. When a
/// parent, or `slug` itself, could not be read then, the walk is made again: what it would have
/// found is not known.
pub(super) async fn refresh_parents(
    api: &Api,
    slug: &RepoSlug,
    branch: &str,
    mut known: Elsewhere,
) -> Elsewhere {
    if known.unread_parent.is_some() {
        return pulls_from(api, slug, branch).await;
    }
    let parents = known.parents.clone();
    let was = std::mem::take(&mut known.from);
    let mut places = parents.clone();
    for found in &was {
        if places.iter().all(|p| !p.same_repo(&found.repo)) {
            places.push(found.repo.clone());
        }
    }
    use futures::StreamExt;
    let this = &known.this;
    let read: Vec<(&RepoSlug, Result<_>)> = futures::stream::iter(&places)
        .map(|place| async move { (place, from_branch(api, this, branch, place).await) })
        .buffered(PARALLEL_READS)
        .collect()
        .await;
    for (place, found) in read {
        match found {
            Ok(found) => known.from.extend(found),
            Err(e) if parents.iter().any(|p| p.same_repo(place)) => {
                let what = format!("the open pull requests of {place} could not be read");
                known.unread_parent.get_or_insert((what, e.to_string()));
            }
            // A sibling unread: what was found there still keeps the branch.
            Err(_) => known.from.extend(was.iter().filter(|f| f.repo.same_repo(place)).cloned()),
        }
    }
    known
}

/// Keep `what`, a place not looked into, for the note (`unread`) in a fork, and for the
/// `--debug` one (`quiet`) in a repository that is no fork.
fn unread_here(unread: &mut Vec<String>, quiet: &mut Vec<String>, is_fork: bool, what: String) {
    if is_fork { unread.push(what) } else { quiet.push(what) }
}

/// The open pull requests outside `slug` that come from its `branch`, which Gitea closes when
/// the branch is deleted (`AdjustPullsCausedByBranchDeleted`: every open pull request whose head
/// repository is this one and head branch this one, whatever its base).
///
/// No route asks for pull requests by their head repository, so the places such a pull request
/// can be are read: every parent of `slug` up to the root (a fork's pull request goes to its
/// parent: the case that matters), and the forks of each of those and of `slug` itself (a sibling
/// or a fork of this one, which Gitea allows as a base but which is rare). A pull request found
/// keeps the branch, and so does a parent, or its open pull requests, that could not be read
/// ([`Elsewhere::unread_parent`]). What else could not be looked into is a note and keeps
/// nothing: a sibling that could not be read, a list of forks longer than [`NETWORK_REPOS`] (an
/// upstream with hundreds of forks would otherwise never have a branch deleted), a lineage
/// deeper than [`NETWORK_DEPTH`]. A `404` (a parent the token cannot see, a fork with pull
/// requests switched off) is no pull request, and no note.
pub(super) async fn pulls_from(api: &Api, slug: &RepoSlug, branch: &str) -> Elsewhere {
    walk(api, slug).await.for_branch(branch)
}

/// `slug`'s fork network as [`pulls_from`] reads it, for any branch: its lineage, and the open
/// pull requests of each place a pull request from one of its branches can be.
#[derive(Debug)]
pub(super) struct Walk {
    this: gitea_model::Repository,
    parents: Vec<RepoSlug>,
    /// Each place, in the order asked, with its open pull requests or why they could not be read.
    read: Vec<(RepoSlug, std::result::Result<Vec<PullRequest>, String>)>,
    /// `slug` or a parent unread, or a parent that could not be named: what, and why.
    unread_parent: Option<(String, String)>,
    /// What else was not looked into ([`unread_here`]), but each place's open pull requests.
    unread: Vec<String>,
    quiet: Vec<String>,
    is_fork: bool,
}

/// Walk `slug`'s fork network once, for [`Walk::for_branch`] to answer for each of its
/// branches: what [`pulls_from`] does for one.
pub(super) async fn walk(api: &Api, slug: &RepoSlug) -> Walk {
    use futures::{StreamExt, TryStreamExt};

    // Any 404: of a repository (the parent out of sight), or of a route (pull requests off).
    // Gitea's own 404, of the object asked for (a parent out of sight, a fork with pull requests
    // switched off). Not a route's (an HTML page from a proxy): that says nothing, and a parent
    // answered so is one unread, which keeps the branch.
    let gone = |e: &gitea_core::Error| {
        use gitea_core::error::NotFound;
        matches!(e.not_found(), Some(NotFound::Object | NotFound::Unprobed | NotFound::Repository))
    };
    let mut out = Elsewhere {
        this: gitea_model::Repository { full_name: slug.to_string(), ..Default::default() },
        ..Elsewhere::default()
    };
    let mut unread: Vec<String> = Vec::new();
    // What could not be looked into in a repository that is no fork: its forks are the only
    // place a pull request from it into another can be, and rarely is, so said under `--debug`.
    let mut quiet: Vec<String> = Vec::new();
    // Up: each parent read in turn, for its own parent.
    let mut lineage: Vec<(RepoSlug, i64)> = Vec::new();
    // Whether `slug` is a fork, as its own read says: its parent may be out of sight.
    let mut is_fork = false;
    let mut next = Some(slug.clone());
    while let Some(repo) = next.take() {
        if lineage.len() > NETWORK_DEPTH {
            unread.push(format!("the parents of {repo}, more than {NETWORK_DEPTH} forks up"));
            break;
        }
        match api.repo().get(&repo.owner, &repo.name).await {
            Ok(read) => {
                if lineage.is_empty() {
                    is_fork = read.fork || read.parent.is_some();
                    out.this = read.clone();
                }
                next = match read.parent {
                    Some(parent) => match parent.full_name.parse::<RepoSlug>() {
                        Ok(parent) => Some(parent),
                        // A parent that cannot be named cannot be read: kept, as one unread.
                        Err(_) => {
                            let what = format!("the parent of {repo} could not be named");
                            let e = usage(format!(
                                "its parent {} is not owner/name",
                                crate::output::table::defang_quoted(&parent.full_name)
                            ));
                            out.unread_parent.get_or_insert((what, e.to_string()));
                            None
                        }
                    },
                    None => None,
                };
                lineage.push((repo, read.forks_count));
            }
            // A parent this token cannot see: nothing of it, or above it, can be read.
            Err(e) if gone(&e) => {}
            Err(e) => {
                let what = format!("{repo} could not be read");
                out.unread_parent.get_or_insert((what, e.to_string()));
            }
        }
    }
    // Where to look: the parents, then the forks of each repository of the lineage.
    let parents: Vec<RepoSlug> = lineage.iter().skip(1).map(|(s, _)| s.clone()).collect();
    let mut places: Vec<RepoSlug> = parents.clone();
    for (repo, forks_count) in &lineage {
        if *forks_count == 0 {
            continue;
        }
        let q = gitea_client::query::ListForksQuery::default();
        let listed = api.repo().list_forks(&repo.owner, &repo.name, &q);
        let forks: Vec<gitea_model::Repository> = match listed
            .take(NETWORK_REPOS + 1)
            .try_collect()
            .await
        {
            Ok(forks) => forks,
            Err(e) if gone(&e) => Vec::new(),
            Err(e) => {
                unread_here(&mut unread, &mut quiet, is_fork, format!("the forks of {repo} ({e})"));
                continue;
            }
        };
        if forks.len() > NETWORK_REPOS {
            // Its count can lag behind the list: what was listed is what is said.
            let said = format!("the more than {NETWORK_REPOS} forks of {repo}");
            unread_here(&mut unread, &mut quiet, is_fork, said);
            continue;
        }
        for fork in forks {
            let itself = fork.id.get() > 0 && fork.id == out.this.id;
            let Ok(fork) = fork.full_name.parse::<RepoSlug>() else { continue };
            if !itself && !fork.same_repo(slug) && places.iter().all(|p| !p.same_repo(&fork)) {
                places.push(fork);
            }
        }
    }
    // Read a few at a time, each answer kept beside its place, and taken in the order asked.
    let mut read: Vec<(usize, RepoSlug, Result<_>)> =
        futures::stream::iter(places.into_iter().enumerate())
            .map(|(i, place)| async move {
                let found = open_in(api, &place).await;
                (i, place, found)
            })
            .buffer_unordered(PARALLEL_READS)
            .collect()
            .await;
    read.sort_by_key(|(i, ..)| *i);
    Walk {
        this: out.this,
        parents,
        read: read
            .into_iter()
            .map(|(_, place, found)| (place, found.map_err(|e| e.to_string())))
            .collect(),
        unread_parent: out.unread_parent,
        unread,
        quiet,
        is_fork,
    }
}

impl Walk {
    /// Whether `slug` or a parent, or a parent's open pull requests, could not be read: what
    /// keeps every branch, and is worth reading again.
    pub(super) fn left_a_parent_unread(&self) -> bool {
        self.unread_parent.is_some()
            || self.read.iter().any(|(place, found)| {
                found.is_err() && self.parents.iter().any(|p| p.same_repo(place))
            })
    }

    /// What [`pulls_from`] finds for `branch`: the open pull requests from it, and the notes
    /// about what was not looked into, naming it.
    pub(super) fn for_branch(&self, branch: &str) -> Elsewhere {
        let mut out = self.for_branch_quietly(branch);
        out.notes = self.notes(&format!("branch {branch}"), "which deleting it would close");
        out
    }

    /// [`Walk::for_branch`], without the notes: for a branch after the first of one command,
    /// whose notes are said already ([`Walk::notes`]).
    pub(super) fn for_branch_quietly(&self, branch: &str) -> Elsewhere {
        let mut out = Elsewhere {
            this: self.this.clone(),
            parents: self.parents.clone(),
            unread_parent: self.unread_parent.clone(),
            ..Elsewhere::default()
        };
        for (place, found) in &self.read {
            match found {
                Ok(open) => out.from.extend(heads_from(open, &self.this, branch, place)),
                Err(e) if self.parents.iter().any(|p| p.same_repo(place)) => {
                    let what = format!("the open pull requests of {place} could not be read");
                    out.unread_parent.get_or_insert((what, e.clone()));
                }
                // A sibling unread: a note ([`Walk::notes`]).
                Err(_) => {}
            }
        }
        out
    }

    /// The notes about what was not looked into for an open pull request from `what` (`branch
    /// x`, or the branches one command looked for), and `closes`, what that pull request is to
    /// the branch: "which deleting it would close".
    pub(super) fn notes(&self, what: &str, closes: &str) -> Notes {
        let (unread, quiet) = self.not_looked_into();
        notes_of(what, closes, &unread, &quiet)
    }

    /// What was not looked into: for the note, and for the `--debug` one.
    pub(super) fn not_looked_into(&self) -> (Vec<String>, Vec<String>) {
        let mut unread = self.unread.clone();
        let mut quiet = self.quiet.clone();
        for (place, found) in &self.read {
            if let Err(e) = found
                && !self.parents.iter().any(|p| p.same_repo(place))
            {
                let said = format!("the open pull requests of {place} ({e})");
                unread_here(&mut unread, &mut quiet, self.is_fork, said);
            }
        }
        (unread, quiet)
    }
}

/// The notes about `unread` and `quiet` ([`Walk::not_looked_into`]) for an open pull request
/// from `what`, `closes` saying what that pull request is to the branch.
pub(super) fn notes_of(what: &str, closes: &str, unread: &[String], quiet: &[String]) -> Notes {
    Notes {
        debug_note: (!quiet.is_empty()).then(|| {
            format!("not looked into for an open pull request from {what}: {}", quiet.join("; "))
        }),
        note: (!unread.is_empty()).then(|| {
            format!(
                "not looked into for an open pull request from {what}, {closes}: {}",
                unread.join("; ")
            )
        }),
    }
}

// ------------------------------------------------------------------------------------------ ready

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Mark a pull request as ready for review.

Removes the work-in-progress title prefix. --undo restores it.

  gea pr ready
  gea pr ready 42 --undo")]
pub struct ReadyArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Mark it as a draft again instead
    #[arg(long)]
    pub undo: bool,
}

pub async fn run_ready(rt: &Runtime, globals: &GlobalOpts, args: &ReadyArgs) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let title = if args.undo {
        common::add_wip(&found.pr.title)
    } else {
        common::strip_wip(&found.pr.title)
    };
    if title == found.pr.title {
        support::note(
            rt.term(),
            &format!(
                "#{} is already {}",
                found.pr.number,
                if args.undo { "a draft" } else { "ready for review" }
            ),
        );
        return Ok(());
    }
    patch(rt, &found.slug, found.index(), serde_json::json!({ "title": title })).await?;
    support::note(
        rt.term(),
        &format!(
            "#{} is now {}",
            found.pr.number,
            if args.undo { "a draft" } else { "ready for review" }
        ),
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------- comment

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Add a comment to a pull request, or edit or delete one.

Use -b for text, -F for a file (- for stdin), or -e to open an editor.
--edit-last and --delete-last act on your own newest comment; --edit and
--delete take a comment id.

  gea pr comment -b 'rebased onto main'
  gea pr comment 42 -F notes.md
  gea pr comment 42 -e
  gea pr comment 42 --edit-last -b 'rebased onto main, again'
  gea pr comment 42 --delete 1234 --yes")]
pub struct CommentArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub body: comment::CommentBody,

    #[command(flatten)]
    pub mode: comment::CommentMode,

    #[command(flatten)]
    pub attach: attachment::AttachArg,
}

pub async fn run_comment(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &CommentArgs,
    emit: &mut Emit,
) -> Result<()> {
    // Refused before the pull request is looked up: a deletion given text is a typo, not a
    // question for the server.
    args.mode.validate(&args.body, &args.attach)?;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let carried = follow_ups::carried(rt, globals, &found.slug);
    let on = comment::On {
        slug: &found.slug,
        index: found.pr.number,
        thread: comment::Thread::PullRequest,
        carried: &carried,
    };
    comment::run(rt, &api, on, &args.mode, &args.body, &args.attach, emit).await
}

/// `pr attachment`: the issue attachment body, on the pull request the positional names.
pub async fn run_attachment(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &attachment::AttachmentCmd<super::AttachmentTarget>,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, Some(&args.target().pr)).await?;
    let carried = follow_ups::carried(rt, globals, &found.slug);
    let on = comment::On {
        slug: &found.slug,
        index: found.pr.number,
        thread: comment::Thread::PullRequest,
        carried: &carried,
    };
    attachment::run(rt, &api, on, args.action(), emit, globals).await
}

// ------------------------------------------------------------------------------------------- edit

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Edit a pull request's title, body, base branch, labels, or assignees.

Use --add-label/--remove-label and --add-assignee/--remove-assignee to change sets.
Use --title for titles; -t is reserved for output templates.

The labels, --deadline/--remove-deadline and -m \"\" go through the pull request's issue
routes, so they need a token with write:issue as well as write:repository.

  gea pr edit --title 'Teach the parser about tabs'
  gea pr edit 42 --add-label bug --remove-label needs-triage
  gea pr edit 42 -B main
  gea pr edit 42 -e")]
pub struct EditArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// New title. There is no `-t`: that is the global `--template`
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Retarget the pull request at this branch
    #[arg(short = 'B', long, value_name = "BRANCH", value_parser = crate::args::refname::branch)]
    pub base: Option<String>,

    /// Let the base repository's maintainers push to the head branch
    #[arg(long, overrides_with = "no_maintainer_edit")]
    pub maintainer_edit: bool,
    /// Do not let the base repository's maintainers push to the head branch
    #[arg(long, overrides_with = "maintainer_edit")]
    pub no_maintainer_edit: bool,

    /// Add a label by name. Repeatable
    #[arg(long, value_name = "NAME")]
    pub add_label: Vec<String>,
    /// Remove a label by name. Repeatable
    #[arg(long, value_name = "NAME")]
    pub remove_label: Vec<String>,

    /// Add an assignee. Repeatable; `@me` is you
    #[arg(long, value_name = "USER")]
    pub add_assignee: Vec<UserArg>,
    /// Remove an assignee. Repeatable; `@me` is you
    #[arg(long, value_name = "USER")]
    pub remove_assignee: Vec<UserArg>,

    /// Request a review from a user or an ORG/TEAM team. Repeatable; `@me` is you
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub add_reviewer: Vec<Principal>,
    /// Withdraw a review request from a user or an ORG/TEAM team. Repeatable; `@me` is you
    #[arg(long, value_name = "USER|ORG/TEAM")]
    pub remove_reviewer: Vec<Principal>,

    /// Milestone, by title. An empty value clears it
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    #[command(flatten)]
    pub deadline: DeadlineEdit,

    #[command(flatten)]
    pub projects: ProjectsEdit,

    #[command(flatten)]
    pub depends: DependsEdit,
}

/// `pr edit`'s label and assignee changes, each checked for a value both added and removed.
///
/// Built by [`EditSets::check`] before the runtime exists, so the contradiction is refused with
/// no credential lookup and no request; [`run_edit`] takes it rather than checking again.
pub struct EditSets<'a> {
    labels: SetEdit<'a>,
    assignees: SetEdit<'a, UserArg>,
    reviewers: SetEdit<'a, Principal>,
}

impl<'a> EditSets<'a> {
    /// Refuse `--add-X v --remove-X v`, for labels, assignees and reviewers.
    pub fn check(args: &'a EditArgs) -> Result<Self> {
        let labels = SetEdit::new(&args.add_label, &args.remove_label);
        let assignees = SetEdit::new(&args.add_assignee, &args.remove_assignee);
        let reviewers = SetEdit::new(&args.add_reviewer, &args.remove_reviewer);
        labels.validate("label", Compare::IgnoreCase)?;
        assignees.validate("assignee", Compare::IgnoreCase)?;
        reviewers.validate("reviewer", Compare::IgnoreCase)?;
        args.projects.sets()?;
        Ok(Self { labels, assignees, reviewers })
    }
}

pub async fn run_edit(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &EditArgs,
    sets: EditSets<'_>,
    emit: &mut Emit,
) -> Result<()> {
    let (updated, notes, steps, changed) = edit(rt, globals, args, sets).await?;
    for line in &notes {
        support::note(rt.term(), line);
    }
    if emit.machine() {
        emit.json(&updated)?;
    } else {
        // "Updated" only for something written: an edit whose every change was refused is
        // shown as found, with the report of what failed.
        let verb = if changed { "Updated" } else { "Found" };
        support::note(rt.term(), &format!("{verb} #{}", updated.number));
        emit.line(&updated.html_url)?;
    }
    steps.finish()
}

/// The fields of `pr edit`'s `PATCH` that come from the command line alone: the title and body
/// (from the flags, or the editor), the base, and the maintainer-edit switch.
fn text_fields(rt: &Runtime, args: &EditArgs, pr: &PullRequest) -> Result<Map<String, Value>> {
    // Seeded with the current title and body, so `-e` opens what is there rather than a blank
    // buffer — an editor that discards the existing description is a trap, not a convenience —
    // and its first line is the title, as `-e` promises and `issue edit -e` does.
    let title = args.title.as_deref().unwrap_or(&pr.title);
    let supplied = args.body.resolve(rt, &support::editor_seed(title, &pr.body))?;
    // After an editor session the buffer is the title and the whole description: its first line
    // is the title over `--title`, which only seeded it, and a body deleted there is cleared
    // rather than left as it was. A buffer with no title is refused, as `issue edit -e` refuses
    // it, before anything is sent.
    let (title, text) = if args.body.editor {
        let (title, text) = supplied.edited()?;
        (Some(title), Some(text))
    } else {
        (args.title.clone(), supplied.body)
    };
    let mut body = Map::new();
    if let Some(title) = title {
        body.insert("title".to_owned(), Value::String(title));
    }
    if let Some(text) = text {
        body.insert("body".to_owned(), Value::String(text));
    }
    if let Some(base) = &args.base {
        body.insert("base".to_owned(), Value::String(base.clone()));
    }
    if let Some(allow) = Switch::from_flags(args.maintainer_edit, args.no_maintainer_edit).get() {
        body.insert("allow_maintainer_edit".to_owned(), Value::Bool(allow));
    }
    Ok(body)
}

/// `pr edit`'s work: resolve every flag, send the one `PATCH` and the review requests, and
/// answer the pull request as it now is with the notes about the edit (a `--remove-label` naming
/// a label that is not attached) and the steps after the `PATCH` (boards and dependencies), each
/// recorded so a failed one is reported with what was done. The notes come back only once every
/// lookup has succeeded and the writes before the steps have too, so a refused edit prints no
/// note about a change it never made.
async fn edit(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &EditArgs,
    sets: EditSets<'_>,
) -> Result<(PullRequest, Vec<String>, FollowUps, bool)> {
    let EditSets { labels, assignees, reviewers } = sets;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    // Gitea answers a new base for a merged pull request with a success and leaves it where it
    // was: refused here, before anything is written.
    if let Some(base) = &args.base
        && found.pr.merged
        && *base != found.pr.base.as_ref().map(|b| b.r#ref.as_str()).unwrap_or_default()
    {
        return Err(usage(format!(
            "pull request #{} is merged, and a merged pull request keeps its base; --base {base} \
             was not sent",
            found.pr.number
        )));
    }
    // Every team named, every board and every other issue is found before anything is written.
    let named: Vec<&Principal> = reviewers.add.iter().chain(reviewers.remove).collect();
    super::reviewers::check(&api, &found.slug, &named).await?;
    // The logins too (`@me` is a request), so a failed lookup writes nothing.
    let ask = super::reviewers::options(&api, reviewers.add).await?;
    let unask = super::reviewers::options(&api, reviewers.remove).await?;
    // Again once `@me` is a login, since `@me` and your own login are one reviewer, as the
    // assignees are checked below.
    let logins = |o: &Option<gitea_model::PullReviewRequestOptions>| {
        o.as_ref().and_then(|o| o.reviewers.clone()).unwrap_or_default()
    };
    let (asked, withdrawn) = (logins(&ask), logins(&unask));
    SetEdit::new(&asked, &withdrawn).validate("reviewer", Compare::IgnoreCase)?;
    let this = found.pr.number;
    // Who has a request to withdraw, as Gitea decides it, read before anything is written.
    let reviews_before = super::reviewers::reviews_for(rt, &api, &found, &withdrawn).await;
    args.depends.validate(this)?;
    let (add_boards, remove_boards) = args.projects.find(&api, &found.slug).await?;
    let links = args.depends.links();
    meta::check_links(&api, &found.slug, &links).await?;

    let mut body = text_fields(rt, args, &found.pr)?;
    // The milestone title, the label names and the `@me` assignees are three independent
    // read-only lookups made before the patch is sent, so they run at the same time.
    //
    // `join!` with a fixed unwrap order rather than `try_join!`: today a bad milestone title
    // always beats a bad label name because the milestone was looked up first, and
    // `try_join!` returns the first error to *occur* — so `-m nope -l nope` would report a
    // different problem depending on which response arrived first.
    //
    // The `--add-assignee @me --remove-assignee @me` pair is joined too: it was two identical
    // `GET /user` requests, one after the other, for one answer.
    let resolve_milestone = async {
        match &args.milestone {
            None => Ok(None),
            Some(title) if title.trim().is_empty() => Ok(Some(0)),
            Some(title) => {
                support::resolve::milestone_id(&api, &found.slug, title, IdFallback::Accept)
                    .await
                    .map(|id| Some(id.get()))
            }
        }
    };
    let resolve_labels = async {
        if labels.is_empty() {
            return Ok(None);
        }
        support::resolve::plan_label_change(&api, &found.slug, &found.pr.labels, labels)
            .await
            .map(Some)
    };
    let resolve_assignees = async {
        if assignees.is_empty() {
            return Ok::<_, Error>(None);
        }
        let (add, remove) = futures::join!(
            resolve_users(&api, assignees.add),
            resolve_users(&api, assignees.remove)
        );
        let (add, remove) = (add?, remove?);
        // Again once `@me` is a login, since `@me` and your own login are one assignee.
        let resolved = SetEdit::new(&add, &remove);
        resolved.validate("assignee", Compare::IgnoreCase)?;
        let names = resolved.apply(
            found.pr.assignees.iter().map(|u| u.login.clone()).collect(),
            Compare::IgnoreCase,
        );
        Ok(Some(names))
    };
    let resolved = futures::join!(resolve_milestone, resolve_labels, resolve_assignees);

    // Inserted in the order the serial version inserted them, so the patch body is
    // byte-identical.
    let sent_milestone = resolved.0?;
    let (wants_clear, clear_milestone, said) =
        milestone_change(sent_milestone, &found.pr, &mut body);
    // Not in the patch: see `shared::side_writes`.
    let (labels_change, notes) = resolved.1?.unzip();
    let mut notes = notes.unwrap_or_default();
    notes.extend(said);
    let sent_assignees = resolved.2?;
    if let Some(names) = &sent_assignees {
        body.insert("assignees".to_owned(), Value::from(names.clone()));
    }
    // Not in the patch, as an issue edit's is not: see `meta::set_due`.
    let due = args.deadline.change();

    if body.is_empty()
        && labels_change.is_none()
        && due.is_none()
        && !wants_clear
        && args.projects.is_empty()
        && links.is_empty()
        && reviewers.is_empty()
    {
        return Err(usage(
            "no changes specified; see `gea pr edit --help` for settings".to_owned(),
        ));
    }

    let index = found.index();
    let patched_nothing = body.is_empty();
    // The fields sent, to tell what was applied once the answer shows what was ignored.
    let sent_keys: Vec<String> = body.keys().cloned().collect();
    let (mut updated, what) = if patched_nothing {
        (found.pr.clone(), format!("pull request #{this} was found"))
    } else {
        let patched = patch(rt, &found.slug, index, Value::Object(body)).await?;
        (patched, format!("pull request #{this} was updated"))
    };
    let mut steps = FollowUps::new(what, follow_ups::carried(rt, globals, &found.slug));
    // After the `PATCH`, each a step: a failed one is reported with what was done, and the
    // rest still run.
    let side = shared::SideWrites {
        labels: labels_change.as_ref().map(|c| (c, &args.add_label[..], &args.remove_label[..])),
        due,
        clear_milestone,
    };
    let (wrote, cleared) =
        shared::side_writes(&api, &found.slug, this, "pr", &side, &mut steps).await?;
    // Steps after the `PATCH`, so a failed one is reported with what it already changed.
    let (slug, ask, unask) = (&found.slug, ask.as_ref(), unask.as_ref());
    super::reviewers::step(&api, slug, this, Ask::Request, ask, &mut steps).await?;
    if super::reviewers::step(&api, slug, this, Ask::Withdraw, unask, &mut steps).await? {
        let nothing = |reviews| super::reviewers::nothing_withdrawn(&withdrawn, reviews, this);
        notes.extend(reviews_before.as_deref().map(nothing).unwrap_or_default());
    }
    let extras = meta::EditExtras { add: &add_boards, remove: &remove_boards, links: &links };
    if !extras.is_empty() {
        // The card routes take the pull request's *issue* id, not `PullRequest.id`.
        match shared::get_issue(&api, &found.slug, this).await {
            Ok(issue) => {
                let at = meta::Steps { api: &api, slug: &found.slug, term: rt.term(), group: "pr" };
                meta::after_edit(&mut steps, at, &issue, extras).await?;
            }
            Err(e) => {
                steps.fail(format!("read pull request #{this} as an issue"), e)?;
                extras.skip(&mut steps, "pr", this);
            }
        }
    }
    // A step that went through (a label, a due date, a review request, a board) is an update.
    if patched_nothing && steps.did_any() {
        steps.retitle(format!("pull request #{this} was updated"));
    }
    let mut read_again = false;
    if wrote || !extras.is_empty() || !reviewers.is_empty() {
        // None of the label, deadline, issue, card and review-request routes answers with the
        // pull request. A failed read shows it as the `PATCH` answered, reported with the steps.
        match api.repo().get_pull_request(&found.slug.owner, &found.slug.name, index).await {
            Ok(read) => {
                updated = read;
                read_again = true;
            }
            Err(e) => steps.fail(format!("read pull request #{this} again to show it"), e)?,
        }
    }
    // A clear is judged by the pull request read after it, and only once it went through.
    let milestone = sent_milestone.filter(|id| *id != 0 || (cleared && read_again));
    let before = found.pr.milestone.as_ref().map_or(0, |m| m.id.get());
    let sent = sent_fields(args, sent_assignees.as_deref(), (milestone, Some(before)));
    let ignored =
        sent.check(&mut steps, &updated.assignees, updated.milestone.as_ref(), &updated.labels);
    // What was applied: the fields sent but those the answer shows ignored, or a step.
    let applied = sent_keys.iter().any(|key| match key.as_str() {
        "assignees" => !ignored.assignees,
        "milestone" => !ignored.milestone,
        _ => true,
    });
    let changed = applied || steps.did_any();
    if !changed {
        steps.retitle(format!("pull request #{this} was found"));
    }
    Ok((updated, notes, steps, changed))
}

/// What `pr edit`'s milestone `sent` makes of the edit of `pr`: a milestone is put in `body`;
/// a clear (`-m ""`, milestone 0) is not, since Gitea's `EditPullRequest` skips a milestone of 0
/// for everybody and the issue route clears it, and one in none already has nothing to clear.
/// Answers whether a clear was asked for, whether it is to be sent, and a note when it is not.
fn milestone_change(
    sent: Option<i64>,
    pr: &PullRequest,
    body: &mut Map<String, Value>,
) -> (bool, bool, Option<String>) {
    let wants_clear = sent == Some(0);
    let clear = wants_clear && pr.milestone.is_some();
    if let Some(id) = sent.filter(|id| *id != 0) {
        body.insert("milestone".to_owned(), Value::from(id));
    }
    let said = (wants_clear && !clear)
        .then(|| format!("#{} is in no milestone; there is none to clear", pr.number));
    (wants_clear, clear, said)
}

/// The flag that sent milestone `id` on `pr edit`, whose clear is an empty `-m`.
fn pr_milestone_flag(id: i64) -> &'static str {
    if id == 0 { "-m \"\"" } else { "-m/--milestone" }
}

/// What `pr edit`'s `PATCH` sent of the fields Gitea skips, with a success, for an author who
/// may not write to the repository: see [`shared::Asked`].
fn sent_fields<'a>(
    args: &EditArgs,
    assignees: Option<&'a [String]>,
    (milestone, before): (Option<i64>, Option<i64>),
) -> shared::Asked<'a> {
    let flags = crate::cmd::issue::ops::assignee_flags(
        !args.add_assignee.is_empty(),
        !args.remove_assignee.is_empty(),
    );
    shared::Asked {
        assignees: assignees.map(|sent| (sent, flags)),
        milestone: milestone.map(|id| (id, pr_milestone_flag(id))),
        milestone_before: before,
        labels: None,
    }
}

/// `PATCH /repos/{owner}/{repo}/pulls/{index}` with a body we built. See the module docs.
pub(super) async fn patch(
    rt: &Runtime,
    slug: &RepoSlug,
    index: i64,
    body: Value,
) -> Result<PullRequest> {
    let path = format!(
        "/repos/{}/{}/pulls/{}",
        encode::seg(&slug.owner)?,
        encode::seg(&slug.name)?,
        index
    );
    rt.trace(&format!("PATCH {path} {body}"));
    rt.client().json(Request::patch(path).json_body(&body)?).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pull requests 5 and 6 (open), 8 (merged), and 9 and 10 (closed), whose state can be
    /// changed and which take comments.
    fn closable() -> std::sync::Arc<gitea_core::http::FakeTransport> {
        closable_with(Some("abc"), None)
    }

    /// [`closable`], with every head branch's tip at `tip` (`None`: the branches are gone), and
    /// pull request 6 open from and into `other` when given (else from `b6` into `main`). As
    /// Gitea does, a pull request's `head.sha` is its branch's tip while the branch exists;
    /// `refs/pull/N/head`, which Gitea leaves where the pull request was, is `abc`.
    fn closable_with(
        tip: Option<&str>,
        other: Option<(&str, &str)>,
    ) -> std::sync::Arc<gitea_core::http::FakeTransport> {
        std::sync::Arc::new(closable_fake(tip, other, r#"{"full_name":"o/r","fork":false}"#))
    }

    /// [`closable_with`], unwrapped, with `GET /repos/o/r` answering `repo`.
    fn closable_fake(
        tip: Option<&str>,
        other: Option<(&str, &str)>,
        repo: &str,
    ) -> gitea_core::http::FakeTransport {
        closable_answering(tip, other, gitea_core::http::transport::Canned::json(200, repo))
    }

    /// [`closable_fake`], with `GET /repos/o/r` answered by `repo`, whatever it is.
    fn closable_answering(
        tip: Option<&str>,
        other: Option<(&str, &str)>,
        repo: gitea_core::http::transport::Canned,
    ) -> gitea_core::http::FakeTransport {
        closable_routed(tip, other, move |_| repo.clone())
    }

    /// [`closable_answering`], with each `GET /repos/o/r` answered by `repo` as it is asked.
    fn closable_routed(
        tip: Option<&str>,
        other: Option<(&str, &str)>,
        repo: impl Fn(&gitea_core::http::transport::RecordedCall) -> gitea_core::http::transport::Canned
        + Send
        + Sync
        + 'static,
    ) -> gitea_core::http::FakeTransport {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let sha = tip.unwrap_or("abc");
        let open = |n: i64, (head, base): (&str, &str)| {
            format!(
                r#"{{"id":{n}0,"number":{n},"title":"t{n}","state":"open","head":{{"ref":"{head}","label":"{head}","sha":"{sha}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"{base}","sha":"def","repo":{{"full_name":"o/r"}}}}}}"#
            )
        };
        let listing =
            format!("[{},{}]", open(5, ("b5", "main")), open(6, other.unwrap_or(("b6", "main"))));
        let mut fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            testing::one_page(&listing),
        );
        let prs = [(5, false, "open"), (6, false, "open"), (8, true, "closed")];
        for (n, merged, state) in
            prs.into_iter().chain([(9, false, "closed"), (10, false, "closed")])
        {
            let path = format!("/api/v1/repos/o/r/pulls/{n}");
            let body = format!(
                r#"{{"id":{n}0,"number":{n},"title":"t{n}","state":"{state}","merged":{merged},"head":{{"ref":"b{n}","label":"b{n}","sha":"{sha}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main","sha":"def"}}}}"#
            );
            fake = testing::on(fake, "GET", &path, Canned::json(200, body.clone()));
            fake = testing::on(fake, "PATCH", &path, Canned::json(200, body));
            let comments = format!("/api/v1/repos/o/r/issues/{n}/comments");
            fake = testing::on(fake, "POST", &comments, Canned::json(201, r#"{"id":1}"#));
            let branch = format!("/api/v1/repos/o/r/branches/b{n}");
            fake = testing::on(fake, "DELETE", &branch, testing::empty());
            let read = match tip {
                // A branch whose tip the server did not say.
                Some("") => Canned::json(200, format!(r#"{{"name":"b{n}"}}"#)),
                Some(tip) => {
                    Canned::json(200, format!(r#"{{"name":"b{n}","commit":{{"id":"{tip}"}}}}"#))
                }
                None => Canned::json(
                    404,
                    r#"{"message":"branch does not exist","url":"https://git.example.org/api/swagger"}"#,
                ),
            };
            fake = testing::on(fake, "GET", &branch, read);
            let frozen = format!(
                r#"[{{"ref":"refs/pull/{n}/head","object":{{"type":"commit","sha":"abc"}}}}]"#
            );
            let pull_ref = format!("/api/v1/repos/o/r/git/refs/pull/{n}/head");
            fake = testing::on(fake, "GET", &pull_ref, Canned::json(200, frozen));
        }
        testing::on_fn(fake, "GET", "/api/v1/repos/o/r", repo)
    }

    /// Decision #29: `pr close 5 6` closes both, one `PATCH` each, as `pr reopen 9 10` reopens.
    #[test]
    fn close_takes_several_pull_requests() {
        use crate::cmd::support::testing;

        for (verb, prs) in [("close", ["5", "6"]), ("reopen", ["9", "10"])] {
            let fake = closable();
            testing::run_argv(
                &["pr", verb, prs[0], prs[1], "-R", "o/r"],
                fake.clone(),
                testing::checkout,
            )
            .unwrap();
            for n in prs {
                let path = format!("/api/v1/repos/o/r/pulls/{n}");
                assert_eq!(testing::calls(&fake, "PATCH", &path).len(), 1, "{verb} #{n}");
            }
        }
    }

    /// Bug this prevents: `pr close 9 -c why` on a closed pull request leaving a comment that
    /// explains a close that did not happen now, and sending a `PATCH` that changes nothing.
    /// It is left alone, as `issue close` leaves a closed issue, and the command succeeds.
    #[test]
    fn a_pull_request_already_in_the_state_is_left_alone() {
        use crate::cmd::support::testing;

        for argv in [
            &["pr", "close", "9", "-c", "why", "-R", "o/r"][..],
            &["pr", "reopen", "5", "-R", "o/r"][..],
        ] {
            let fake = closable();
            let (result, _) = testing::run_captured(argv, fake.clone(), testing::checkout);
            result.unwrap();
            let writes: Vec<_> =
                testing::requests(&fake).into_iter().filter(|r| !r.starts_with("GET")).collect();
            assert!(writes.is_empty(), "{argv:?}: {writes:?}");
        }
    }

    /// Bug this prevents: `pr close 9 -d` on a closed pull request leaving its head branch,
    /// which is what was asked for. Only the comment and the `PATCH` are skipped.
    #[test]
    fn delete_branch_still_runs_on_a_closed_pull_request() {
        use crate::cmd::support::testing;

        let fake = closable();
        let argv = ["pr", "close", "9", "-d", "-c", "why", "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        let writes: Vec<_> =
            testing::requests(&fake).into_iter().filter(|r| !r.starts_with("GET")).collect();
        assert_eq!(writes, ["DELETE /api/v1/repos/o/r/branches/b9"]);
    }

    /// Bug this prevents: `pr close 9 -d` on a pull request closed long ago deleting a head branch
    /// that has moved on since, or that another open pull request now comes from. Either is
    /// left alone with a note saying why.
    #[test]
    fn delete_branch_on_a_closed_pull_request_leaves_a_branch_still_in_use() {
        use crate::cmd::support::testing;

        for fake in [
            closable_with(Some("f00d"), None),
            closable_with(Some("abc"), Some(("b9", "main"))),
            closable_with(Some("abc"), Some(("b6", "b9"))),
            closable_with(None, None),
        ] {
            let argv = ["pr", "close", "9", "-d", "-R", "o/r"];
            let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
            result.unwrap();
            let writes: Vec<_> =
                testing::requests(&fake).into_iter().filter(|r| !r.starts_with("GET")).collect();
            assert!(writes.is_empty(), "{writes:?}");
        }
    }

    /// `o/r`, a fork of `up/r`, whose other fork is `o2/r`: [`closable_fake`] with `up/r`'s and
    /// `o2/r`'s open pull requests answered by `up` and `o2`, and `up/r`'s forks by `forks`.
    fn network_with(
        up: gitea_core::http::transport::Canned,
        o2: gitea_core::http::transport::Canned,
        forks: gitea_core::http::transport::Canned,
    ) -> gitea_core::http::FakeTransport {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let fork =
            r#"{"full_name":"o/r","fork":true,"forks_count":0,"parent":{"full_name":"up/r"}}"#;
        let fake = closable_fake(Some("abc"), None, fork);
        let root = Canned::json(200, r#"{"full_name":"up/r","forks_count":2}"#);
        let fake = testing::on(fake, "GET", "/api/v1/repos/up/r", root);
        let fake = testing::on(fake, "GET", "/api/v1/repos/up/r/forks", forks);
        let fake = testing::on(fake, "GET", "/api/v1/repos/up/r/pulls", up);
        testing::on(fake, "GET", "/api/v1/repos/o2/r/pulls", o2)
    }

    /// `up/r`'s two forks, `o/r` and `o2/r`.
    fn two_forks() -> gitea_core::http::transport::Canned {
        crate::cmd::support::testing::one_page(
            r#"[{"full_name":"o/r","forks_count":0},{"full_name":"o2/r","forks_count":0}]"#,
        )
    }

    /// Open pull request 7 into `base`, from `o/r`'s `b9`.
    fn from_b9(base: &str) -> gitea_core::http::transport::Canned {
        crate::cmd::support::testing::one_page(&format!(
            r#"[{{"id":70,"number":7,"title":"up","state":"open","head":{{"ref":"b9","label":"o:b9","sha":"abc","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main","sha":"def","repo":{{"full_name":"{base}"}}}}}}]"#
        ))
    }

    fn none_open() -> gitea_core::http::transport::Canned {
        crate::cmd::support::testing::one_page("[]")
    }

    /// Why `kept` keeps `b9`, the head of pull request 9 of `o/r`, just closed, over `fake`.
    fn kept_b9(fake: gitea_core::http::FakeTransport) -> Option<String> {
        kept_b9_noting(fake).0
    }

    /// [`kept_b9`], with the note about what was not looked into.
    fn kept_b9_noting(fake: gitea_core::http::FakeTransport) -> (Option<String>, Option<String>) {
        let (why, elsewhere) = kept_b9_all(fake);
        (why, elsewhere.and_then(|e| e.note))
    }

    /// [`kept_b9`], with all that was found elsewhere.
    fn kept_b9_all(fake: gitea_core::http::FakeTransport) -> (Option<String>, Option<Notes>) {
        kept_b9_over(crate::cmd::support::testing::api(std::sync::Arc::new(fake)))
    }

    /// [`kept_b9_all`] over `api`.
    fn kept_b9_over(api: Api) -> (Option<String>, Option<Notes>) {
        let pr: PullRequest = serde_json::from_str(
            r#"{"number":9,"head":{"ref":"b9","sha":"abc","repo":{"full_name":"o/r"}}}"#,
        )
        .unwrap();
        let slug = RepoSlug::new("o", "r");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(kept(&api, &slug, &pr, "b9", (Since::JustClosed, &mut Walked::default())))
    }

    /// Bug this prevents: `pr close 9 -d` in a fork deleting a branch that an open pull request
    /// in its parent or in a sibling fork comes from, which Gitea then closes. A pull request
    /// found keeps it, and so does a parent whose pull requests cannot be read; a sibling that
    /// cannot be read is a note, and a 404 is none.
    #[test]
    fn delete_branch_in_a_fork_keeps_a_branch_the_network_uses() {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let gone = || {
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#)
        };
        let boom = || Canned::json(500, r#"{"message":"x"}"#);
        // (the fake, why it is kept, what the note says was not looked into)
        let cases = [
            (
                network_with(from_b9("up/r"), none_open(), two_forks()),
                Some("up/r#7 comes from it"),
                None,
            ),
            (
                network_with(none_open(), from_b9("o2/r"), two_forks()),
                Some("o2/r#7 comes from it"),
                None,
            ),
            // A sibling's read that failed is a note, not a reason to keep it.
            (
                network_with(none_open(), boom(), two_forks()),
                None,
                Some("the open pull requests of o2/r"),
            ),
            // The parent's is: the likely place for a pull request from the branch.
            (
                network_with(boom(), none_open(), two_forks()),
                Some("the open pull requests of up/r could not be read"),
                None,
            ),
            (network_with(none_open(), none_open(), boom()), None, Some("the forks of up/r")),
            // Pull requests switched off in a fork: none there, and nothing to say.
            (network_with(none_open(), gone(), two_forks()), None, None),
            (network_with(none_open(), none_open(), two_forks()), None, None),
        ];
        for (fake, kept_for, noted) in cases {
            let (why, note) = kept_b9_noting(fake);
            match (kept_for, why.as_deref()) {
                (None, None) => {}
                (Some(said), Some(why)) => assert!(why.contains(said), "{said}: {why}"),
                (said, why) => panic!("{said:?}: {why:?}"),
            }
            match (noted, note.as_deref()) {
                (None, None) => {}
                (Some(said), Some(note)) => assert!(note.contains(said), "{said}: {note}"),
                (said, note) => panic!("{said:?}: {note:?}"),
            }
        }
        // And through the command: the branch kept is not deleted, the free one is.
        let kept = network_with(none_open(), from_b9("o2/r"), two_forks());
        let free = network_with(none_open(), none_open(), two_forks());
        for (fake, deleted) in [(kept, false), (free, true)] {
            let fake = std::sync::Arc::new(fake);
            let argv = ["pr", "close", "9", "-d", "-R", "o/r"];
            let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
            result.unwrap();
            let writes: Vec<_> =
                testing::requests(&fake).into_iter().filter(|r| r.starts_with("DELETE")).collect();
            assert_eq!(writes.is_empty(), !deleted, "{writes:?}");
        }
    }

    /// Bug this prevents: `pr close 9 -d -R o/old`, the repository since renamed `o/r`, deleting
    /// a branch another open pull request is based on: its users were found by the name typed,
    /// which the pull requests do not carry. They are found by the repository's id.
    #[tokio::test]
    async fn a_renamed_repositorys_branch_users_are_found() {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let repo = r#"{"id":5,"full_name":"o/r"}"#;
        let side = |r: &str| {
            format!(
                r#"{{"ref":"{r}","sha":"abc","repo_id":5,"repo":{{"id":5,"full_name":"o/r"}}}}"#
            )
        };
        let open = format!(
            r#"[{{"number":6,"state":"open","head":{},"base":{}}}]"#,
            side("b6"),
            side("b9")
        );
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/old/branches/b9",
            Canned::json(200, r#"{"name":"b9","commit":{"id":"abc"}}"#),
        );
        let f = testing::on_fn(f, "GET", "/api/v1/repos/o/old/pulls", move |c| {
            testing::paged(c, &open)
        });
        let f = testing::on(f, "GET", "/api/v1/repos/o/old", Canned::json(200, repo));
        let api = testing::api(std::sync::Arc::new(f));
        let pr: PullRequest = serde_json::from_str(&format!(
            r#"{{"number":9,"state":"open","head":{},"base":{}}}"#,
            side("b9"),
            side("main")
        ))
        .unwrap();
        let why = kept(
            &api,
            &RepoSlug::new("o", "old"),
            &pr,
            "b9",
            (Since::JustClosed, &mut Walked::default()),
        )
        .await
        .0;
        assert!(why.as_deref().is_some_and(|w| w.contains("#6")), "{why:?}");
    }

    /// Bug this prevents: with the pull request saying nothing of its base repository, another
    /// pull request's side was matched by the name typed (`-R o/old`, since renamed): by the
    /// repository's id, as read, where the side says its id.
    #[tokio::test]
    async fn a_side_is_matched_by_the_repositorys_id_when_the_base_says_nothing() {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let open = r#"[{"number":6,"state":"open","head":{"ref":"b6","sha":"abc","repo_id":5,"repo":{"id":5,"full_name":"o/r"}},"base":{"ref":"b9","sha":"abc","repo_id":5,"repo":{"id":5,"full_name":"o/r"}}}]"#;
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/old/branches/b9",
            Canned::json(200, r#"{"name":"b9","commit":{"id":"abc"}}"#),
        );
        let f =
            testing::on_fn(f, "GET", "/api/v1/repos/o/old/pulls", move |c| testing::paged(c, open));
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/old",
            Canned::json(200, r#"{"id":5,"full_name":"o/r"}"#),
        );
        let api = testing::api(std::sync::Arc::new(f));
        let pr: PullRequest = serde_json::from_str(
            r#"{"number":9,"state":"open","head":{"ref":"b9","sha":"abc"},"base":{"ref":"main","sha":"def"}}"#,
        )
        .unwrap();
        let why = kept(
            &api,
            &RepoSlug::new("o", "old"),
            &pr,
            "b9",
            (Since::JustClosed, &mut Walked::default()),
        )
        .await
        .0;
        assert!(why.as_deref().is_some_and(|w| w.contains("#6")), "{why:?}");
    }

    /// Bug this prevents: `pr close 9 -d` keeping the branch for "o/r could not be read" when
    /// open pull request #6 uses it: the repository was read before its users were looked at,
    /// and a failed read hid them. Users found are said; the read's failure keeps the branch
    /// only when none is.
    #[test]
    fn a_failed_read_of_the_repository_hides_no_user_of_the_branch() {
        for other in [Some(("b6", "b9")), None] {
            for (how, api, _) in unreadable_repo(other) {
                let why = kept_b9_over(api).0.unwrap_or_else(|| panic!("{how}: deleted"));
                let said = match other {
                    Some(_) => "open pull request #6 still uses it",
                    // With no user, the failed read keeps it, saying so.
                    None => "o/r could not be read",
                };
                assert!(why.contains(said), "{how}: {why}");
            }
        }
    }

    /// [`closable_with`] (`other` as there) with `GET /repos/o/r` failing each way a read can:
    /// a `500`, a `502` (which a retry policy treats as an outage), a `401`, and a timeout with
    /// no status at all. Each named, with its client and its fake.
    fn unreadable_repo(
        other: Option<(&str, &str)>,
    ) -> Vec<(&'static str, Api, std::sync::Arc<gitea_core::http::FakeTransport>)> {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let status = |code: u16| Canned::json(code, r#"{"message":"boom"}"#);
        let mut each = Vec::new();
        for (how, code) in [("a 500", 500), ("a 502", 502), ("a 401", 401)] {
            let fake = std::sync::Arc::new(closable_answering(Some("abc"), other, status(code)));
            each.push((how, testing::api(fake.clone()), fake));
        }
        let fake = std::sync::Arc::new(closable_answering(Some("abc"), other, status(200)));
        let timing_out = testing::TimesOut { fake: fake.clone(), path: "/api/v1/repos/o/r" };
        each.push(("a timeout", testing::api_over(std::sync::Arc::new(timing_out)), fake));
        each
    }

    /// Bug this prevents: `pr close 5 6 -d`, both from `b9`, with `o/r` unreadable: the first
    /// kept the branch, and the second, taking the network as walked for the first without what
    /// could not be read, deleted it. What could not be read stays, and is read again.
    #[test]
    fn an_unread_network_keeps_the_branch_for_every_pull_request_from_it() {
        let pr = |n: i64| -> PullRequest {
            serde_json::from_str(&format!(
                r#"{{"id":{n}0,"number":{n},"head":{{"ref":"b9","sha":"abc","repo":{{"full_name":"o/r"}}}}}}"#
            ))
            .unwrap()
        };
        let slug = RepoSlug::new("o", "r");
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        for (how, api, fake) in unreadable_repo(None) {
            let mut walked = Walked::default();
            for n in [9, 10] {
                let why =
                    rt.block_on(kept(&api, &slug, &pr(n), "b9", (Since::JustClosed, &mut walked)));
                let why = why.0.unwrap_or_else(|| panic!("{how}, #{n}: deleted"));
                assert!(why.contains("o/r could not be read"), "{how}, #{n}: {why}");
            }
            // Read again for the second: it may answer now. (A timeout is never recorded.)
            if how != "a timeout" {
                let reads = crate::cmd::support::testing::calls(&fake, "GET", "/api/v1/repos/o/r");
                assert_eq!(reads.len(), 2, "{how}");
            }
        }
    }

    /// Bug this prevents: a walk made again, after `o/r` could not be read for the first pull
    /// request from `b9`, saying nothing of what it did not look into, as the first walk's
    /// (empty) notes had been said. Each walk's notes are said once.
    #[test]
    fn a_walk_made_again_says_what_it_did_not_look_into() {
        use gitea_core::http::transport::Canned;

        let reads = std::sync::atomic::AtomicUsize::new(0);
        let fake = closable_routed(Some("abc"), None, move |_| {
            match reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Canned::json(500, r#"{"message":"boom"}"#),
                _ => Canned::json(200, r#"{"full_name":"o/r","fork":false,"forks_count":1}"#),
            }
        });
        let fake = crate::cmd::support::testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/forks",
            Canned::json(500, r#"{"message":"boom"}"#),
        );
        let api = crate::cmd::support::testing::api(std::sync::Arc::new(fake));
        let pr = |n: i64| -> PullRequest {
            serde_json::from_str(&format!(
                r#"{{"id":{n}0,"number":{n},"head":{{"ref":"b9","sha":"abc","repo":{{"full_name":"o/r"}}}}}}"#
            ))
            .unwrap()
        };
        let slug = RepoSlug::new("o", "r");
        let mut walked = Walked::default();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let first = rt.block_on(kept(&api, &slug, &pr(9), "b9", (Since::JustClosed, &mut walked)));
        assert!(first.0.is_some_and(|w| w.contains("could not be read")));
        let second =
            rt.block_on(kept(&api, &slug, &pr(10), "b9", (Since::JustClosed, &mut walked)));
        let notes = second.1.expect("the second walk's notes");
        assert!(notes.debug_note.is_some_and(|n| n.contains("the forks of o/r")));
    }

    /// A network larger than the walk reads is not guessed at: the branch is kept, saying why.
    /// Bug this prevents: a branch never deleted, or always refused, in a fork of an upstream
    /// with more forks than gea reads: every one of them was walked, and past the bound the
    /// branch was kept. The parents are still read, the forks of a list too long are not, and
    /// that is a note, not a reason to keep it.
    #[test]
    fn too_many_forks_to_read_is_a_note_and_the_branch_goes() {
        use crate::cmd::support::testing;

        let many: Vec<String> = (0..=NETWORK_REPOS)
            .map(|i| format!(r#"{{"full_name":"f{i}/r","forks_count":0}}"#))
            .collect();
        let forks = testing::one_page(&format!("[{}]", many.join(",")));
        let (why, note) = kept_b9_noting(network_with(none_open(), none_open(), forks));
        assert_eq!(why, None);
        let note = note.expect("a note");
        // `up/r` counts 2 forks, and lists more: what was listed is said.
        assert!(note.contains(&format!("the more than {NETWORK_REPOS} forks of up/r")), "{note}");
        // And the parent's own pull request from it still keeps it.
        let forks = testing::one_page(&format!("[{}]", many.join(",")));
        let why = kept_b9(network_with(from_b9("up/r"), none_open(), forks)).expect("kept");
        assert!(why.contains("up/r#7 comes from it"), "{why}");
    }

    /// Bug this prevents: a note on every `pr close -d` in a popular repository that is no fork,
    /// whose forks are too many to read. There, it is said under `--debug` only; in a fork the
    /// same is a note.
    #[test]
    fn too_many_forks_of_a_root_repository_are_a_debug_note() {
        use crate::cmd::support::testing;

        let many: Vec<String> = (0..=NETWORK_REPOS)
            .map(|i| format!(r#"{{"full_name":"f{i}/r","forks_count":0}}"#))
            .collect();
        let root = r#"{"full_name":"o/r","fork":false,"forks_count":500}"#;
        let fake = closable_fake(Some("abc"), None, root);
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/forks",
            testing::one_page(&format!("[{}]", many.join(","))),
        );
        let (why, elsewhere) = kept_b9_all(fake);
        let elsewhere = elsewhere.expect("read");
        assert_eq!((why, elsewhere.note.clone()), (None, None));
        let debug = elsewhere.debug_note.expect("for --debug");
        assert!(debug.contains(&format!("the more than {NETWORK_REPOS} forks of o/r")), "{debug}");
    }

    /// Bug this prevents: a sibling's pull request from the branch, found by the first walk and
    /// closed since, still keeping the branch for every later pull request from it in the run:
    /// only the parents were read again. The sibling is read again too; one that cannot be
    /// read again keeps what was found there.
    #[test]
    fn a_siblings_pull_request_closed_since_no_longer_keeps_the_branch() {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let known = || Elsewhere {
            from: vec![PullElsewhere {
                repo: RepoSlug::new("o2", "r"),
                number: gitea_core::types::ids::IssueIndex::new(5),
                id: gitea_core::types::ids::PullRequestId::new(50),
            }],
            parents: vec![RepoSlug::new("up", "r")],
            this: gitea_model::Repository { full_name: "o/r".into(), ..Default::default() },
            ..Elsewhere::default()
        };
        let refreshed = |o2: Canned| {
            let fake =
                testing::on(testing::transport(), "GET", "/api/v1/repos/up/r/pulls", none_open());
            let fake = testing::on(fake, "GET", "/api/v1/repos/o2/r/pulls", o2);
            let api = testing::api(std::sync::Arc::new(fake));
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(refresh_parents(&api, &RepoSlug::new("o", "r"), "b9", known()))
        };
        let now = refreshed(none_open());
        assert!(now.from.is_empty(), "{:?}", now.from);
        assert!(now.unread_parent.is_none());
        let unread = refreshed(Canned::json(500, r#"{"message":"x"}"#));
        assert_eq!(unread.from, known().from, "kept as it was");
        assert!(unread.unread_parent.is_none(), "a sibling is no parent");
    }

    /// Two pull requests from one branch, closed with `-d` in one run, walk its network once:
    /// the second takes the first's answer, and nothing is said twice.
    #[test]
    fn one_branch_walks_its_network_once_per_run() {
        let fake = std::sync::Arc::new(network_with(none_open(), none_open(), two_forks()));
        let api = crate::cmd::support::testing::api(fake.clone());
        let pr: PullRequest = serde_json::from_str(
            r#"{"number":9,"head":{"ref":"b9","sha":"abc","repo":{"full_name":"o/r"}}}"#,
        )
        .unwrap();
        let slug = RepoSlug::new("o", "r");
        let mut walked = Walked::default();
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let first = rt.block_on(kept(&api, &slug, &pr, "b9", (Since::JustClosed, &mut walked)));
        let second = rt.block_on(kept(&api, &slug, &pr, "b9", (Since::JustClosed, &mut walked)));
        assert_eq!((first.0, second.0.clone()), (None, None));
        assert!(second.1.is_none(), "nothing to say twice");
        let forks = crate::cmd::support::testing::calls(&fake, "GET", "/api/v1/repos/up/r/forks");
        assert_eq!(forks.len(), 1);
    }

    /// In a repository that is no fork, a fork of it whose pull requests cannot be read is said
    /// under `--debug` only, as forks too many to read are: not on every delete.
    #[test]
    fn an_unread_fork_of_a_root_repository_is_a_debug_note() {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let root = r#"{"full_name":"o/r","fork":false,"forks_count":1}"#;
        let fake = closable_fake(Some("abc"), None, root);
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/forks",
            testing::one_page(r#"[{"full_name":"f1/r","forks_count":0}]"#),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/f1/r/pulls",
            Canned::json(500, r#"{"message":"boom"}"#),
        );
        let (why, elsewhere) = kept_b9_all(fake);
        let elsewhere = elsewhere.expect("read");
        assert_eq!((why, elsewhere.note.clone()), (None, None));
        assert!(elsewhere.debug_note.is_some_and(|n| n.contains("f1/r")));
    }

    /// A fork whose parent is out of sight is still a fork: forks of it too many to read are a
    /// note, not the `--debug` one a repository that is no fork gets.
    #[test]
    fn a_fork_with_its_parent_out_of_sight_is_still_a_fork() {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let many: Vec<String> = (0..=NETWORK_REPOS)
            .map(|i| format!(r#"{{"full_name":"f{i}/r","forks_count":0}}"#))
            .collect();
        let fork =
            r#"{"full_name":"o/r","fork":true,"forks_count":40,"parent":{"full_name":"up/r"}}"#;
        let fake = closable_fake(Some("abc"), None, fork);
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/up/r",
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/forks",
            testing::one_page(&format!("[{}]", many.join(","))),
        );
        let (why, elsewhere) = kept_b9_all(fake);
        let elsewhere = elsewhere.expect("read");
        assert_eq!(why, None);
        let said = format!("the more than {NETWORK_REPOS} forks of o/r");
        assert!(elsewhere.note.is_some_and(|n| n.contains(&said)));
        assert_eq!(elsewhere.debug_note, None);
    }

    /// A parent whose name cannot be read as owner/name cannot be looked into: the branch is
    /// kept, as for a parent that could not be read, not deleted as for one with no parent.
    #[test]
    fn a_parent_that_cannot_be_named_keeps_the_branch() {
        let fork =
            r#"{"full_name":"o/r","fork":true,"forks_count":0,"parent":{"full_name":"no-slash"}}"#;
        let why = kept_b9(closable_fake(Some("abc"), None, fork)).expect("kept");
        assert!(why.contains("could not be named"), "{why}");
    }

    /// Bug this prevents: a head branch deleted though the parent's open pull request comes
    /// from it, because a proxy's HTML 404 for the parent's pull requests counted as "none". Only
    /// Gitea's own 404 is no pull request; a route's is a parent unread, which keeps the branch.
    #[test]
    fn a_proxys_404_for_the_parents_pull_requests_keeps_the_branch() {
        use gitea_core::http::transport::Canned;

        let page = Canned::html(404, "<html><body>Not Found</body></html>");
        let why = kept_b9(network_with(page, none_open(), two_forks())).expect("kept");
        assert!(why.contains("the open pull requests of up/r could not be read"), "{why}");
    }

    /// Bug this prevents: a branch kept for ever because the token cannot read the parent of the
    /// fork. A parent out of sight answers `404`: nothing in it can be told, and nothing is.
    #[test]
    fn a_parent_out_of_sight_is_no_pull_request() {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let fork =
            r#"{"full_name":"o/r","fork":true,"forks_count":0,"parent":{"full_name":"up/r"}}"#;
        let fake = closable_fake(Some("abc"), None, fork);
        let gone =
            Canned::json(404, r#"{"message":"not found","url":"https://forge.test/api/swagger"}"#);
        let fake = testing::on(fake, "GET", "/api/v1/repos/up/r", gone);
        assert_eq!(kept_b9_noting(fake), (None, None));
    }

    /// A head whose branch Gitea already deleted reads as `refs/pull/N/head`: nothing is asked
    /// of the branch routes, and nothing is deleted. A branch with no tip is kept.
    #[test]
    fn a_head_already_deleted_or_without_a_tip_is_left_alone() {
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"id":40,"number":4,"title":"t4","state":"closed","head":{"ref":"refs/pull/4/head","label":"b4","sha":"abc","repo":{"full_name":"o/r"}},"base":{"ref":"main","sha":"def"}}"#;
        let fake = std::sync::Arc::new(testing::on(
            closable_fake(Some("abc"), None, r#"{"full_name":"o/r"}"#),
            "GET",
            "/api/v1/repos/o/r/pulls/4",
            Canned::json(200, pr),
        ));
        let (result, _) = testing::run_captured(
            &["pr", "close", "4", "-d", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(testing::requests(&fake).iter().all(|r| !r.contains("/branches/")));

        let fake = closable_with(Some(""), None);
        let (result, _) = testing::run_captured(
            &["pr", "close", "9", "-d", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(testing::requests(&fake).iter().all(|r| !r.starts_with("DELETE")));
    }

    /// Bug this prevents: `pr close 9 -d --dry-run` printing "could not delete branch" for the
    /// delete the dry run withheld. The withheld write is the command's answer, as every other
    /// withheld write is.
    #[test]
    fn a_dry_run_delete_is_withheld_not_failed() {
        use crate::cmd::support::testing;

        let fake = closable();
        let (result, _) = testing::run_captured(
            &["pr", "close", "9", "-d", "-R", "o/r", "--dry-run"],
            fake.clone(),
            testing::checkout,
        );
        let e = result.unwrap_err();
        assert!(gitea_core::dry_run::withheld(&e), "{e:?}");
    }

    /// Bug this prevents: `pr close 5 -d` on an open pull request that another open pull request
    /// is stacked on deleting its head branch, which Gitea answers by closing the stacked one.
    /// The pull request is closed; the branch is kept, with a note saying why.
    #[test]
    fn delete_branch_keeps_the_base_of_a_stacked_pull_request() {
        use crate::cmd::support::testing;

        let fake = closable_with(Some("abc"), Some(("b6", "b5")));
        let argv = ["pr", "close", "5", "-d", "-R", "o/r"];
        let (result, _) = testing::run_captured(&argv, fake.clone(), testing::checkout);
        result.unwrap();
        let writes: Vec<_> =
            testing::requests(&fake).into_iter().filter(|r| !r.starts_with("GET")).collect();
        assert_eq!(writes, ["PATCH /api/v1/repos/o/r/pulls/5"]);
    }

    /// Bug this prevents: `pr close 5 8`, with #8 merged, closing #5 and then failing, leaving
    /// the user to work out which changed. Every pull request is checked first; nothing is sent.
    #[test]
    fn a_merged_pull_request_among_several_changes_none() {
        use crate::cmd::support::testing;

        for verb in ["close", "reopen"] {
            let fake = closable();
            let argv = ["pr", verb, "5", "8", "-R", "o/r"];
            let err = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
            assert!(
                matches!(err.kind(), gitea_core::ErrorKind::TargetsFailed { .. }),
                "{verb}: {err:?}"
            );
            assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/pulls/5").is_empty());
        }
    }

    /// `labels: []` on the wire means "remove every label", so a title-only edit that sent one
    /// would strip the labels. The generated model no longer sends it: a not-required
    /// request-body field is `Option<T>` with `skip_serializing_if`.
    ///
    /// Kept as a regression test — this is the shape of the bug, and it is invisible at the
    /// call site.
    #[test]
    fn a_title_only_pull_request_edit_touches_nothing_else() {
        let model = gitea_model::EditPullRequestOption {
            title: Some("new title".to_owned()),
            ..gitea_model::EditPullRequestOption::default()
        };
        let sent = serde_json::to_value(&model).expect("serialisable");
        assert_eq!(sent, serde_json::json!({"title": "new title"}));
    }

    /// Bug this prevents: "Updated pull request #5" over an edit whose every field the server
    /// ignored (an author without write access, only `--add-assignee` sent): nothing was
    /// applied, so it is found, as it was, and the command fails naming the flag.
    #[test]
    fn an_edit_whose_every_field_the_server_ignored_says_found() {
        use crate::cmd::support::testing;

        let fake = closable();
        let argv = ["pr", "edit", "5", "--add-assignee", "alice", "-R", "o/r"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        let gitea_core::ErrorKind::PartlyDone { what, failed, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        // Said as the note's verb is: "Found #5", from the same judgement.
        assert_eq!(what, "pull request #5 was found");
        assert!(failed[0].0.contains("--add-assignee"), "{failed:?}");
    }

    /// Bug this prevents: `--add-label bug --remove-label bug` meaning "add" here and "remove"
    /// on `issue edit`. It is refused before any request, so nothing is read or changed.
    #[test]
    fn the_same_value_added_and_removed_is_refused_before_any_request() {
        use std::sync::Arc;

        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        for (argv, pair) in [
            (
                &["pr", "edit", "7", "--add-label", "bug", "--remove-label", "BUG"][..],
                "`--add-label bug` and `--remove-label BUG` cancel out",
            ),
            (
                &["pr", "edit", "7", "--add-assignee", "@me", "--remove-assignee", "@me"][..],
                "`--add-assignee @me` and `--remove-assignee @me` cancel out",
            ),
        ] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "{}")));
            let err = testing::run_argv(argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{err}");
            assert!(err.to_string().contains(pair), "{err}");
            assert_eq!(fake.call_count(), 0, "{argv:?} sent {:?}", fake.calls());
        }
    }

    /// Bug this prevents: `pr edit --add-label prio/high` on a pull request carrying `prio/low`
    /// keeping `prio/low`. The whole set in the `PATCH` let Gitea keep one label per exclusive
    /// scope, the last by name; the label routes add `prio/high` alone, which takes `prio/low`
    /// off, and remove each removed label by its id, as `issue edit` does.
    #[test]
    fn labels_are_added_and_removed_through_the_label_routes() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":4,"title":"t","state":"open","labels":[
            {"id":1,"name":"prio/low","exclusive":true},{"id":3,"name":"ci","exclusive":false}]}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/4",
            Canned::json(200, pr),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/labels",
            testing::one_page(
                r#"[{"id":1,"name":"prio/low","exclusive":true},
                    {"id":2,"name":"prio/high","exclusive":true},{"id":3,"name":"ci"}]"#,
            ),
        );
        let fake =
            testing::on(fake, "POST", "/api/v1/repos/o/r/issues/4/labels", Canned::json(200, "[]"));
        let fake = Arc::new(testing::on(
            fake,
            "DELETE",
            "/api/v1/repos/o/r/issues/4/labels/3",
            testing::empty(),
        ));
        let argv = ["pr", "edit", "4", "--add-label", "prio/high", "--remove-label", "ci"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        let added = testing::body(&fake, "POST", "/api/v1/repos/o/r/issues/4/labels");
        assert_eq!(added, serde_json::json!({"labels": [2]}));
        assert_eq!(testing::calls(&fake, "DELETE", "/api/v1/repos/o/r/issues/4/labels/3").len(), 1);
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/pulls/4").is_empty());
    }

    /// Bug this prevents: `--add-reviewer @me --remove-reviewer TESTER` asking and withdrawing
    /// the same review. `@me` and your own login, in any case, are one reviewer, as they are one
    /// assignee: refused once `@me` is known, before anything is written.
    #[test]
    fn me_and_your_own_login_are_the_same_reviewer() {
        use std::sync::Arc;

        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let fake = FakeTransport::new().fallback(Canned::json(200, "{}"));
        let fake =
            testing::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"tester"}"#));
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/4",
            Canned::json(200, r#"{"number":4,"title":"t","state":"open"}"#),
        ));
        let argv = ["pr", "edit", "4", "--add-reviewer", "@me", "--remove-reviewer", "TESTER"];
        let err = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("--remove-reviewer TESTER` cancel out"), "{err}");
        let writes: Vec<_> = fake.calls().into_iter().filter(|c| c.method != "GET").collect();
        assert!(writes.is_empty(), "wrote {writes:?}");
    }

    /// Bug this prevents: `pr edit --remove-label x` printing "label x is not attached" for an
    /// edit that was then refused (a milestone title no milestone has) or whose `PATCH` failed,
    /// so the user read a note about a change that never happened. The notes come back only with
    /// the updated pull request.
    #[test]
    fn label_notes_come_back_only_after_every_lookup_and_the_patch_succeed() {
        use std::sync::Arc;

        use clap::Parser;
        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;
        use crate::runtime::testing as seam;

        #[derive(Parser)]
        struct Line {
            #[command(flatten)]
            edit: EditArgs,
        }
        let pr = r#"{"number":7,"html_url":"https://forge.test/o/r/pulls/7","labels":[]}"#;
        let routes = |patch: Canned| {
            let fake = FakeTransport::new().fallback(Canned::json(
                404,
                r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#,
            ));
            let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/pulls/7", Canned::json(200, pr));
            let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/labels", |c| {
                testing::paged(c, r#"[{"id":2,"name":"dup"}]"#)
            });
            let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/milestones", |c| {
                testing::paged(c, r#"[{"id":5,"title":"1.0"}]"#)
            });
            Arc::new(testing::on(fake, "PATCH", "/api/v1/repos/o/r/pulls/7", patch))
        };
        let run = |argv: &[&str], fake: Arc<FakeTransport>| {
            seam::install(seam::Seam { transport: fake, git: testing::checkout });
            let globals = GlobalOpts::default();
            let line = Line::try_parse_from(argv).expect("parses");
            let sets = EditSets::check(&line.edit).expect("no contradiction");
            let tokio = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime");
            let result = tokio.block_on(async {
                let rt = Runtime::new(&globals)?;
                edit(&rt, &globals, &line.edit, sets).await
            });
            seam::clear();
            result
        };

        let fake = routes(Canned::json(200, pr));
        let err = run(&["edit", "7", "--remove-label", "dup", "-m", "nope"], fake.clone())
            .expect_err("no milestone is called nope");
        assert!(err.to_string().contains("nope"), "{err}");
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/pulls/7").is_empty());

        let fake = routes(Canned::json(500, r#"{"message":"boom"}"#));
        run(&["edit", "7", "--remove-label", "dup", "-m", "1.0"], fake)
            .expect_err("the PATCH fails");

        let fake = routes(Canned::json(200, pr));
        let (updated, notes, _, _) =
            run(&["edit", "7", "--remove-label", "dup", "-m", "1.0"], fake).expect("edited");
        assert_eq!(updated.number.get(), 7);
        assert_eq!(notes, [r#"label "dup" is not attached; nothing to remove"#]);
    }

    /// Bug this prevents — read from Gitea 28.4's `RemoveReviewRequest`: withdrawing the review
    /// request of someone whose latest approval, change request or request is not a request (who
    /// has already reviewed) or who has none (never asked) does nothing and answers 204, and
    /// `pr edit --remove-reviewer` said nothing of it. Decided as Gitea decides, from the reviews
    /// before the withdrawal: a comment is not a review there, so a request followed by a comment
    /// is still withdrawn.
    #[test]
    fn a_withdrawal_that_withdrew_nothing_says_why() {
        use std::sync::Arc;

        use clap::Parser;
        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;
        use crate::runtime::testing as seam;

        #[derive(Parser)]
        struct Line {
            #[command(flatten)]
            edit: EditArgs,
        }
        let pr = r#"{"number":7,"html_url":"https://forge.test/o/r/pulls/7"}"#;
        // bob was asked and then approved; cy was asked and then commented; dee only commented.
        let reviews = r#"[
            {"id":1,"state":"REQUEST_REVIEW","user":{"login":"bob"}},
            {"id":2,"state":"REQUEST_REVIEW","user":{"login":"cy"}},
            {"id":3,"state":"COMMENT","user":{"login":"dee"}},
            {"id":4,"state":"COMMENT","user":{"login":"cy"}},
            {"id":5,"state":"APPROVED","user":{"login":"Bob"}}
        ]"#;
        let fake = FakeTransport::new().fallback(Canned::json(
            404,
            r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#,
        ));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/pulls/7", Canned::json(200, pr));
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/7/reviews",
            testing::one_page(reviews),
        );
        let fake = Arc::new(testing::on(
            fake,
            "DELETE",
            "/api/v1/repos/o/r/pulls/7/requested_reviewers",
            testing::empty(),
        ));
        seam::install(seam::Seam { transport: fake, git: testing::checkout });
        let globals = GlobalOpts::default();
        let argv = [
            "edit",
            "7",
            "--remove-reviewer",
            "bob",
            "--remove-reviewer",
            "cy",
            "--remove-reviewer",
            "dee",
        ];
        let line = Line::try_parse_from(argv).expect("parses");
        let sets = EditSets::check(&line.edit).expect("no contradiction");
        let tokio =
            tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        let result = tokio.block_on(async {
            let rt = Runtime::new(&globals)?;
            edit(&rt, &globals, &line.edit, sets).await
        });
        seam::clear();
        assert_eq!(
            result.expect("edited").1,
            [
                "bob had already reviewed #7; there was no request to withdraw",
                "dee was not asked to review #7; there was no request to withdraw",
            ]
        );
    }

    /// Bug this prevents: `--remove-reviewer` failing outright when the reviews, read only to
    /// say whether anything was withdrawn, could not be listed. The withdrawal goes ahead; the
    /// note is left out.
    #[test]
    fn a_withdrawal_goes_ahead_when_the_reviews_cannot_be_read() {
        use std::sync::Arc;

        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = FakeTransport::new().fallback(Canned::json(
            404,
            r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#,
        ));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/pulls/7", Canned::json(200, pr));
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/7/reviews",
            Canned::json(500, r#"{"message":"boom"}"#),
        );
        let route = "/api/v1/repos/o/r/pulls/7/requested_reviewers";
        let fake = Arc::new(testing::on(fake, "DELETE", route, testing::empty()));
        let argv = ["pr", "edit", "7", "-R", "o/r", "--remove-reviewer", "bob"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(testing::calls(&fake, "DELETE", route).len(), 1);
    }

    /// Bug this prevents: `pr edit --base B` on a merged pull request reported as done: Gitea
    /// answers it with a success and keeps the base. It is refused before anything is sent.
    #[test]
    fn a_new_base_for_a_merged_pull_request_is_refused() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"closed","merged":true,"base":{"ref":"main"}}"#;
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        ));
        let argv = ["pr", "edit", "7", "--base", "dev", "--title", "x", "-R", "o/r"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("merged"), "{e}");
        assert!(testing::requests(&fake).iter().all(|r| r.starts_with("GET")));
    }

    /// Bug this prevents: `pr edit --title T --add-label L` writing the label before a `PATCH`
    /// that then failed, so the failure hid it. The `PATCH` goes first; a label refused after it
    /// is a step reported with the edit that was done.
    #[test]
    fn pr_edit_patches_first_and_reports_a_refused_label_as_a_step() {
        use std::sync::Arc;

        use gitea_core::ErrorKind;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = |patch: Canned| {
            let fake = testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls/7",
                Canned::json(200, pr),
            );
            let fake = testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/labels",
                testing::one_page(r#"[{"id":3,"name":"bug"}]"#),
            );
            let fake = testing::on(fake, "PATCH", "/api/v1/repos/o/r/pulls/7", patch);
            Arc::new(testing::on(
                fake,
                "POST",
                "/api/v1/repos/o/r/issues/7/labels",
                Canned::json(500, r#"{"message":"boom"}"#),
            ))
        };
        let argv = ["pr", "edit", "7", "--title", "New", "--add-label", "bug", "-R", "o/r"];
        let refused = fake(Canned::json(500, r#"{"message":"boom"}"#));
        testing::run_argv(&argv, refused.clone(), testing::checkout).unwrap_err();
        assert!(testing::calls(&refused, "POST", "/api/v1/repos/o/r/issues/7/labels").is_empty());

        let patched = fake(Canned::json(201, pr));
        let e = testing::run_argv(&argv, patched, testing::checkout).unwrap_err();
        let ErrorKind::PartlyDone { what, failed, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(what, "pull request #7 was updated");
        assert_eq!(failed[0].0, "add the labels");
    }

    /// Bug this prevents: `pr edit --add-label bug` with a token that has `write:repository` but
    /// not `write:issue` failing with nothing to say why a pull request's edit wants an issue
    /// scope. The labels go through the issue's routes; the failure names the scope and the
    /// command.
    #[test]
    fn a_label_step_refused_for_its_scope_names_write_issue_and_the_command() {
        use std::sync::Arc;

        use gitea_core::ErrorKind;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/labels",
            testing::one_page(r#"[{"id":3,"name":"bug"}]"#),
        );
        let refused = r#"{"message":"token does not have at least one of required scope(s), required=[write:issue]"}"#;
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/issues/7/labels",
            Canned::json(403, refused),
        ));
        let argv = ["pr", "edit", "7", "--add-label", "bug", "-R", "o/r"];
        let e = testing::run_argv(&argv, fake, testing::checkout).unwrap_err();
        let ErrorKind::PartlyDone { failed, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        let why = &failed[0].1;
        let said = format!("{} {}", why.reason, why.hint.clone().unwrap_or_default());
        assert!(said.contains("write:issue"), "{said}");
        assert!(
            said.contains("pr edit --add-label/--remove-label needs a token with write:issue"),
            "{said}"
        );
    }

    /// Bug this prevents: `pr edit -m 1.0` answered with the pull request in a third milestone,
    /// put there by somebody else at the same moment, reported as needing write access. It is
    /// said as what it is, naming where the pull request is now. And with nothing else asked,
    /// nothing was applied: the pull request is found, not updated.
    #[test]
    fn a_milestone_somebody_else_chose_is_named() {
        use std::sync::Arc;

        use gitea_core::ErrorKind;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7","milestone":{"id":4,"title":"2.0"}}"#;
        let moved = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7","milestone":{"id":9,"title":"3.0"}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/milestones",
            testing::one_page(r#"[{"id":5,"title":"1.0","state":"open"}]"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(201, moved),
        ));
        let argv = ["pr", "edit", "7", "-m", "1.0", "-R", "o/r"];
        let (result, out) = testing::run_captured(&argv, fake, testing::checkout);
        let e = result.unwrap_err();
        let ErrorKind::PartlyDone { what, failed, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(what, "pull request #7 was found");
        assert!(!out.contains("Updated"), "{out}");
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0].0, "change the milestone");
        assert!(failed[0].1.reason.contains(r#"now in milestone "3.0""#), "{failed:?}");
    }

    /// Bug this prevents: `pr edit -m 1.0` by the pull request's author without write access
    /// reported as done: Gitea answers the `PATCH` with a success having skipped the milestone.
    #[test]
    fn an_edit_whose_milestone_the_server_ignored_fails_naming_the_flag() {
        use std::sync::Arc;

        use gitea_core::ErrorKind;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/milestones",
            testing::one_page(r#"[{"id":4,"title":"1.0","state":"open"}]"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(201, pr),
        ));
        let argv = ["pr", "edit", "7", "-m", "1.0", "-R", "o/r"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        let ErrorKind::PartlyDone { failed, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(failed[0].0, "apply -m/--milestone");
        assert_eq!(
            testing::body(&fake, "PATCH", "/api/v1/repos/o/r/pulls/7"),
            serde_json::json!({"milestone": 4})
        );
    }

    /// Bug this prevents: `pr edit -m ""` doing nothing, because Gitea's pull request route
    /// skips a milestone of 0 for everybody. The clear goes through the issue route on the pull
    /// request's number, which takes 0 as none; a pull request still in its milestone afterwards
    /// fails the command naming the flag.
    #[test]
    fn an_empty_milestone_clears_it_through_the_issue_route() {
        use std::sync::Arc;

        use gitea_core::ErrorKind;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let in_one = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7","milestone":{"id":4,"title":"1.0"}}"#;
        let out = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = |after: &'static str| {
            let reads = std::sync::atomic::AtomicUsize::new(0);
            let fake = testing::on_fn(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls/7",
                move |_| {
                    let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Canned::json(200, if n == 0 { in_one } else { after })
                },
            );
            Arc::new(testing::on(
                fake,
                "PATCH",
                "/api/v1/repos/o/r/issues/7",
                Canned::json(201, r#"{"number":7,"title":"t","state":"open"}"#),
            ))
        };
        let argv = ["pr", "edit", "7", "-m", "", "-R", "o/r"];
        let cleared = fake(out);
        testing::run_argv(&argv, cleared.clone(), testing::checkout).unwrap();
        assert_eq!(
            testing::body(&cleared, "PATCH", "/api/v1/repos/o/r/issues/7"),
            serde_json::json!({"milestone": 0})
        );
        assert!(testing::calls(&cleared, "PATCH", "/api/v1/repos/o/r/pulls/7").is_empty());

        let kept = fake(in_one);
        let e = testing::run_argv(&argv, kept, testing::checkout).unwrap_err();
        let ErrorKind::PartlyDone { failed, .. } = e.kind() else { panic!("{:?}", e.kind()) };
        assert_eq!(failed[0].0, r#"apply -m """#);
    }

    /// Bug this prevents: `pr edit 7 -m ""` on a pull request in no milestone sending
    /// `{"milestone":0}` through the issue route. Nothing is sent; a note says there is none.
    #[test]
    fn clearing_the_milestone_of_a_pull_request_in_none_sends_nothing() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        ));
        let argv = ["pr", "edit", "7", "-m", "", "-R", "o/r"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert!(testing::requests(&fake).iter().all(|r| r.starts_with("GET")));
    }

    /// Bug this prevents: `pr edit --deadline` sent in the `PATCH` at 23:59:59 UTC+13, overdue
    /// thirteen hours early on a server at UTC. It goes through the deadline route an issue
    /// edit uses, which keeps it on its day in the server's zone, and the `PATCH` is not sent.
    #[test]
    fn pr_edit_sets_the_due_date_through_the_deadline_route() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        let deadline = "/api/v1/repos/o/r/issues/7/deadline";
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            deadline,
            Canned::json(201, r#"{"due_date":null}"#),
        ));
        for (flag, want) in [
            (
                &["--deadline", "2026-12-31"][..],
                serde_json::json!({"due_date": "2026-12-31T00:00:00Z"}),
            ),
            (&["--remove-deadline"][..], serde_json::json!({"due_date": null})),
        ] {
            let mut argv = vec!["pr", "edit", "7", "-R", "o/r"];
            argv.extend_from_slice(flag);
            testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
            let calls = testing::calls(&fake, "POST", deadline);
            let sent: serde_json::Value =
                serde_json::from_str(&calls.last().expect("a deadline").body_str()).unwrap();
            assert_eq!(sent, want);
        }
        assert!(testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/pulls/7").is_empty());
    }

    /// Bug this prevents: `pr edit <URL of another repository's pull request>` printing a retry
    /// with no `-R`, which, pasted in the checkout, edits the checkout's pull request 5. A
    /// repository other than the checkout's is named in the retry.
    #[test]
    fn a_retry_for_a_pull_request_named_by_url_names_its_repository() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let at = "/api/v1/repos/acme/other";
        let pr = r#"{"number":5,"title":"t","state":"open","html_url":"https://forge.test/acme/other/pulls/5"}"#;
        let issue = |n: i64| {
            Canned::json(200, format!(r#"{{"number":{n},"title":"t{n}","state":"open"}}"#))
        };
        let fake = testing::on(
            testing::transport(),
            "GET",
            &format!("{at}/pulls/5"),
            Canned::json(200, pr),
        );
        let fake = testing::on(fake, "GET", &format!("{at}/issues/9"), issue(9));
        let fake = testing::on(fake, "GET", &format!("{at}/issues/5"), issue(5));
        let fake = testing::on_fn(fake, "GET", &format!("{at}/issues/5/dependencies"), |c| {
            testing::paged(c, "[]")
        });
        let fake = testing::on_fn(fake, "GET", &format!("{at}/issues/5/blocks"), |c| {
            testing::paged(c, "[]")
        });
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            &format!("{at}/issues/5/blocks"),
            Canned::json(500, r#"{"message":"boom"}"#),
        ));
        let argv = ["pr", "edit", "https://forge.test/acme/other/pulls/5", "--add-blocks", "9"];
        let (result, _) = testing::run_captured(&argv, fake, testing::checkout);
        let e = result.unwrap_err();
        let gitea_core::ErrorKind::PartlyDone { retry, .. } = e.kind() else {
            panic!("{:?}", e.kind())
        };
        assert_eq!(
            retry.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["gea pr edit 5 --add-blocks 9 --host forge.test -R acme/other"]
        );
    }

    /// `pr lock` and `pr timeline` use the issue routes, addressed by the pull request's
    /// number (not its database id), and `pr lock` sends the reason in Gitea's words.
    #[test]
    fn pr_lock_and_timeline_use_the_issue_routes_by_number() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"id":907,"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let issue = r#"{"id":107,"number":7,"title":"t","state":"open","pull_request":{},"html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/issues/7", Canned::json(200, issue));
        let fake = testing::on(fake, "PUT", "/api/v1/repos/o/r/issues/7/lock", testing::empty());
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/7/timeline",
            testing::one_page(
                r#"[{"id":1,"type":"lock","body":"Resolved","user":{"login":"me"}}]"#,
            ),
        ));
        let (result, out) = testing::run_captured(
            &["pr", "lock", "7", "-r", "resolved", "-R", "o/r"],
            fake.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert_eq!(
            testing::body(&fake, "PUT", "/api/v1/repos/o/r/issues/7/lock"),
            serde_json::json!({"lock_reason": "Resolved"})
        );
        assert_eq!(out, "Locked pull request #7 (t)\nhttps://forge.test/o/r/pulls/7\n");
        let (result, out) =
            testing::run_captured(&["pr", "timeline", "7", "-R", "o/r"], fake, testing::checkout);
        result.unwrap();
        assert!(out.contains("locked this as Resolved"), "{out}");
    }

    /// `ready` is a title edit, in both directions, and must be a no-op when nothing would change —
    /// a PATCH that rewrites the title to itself still bumps `updated_at` and emails watchers.
    #[test]
    fn ready_and_undo_are_title_edits_and_no_ops_when_nothing_changes() {
        assert_eq!(common::strip_wip("WIP: Add the thing"), "Add the thing");
        assert_eq!(common::strip_wip("Add the thing"), "Add the thing");
        assert_eq!(common::add_wip("Add the thing"), "WIP: Add the thing");
        assert_eq!(common::add_wip("WIP: Add the thing"), "WIP: Add the thing");
    }

    /// `--maintainer-edit` / `--no-maintainer-edit` patch that one field, and nothing else.
    #[test]
    fn edit_maintainer_edit_switch_patches_only_that_field() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        let fake = Arc::new(testing::on(
            fake,
            "PATCH",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        ));
        for (flags, want) in [
            (&["--maintainer-edit"][..], true),
            (&["--no-maintainer-edit"][..], false),
            // The last one typed wins.
            (&["--no-maintainer-edit", "--maintainer-edit"][..], true),
        ] {
            let mut argv = vec!["pr", "edit", "7", "-R", "o/r"];
            argv.extend_from_slice(flags);
            testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
            let calls = testing::calls(&fake, "PATCH", "/api/v1/repos/o/r/pulls/7");
            let sent: Value =
                serde_json::from_str(&calls.last().expect("a patch").body_str()).unwrap();
            assert_eq!(sent, serde_json::json!({ "allow_maintainer_edit": want }), "{flags:?}");
        }
    }
}
