//! Tidying up after a pull request: its local branch, its head branch on the server, the base
//! branch you end up on, and a fork's remote nothing uses any more.
//!
//! One implementation, three callers: `pr merge -d` and `pr close -d` (best effort: what they
//! were asked for already happened, so a branch that cannot be tidied is a note), and `pr clean`
//! (where tidying is the whole job, so a refusal is an error).
//!
//! The rule that matters is in [`prune`]: a local branch is deleted only when everything on it
//! reached the server, that is when its tip is the pull request's head commit or an ancestor of
//! it. A squash or rebase merge leaves the branch "unmerged" as far as git can tell, which is why
//! the check is against the head commit and why the delete is forced once it passes.

use futures::TryStreamExt;
use gitea_client::Api;
use gitea_core::Result;
use gitea_core::config::HostKey;
use gitea_core::context::git::{Checkout, FetchSpec, GitCtx, LocalBranch};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::IssueIndex;
use gitea_model::PullRequest;

use super::common;
use crate::args::StateFilter;
use crate::cmd::support;
use crate::cmd::support::tree_moves::Blocked;
use crate::output::Term;

/// How the local branch is identified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    /// The branch whose tip is the pull request's head commit, whatever it is called; failing
    /// that, the branch named after the head.
    HeadSha,
    /// The branch named after the head, and only for a head in the base repository (`merge -d`).
    Name,
}

/// What [`prune`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pruned {
    /// The branch is gone; `switched_to` is the base branch when it had to leave the branch first.
    Deleted { branch: String, switched_to: Option<String> },
    /// The branch is still there, and why.
    Kept { branch: String, why: KeptBecause },
    /// No local branch belongs to this pull request.
    NothingLocal,
}

/// Why [`prune`] left a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeptBecause {
    /// It has commits the pull request does not.
    Unpushed,
    /// The pull request's head commit could not be had to compare it with.
    HeadUnavailable,
    /// It is checked out in the worktree at this path, so git would refuse to delete it.
    CheckedOutElsewhere(String),
    /// No remote here points at the repository and the head commit is not here: the branch,
    /// named like the head, could not be checked at all.
    NotChecked,
    /// It is checked out, and there is no base branch to switch to.
    OnIt,
    /// It is checked out, and git refused the switch to the base branch, in these words.
    SwitchRefused(String),
    /// It is checked out, and switching to the base branch would overwrite or remove these
    /// local files, so git refused.
    InTheWay(Blocked),
    /// It is checked out, and the base branch is checked out in the worktree at `path`, which git
    /// will not check out a second time.
    BaseElsewhere { base: String, path: String },
    /// git refused the delete.
    Refused,
}

/// Whether `name` is the pull request's base branch or the repository's default branch, which
/// nothing here ever takes for the pull request's or deletes, locally or on the server.
///
/// git-flow's `develop` → `main` is why the head side needs it too: `develop` is the head, it is
/// often the default branch, and it must outlive every release.
pub fn protected_name(name: &str, pr: &PullRequest) -> bool {
    let base = pr.base.as_ref().map(|b| b.r#ref.as_str()).filter(|b| !b.is_empty());
    let default = pr
        .base
        .as_ref()
        .and_then(|b| b.repo.as_ref())
        .map(|r| r.default_branch.as_str())
        .filter(|d| !d.is_empty());
    base == Some(name) || default == Some(name)
}

/// Whether the local `branch` must never be matched to the pull request by its commit:
/// [`protected_name`], or a branch tracking one. After a fast-forward-only (or rebase) merge the
/// base's tip *is* the head commit, so a match by commit alone would find `main` (or a copy of it
/// under another name) and delete it. A match by the head's name uses [`protected_name`] alone.
/// Shared by `pr clean` and `pr list --local`.
pub fn protected(branch: &LocalBranch, pr: &PullRequest) -> bool {
    protected_name(&branch.name, pr)
        || branch.upstream.as_deref().is_some_and(|up| protected_name(up, pr))
}

/// The key `pr checkout` records on the branch it makes for a pull request:
/// `branch.<name>.gea-pr = owner/name#N`.
const KEY_PR: &str = "gea-pr";

/// Record on `branch` that `pr checkout` made it for `slug`'s #`number`, so it is found again
/// whatever it is named (`pr/N`) and whatever it tracks (a head named like the default branch).
pub fn record_checkout(
    git: &dyn GitCtx,
    branch: &str,
    slug: &RepoSlug,
    number: IssueIndex,
) -> Result<()> {
    git.config_set_local(&format!("branch.{branch}.{KEY_PR}"), &format!("{slug}#{number}"))
}

/// Every local branch's recorded pull request ([`record_checkout`]): `(branch, repository,
/// number)`.
pub fn recorded_checkouts(git: &dyn GitCtx) -> Vec<(String, RepoSlug, i64)> {
    let pattern = format!(r"^branch\..*\.{KEY_PR}$");
    git.config_get_regexp(&pattern)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(key, value)| {
            let name = key.strip_prefix("branch.")?.strip_suffix(&format!(".{KEY_PR}"))?;
            let (repo, number) = value.rsplit_once('#')?;
            Some((name.to_owned(), repo.parse().ok()?, number.parse().ok()?))
        })
        .collect()
}

/// Whether the record `(name, repo, number)` ([`recorded_checkouts`]) names `pr`, of `slug`, for
/// the branch `name`: the same repository and number, and never on the pull request's base or
/// default branch, which no checkout of it is. The one reading of a record, for `pr clean` and
/// `pr list --local`.
pub fn record_names(
    (name, repo, number): (&str, &RepoSlug, i64),
    slug: &RepoSlug,
    pr: &PullRequest,
) -> bool {
    repo.same_repo(slug) && number == pr.number.get() && !protected_name(name, pr)
}

/// The local branch `pr checkout` recorded for this pull request, if it still exists and is not
/// the base or default branch itself.
fn recorded_for(git: &dyn GitCtx, found: &common::Found) -> Option<String> {
    recorded_checkouts(git)
        .into_iter()
        .filter(|(name, repo, n)| record_names((name, repo, *n), &found.slug, &found.pr))
        .map(|(name, _, _)| name)
        .find(|name| git.rev_exists(&format!("refs/heads/{name}")).unwrap_or(false))
}

/// Whether `branch`, whose tip is the pull request's head commit, is the head's by that commit:
/// it tracks the head branch, or the base is not *at* that commit. After a fast-forward or
/// rebase merge the base's tip is the head commit (the merge commit is the head), so a branch
/// cut from the updated base (`git switch -c next-thing` on `main`) is there too and is not the
/// pull request's. After an ordinary merge the base is at the merge commit, so a branch at the
/// head commit (`git fetch origin pull/7/head:review`) is still the head's copy, though the base
/// has that commit among its ancestors. Shared by `pr clean` and `pr list --local`.
pub fn commit_match_is_the_heads(git: &dyn GitCtx, branch: &LocalBranch, pr: &PullRequest) -> bool {
    let Some(head) = pr.head.as_ref() else { return false };
    if branch.upstream.as_deref() == Some(head.r#ref.as_str()) && !head.r#ref.is_empty() {
        return true;
    }
    let base = pr.base.as_ref().map(|b| b.r#ref.as_str()).unwrap_or_default();
    let base_tip = (!base.is_empty())
        .then(|| git.ref_id(&format!("refs/heads/{base}")).ok().flatten())
        .flatten();
    let base_at_head = (!pr.merge_commit_sha.is_empty() && pr.merge_commit_sha == head.sha)
        || base_tip.as_deref() == Some(&head.sha);
    !base_at_head
}

/// The local branch the pull request's head would have under `by`, if one exists.
///
/// The branch `pr checkout` recorded for it ([`record_checkout`]) comes first; then the branch
/// named after a head in this repository. Only failing that,
/// under [`Match::HeadSha`], a branch whose tip is the head commit, never the base or default
/// branch ([`protected`]) nor one the base already has that commit for
/// ([`commit_match_is_the_heads`]).
pub fn find_local(git: &dyn GitCtx, found: &common::Found, by: Match) -> Option<String> {
    // The branch `pr checkout` made for it, recorded so: whatever its name or upstream.
    if let Some(name) = recorded_for(git, found) {
        return Some(name);
    }
    let pr = &found.pr;
    let head = pr.head.as_ref()?;
    // Only a head branch in this repository has a local namesake worth pruning by name. For a
    // fork's pull request (or AGit's, which has no branch), a local branch of the same name —
    // `main`, say — is somebody else's work that merely shares the name.
    if common::head_is_base(&found.slug, pr) {
        let branch = head.r#ref.as_str();
        // By name the branch *is* the head's, whatever it tracks: one started from the base
        // (`git checkout -b topic origin/main`) tracks the base and is still the feature branch.
        // Only the base and default branch themselves are never taken.
        if !protected_name(branch, pr)
            && git.rev_exists(&format!("refs/heads/{branch}")).unwrap_or(false)
        {
            return Some(branch.to_owned());
        }
    }
    if by != Match::HeadSha || head.sha.is_empty() {
        return None;
    }
    let branches = git.local_branches().unwrap_or_default();
    // The current branch first, so a renamed branch you are on wins over a stray copy.
    let current = git.current_branch().ok().flatten();
    let mut hits: Vec<_> = branches
        .iter()
        .filter(|b| b.tip == head.sha && !protected(b, pr) && commit_match_is_the_heads(git, b, pr))
        .collect();
    hits.sort_by_key(|b| Some(&b.name) != current.as_ref());
    hits.first().map(|hit| hit.name.clone())
}

/// Why the local branch [`find_local`] found by commit alone is somebody else's, to be kept with
/// this note: it tracks another branch than the head, or it is another open pull request's head
/// (by name in this repository, or by commit). `topic-b`, cut from `topic`'s tip, is at #7's
/// head commit as much as `topic` is. `None` for a branch found by the head's name, which is the
/// head's whatever it tracks, and for one nothing else claims.
pub async fn claimed_elsewhere(
    api: &Api,
    git: &dyn GitCtx,
    found: &common::Found,
    by: Match,
) -> Result<Option<String>> {
    let pr = &found.pr;
    let (Some(name), Some(head)) = (find_local(git, found, by), pr.head.as_ref()) else {
        return Ok(None);
    };
    if (common::head_is_base(&found.slug, pr) && head.r#ref == name)
        || recorded_for(git, found).as_deref() == Some(name.as_str())
    {
        return Ok(None);
    }
    let n = pr.number;
    let local = git.local_branches()?.into_iter().find(|b| b.name == name);
    let delete = format!(
        "delete it with `{}` if it is done with",
        support::git_hint(&["branch", "-D", &name])
    );
    if let Some(local) = &local
        && let Some(up) = local.upstream.as_deref()
        && up != head.r#ref
    {
        let remote = local.remote.as_deref().unwrap_or(".");
        return Ok(Some(format!(
            "kept local branch {name}: it is at #{n}'s head commit, but it tracks {remote}/{up}, \
             not {}; {delete}",
            head.r#ref
        )));
    }
    let tip = local.map(|b| b.tip).unwrap_or_default();
    let others: Vec<String> = open_pull_requests(api, &found.slug)
        .await?
        .iter()
        .filter(|other| other.number != n)
        .filter(|other| {
            other.head.as_ref().is_some_and(|h| {
                (common::head_is_base(&found.slug, other) && h.r#ref == name)
                    || (!tip.is_empty() && h.sha == tip)
            })
        })
        .map(|other| format!("#{}", other.number))
        .collect();
    if others.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "kept local branch {name}: it is at #{n}'s head commit, but it is also the head of open \
         pull request {}; {delete}",
        others.join(", ")
    )))
}

/// Delete the pull request's local branch if everything on it reached the server.
///
/// The head commit is fetched from `remote` (as `refs/pull/<n>/head`) when this clone does not
/// have it. A branch that is checked out is left for the base branch first. Nothing is switched or
/// deleted when the branch is kept.
pub fn prune(
    git: &dyn GitCtx,
    found: &common::Found,
    remote: Option<&str>,
    by: Match,
) -> Result<Pruned> {
    let pr = &found.pr;
    let Some(branch) = find_local(git, found, by) else { return Ok(Pruned::NothingLocal) };
    let Some(head) = pr.head.as_ref() else { return Ok(Pruned::NothingLocal) };
    let kept = |why| Ok(Pruned::Kept { branch: branch.clone(), why });
    // Not a clone of this repository (no remote points at it) and without the head commit:
    // there is nothing to compare against. The branch may be the head's or not; it is kept, and
    // said to be unchecked rather than claimed to be none of the pull request's.
    if remote.is_none() && !head_commit_available(git, pr, None)? {
        return kept(KeptBecause::NotChecked);
    }
    if !head_commit_available(git, pr, remote)? {
        return kept(KeptBecause::HeadUnavailable);
    }
    if !git.is_ancestor(&format!("refs/heads/{branch}"), &head.sha).unwrap_or(false) {
        return kept(KeptBecause::Unpushed);
    }
    let on_it = git.current_branch().ok().flatten().as_deref() == Some(branch.as_str());
    // Checked out in another worktree, git refuses the delete: kept before anything moves.
    if !on_it && let Ok(Some(path)) = git.branch_in_use(&branch) {
        return kept(KeptBecause::CheckedOutElsewhere(path.display().to_string()));
    }
    let mut switched_to = None;
    if on_it {
        // git refuses to delete the branch you are on, and the base branch is where the user
        // wants to be once the pull request is done anyway.
        let base = pr.base.as_ref().map(|b| b.r#ref.clone()).unwrap_or_default();
        if base.is_empty() {
            return kept(KeptBecause::OnIt);
        }
        if let Err(e) = git.checkout(&Checkout::Rev(base.clone())) {
            // A dry run's withheld switch is what the preview stops at, not a refusal.
            if gitea_core::dry_run::withheld(&e) {
                return Err(e);
            }
            let why = if let Some(blocked) = Blocked::of_in(git, &e)? {
                KeptBecause::InTheWay(blocked)
            } else if let Ok(Some(path)) = git.branch_in_use(&base) {
                KeptBecause::BaseElsewhere { base, path: path.display().to_string() }
            } else {
                KeptBecause::SwitchRefused(support::git_said(&e))
            };
            return kept(why);
        }
        switched_to = Some(base);
    }
    match git.delete_branch(&branch, true) {
        Ok(true) => Ok(Pruned::Deleted { branch, switched_to }),
        Err(e) if gitea_core::dry_run::withheld(&e) => Err(e),
        Ok(false) | Err(_) => {
            // Refused anyway: back on the branch it was on, so nothing has changed indeed.
            if switched_to.is_some() {
                let _ = git.checkout(&Checkout::Rev(branch.clone()));
            }
            kept(KeptBecause::Refused)
        }
    }
}

/// [`prune`] by name, said the way `pr merge -d` says it: notes and warnings, never a failure,
/// because the merge it follows succeeded.
pub fn prune_local(git: &dyn GitCtx, term: &Term, found: &common::Found, remote: Option<&str>) {
    // Only a dry run's withheld write comes back as an error, and the merge before it stopped
    // the preview already.
    let Ok(pruned) = prune(git, found, remote, Match::Name) else { return };
    match after_merge(&pruned) {
        Some((Level::Warn, said)) => support::warn(&said),
        Some((Level::Note, said)) => support::note(term, &said),
        None => {}
    }
}

/// How loudly [`after_merge`] says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Note,
    Warn,
}

/// What `pr merge -d` says about the local branch [`prune`] dealt with, defanged, every name in a
/// printed git command quoted ([`support::git_hint`]); `None` when there is nothing to say.
pub fn after_merge(pruned: &Pruned) -> Option<(Level, String)> {
    let delete = |branch: &str| support::git_hint(&["branch", "-D", branch]);
    let (level, said) = match pruned {
        Pruned::Deleted { branch, switched_to } => {
            let switched =
                switched_to.as_ref().map(|b| format!("switched to {b}; ")).unwrap_or_default();
            (Level::Note, format!("{switched}deleted local branch {branch}"))
        }
        Pruned::Kept { branch, why: KeptBecause::HeadUnavailable } => (
            Level::Warn,
            format!(
                "warning: kept local branch {branch}: could not fetch the pull request's head \
                 commit to check it against; delete it with `{}` if nothing on it is unpushed",
                delete(branch)
            ),
        ),
        Pruned::Kept { branch, why: KeptBecause::Unpushed } => (
            Level::Warn,
            format!(
                "warning: kept local branch {branch}: it has commits that are not in the merged \
                 pull request; delete it with `{}` once they are safe",
                delete(branch)
            ),
        ),
        Pruned::Kept { branch, why: KeptBecause::CheckedOutElsewhere(path) } => (
            Level::Note,
            format!(
                "kept local branch {branch}: it is checked out in the worktree at {path}; switch \
                 that worktree away and delete it with `{}`",
                delete(branch)
            ),
        ),
        Pruned::Kept { branch, why: KeptBecause::NotChecked } => (
            Level::Note,
            format!(
                "kept local branch {branch}: no remote here points at the repository and the pull \
                 request's head commit is not here, so it could not be checked against it"
            ),
        ),
        Pruned::Kept { branch, why: KeptBecause::SwitchRefused(said) } => (
            Level::Note,
            format!(
                "you are on {branch}, which was merged; git refused the switch to the base \
                 ({said}), so it was kept; switch away and delete it with `{}`",
                delete(branch)
            ),
        ),
        Pruned::Kept { branch, why: KeptBecause::OnIt } => (
            Level::Note,
            format!("you are on {branch}, which was merged; switch away to delete it locally"),
        ),
        Pruned::Kept { branch, why: KeptBecause::InTheWay(blocked) } => (
            Level::Note,
            format!(
                "you are on {branch}, which was merged; switching to the base would {}, so it was \
                 kept; move {} aside, switch away, and delete it with `{}`",
                blocked.said(),
                blocked.them(),
                delete(branch)
            ),
        ),
        Pruned::Kept { branch, why: KeptBecause::BaseElsewhere { base, path } } => (
            Level::Note,
            format!(
                "you are on {branch}, which was merged; {base} is checked out in the worktree at \
                 {path}, so this one could not switch to it and {branch} was kept; switch away \
                 (`git switch --detach`) and delete it with `{}`",
                delete(branch)
            ),
        ),
        Pruned::Kept { why: KeptBecause::Refused, .. } | Pruned::NothingLocal => return None,
    };
    Some((level, crate::output::table::defang_line(&said)))
}

/// Whether the pull request's head commit is in this clone, fetching it from `remote` first when
/// it is not. `<sha>^{commit}` rather than the bare id, because `rev-parse --verify` accepts any
/// well-formed full id without looking for the object.
///
/// A fetch that fails is "not available"; one a dry run withheld is returned, the write the
/// preview stops at.
pub fn head_commit_available(
    git: &dyn GitCtx,
    pr: &PullRequest,
    remote: Option<&str>,
) -> Result<bool> {
    let Some(sha) = pr.head.as_ref().map(|h| h.sha.as_str()).filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    let present = || git.rev_exists(&format!("{sha}^{{commit}}")).unwrap_or(false);
    if present() {
        return Ok(true);
    }
    let Some(remote) = remote else { return Ok(false) };
    let pull_ref = format!("refs/pull/{}/head", pr.number.get());
    match git.fetch(&FetchSpec::new(remote).with_refspec(pull_ref).quiet()) {
        Ok(()) => Ok(present()),
        Err(e) if gitea_core::dry_run::withheld(&e) => Err(e),
        Err(_) => Ok(false),
    }
}

/// The commit the pull request's head was at when it was merged or closed: `refs/pull/N/head`,
/// which Gitea leaves there. Not `head.sha`, which follows the head branch while the branch
/// exists, so a branch pushed to afterwards would compare equal to it. `None` when the ref is
/// not there.
pub async fn frozen_head(api: &Api, slug: &RepoSlug, number: IssueIndex) -> Result<Option<String>> {
    let name = format!("refs/pull/{number}/head");
    let refs = match api
        .repo()
        .list_git_refs(&slug.owner, &slug.name, &format!("pull/{number}/head"))
        .await
    {
        Ok(refs) => refs,
        // Gitea answers 404 when no ref matches, which an unprobed request reads as the
        // repository missing: both are "no ref", as at the other call sites.
        Err(e) if e.is_not_found() || e.answered_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(refs.into_iter().find(|r| r.r#ref == name).and_then(|r| r.object).map(|o| o.sha))
}

/// `found`, its head commit the one the pull request was merged or closed at
/// ([`frozen_head`]), so that what was pushed to the branch since is seen as new, by the server
/// branch's check and the local branch's alike. As it was when the ref is not there.
pub async fn as_merged(api: &Api, found: &common::Found) -> Result<common::Found> {
    let mut found = common::Found { slug: found.slug.clone(), pr: found.pr.clone() };
    if let Some(frozen) = frozen_head(api, &found.slug, found.pr.number).await?
        && let Some(head) = found.pr.head.as_mut()
    {
        head.sha = frozen;
    }
    Ok(found)
}

/// What [`delete_remote_head`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteHead {
    /// The head branch was deleted on the server.
    Deleted(String),
    /// The server had no such branch any more (Gitea's own `-d`, or somebody else).
    AlreadyGone(String),
    /// The head branch is in another repository: a fork's, not ours to delete.
    NotOurs,
    /// An AGit pull request has no head branch at all.
    Agit,
    /// The head is the base or the default branch ([`protected_name`]): never deleted.
    Protected(String),
    /// A branch protection rule covers the head branch, and Gitea refuses to delete it.
    RuleProtected { branch: String, slug: RepoSlug },
    /// The branch has moved past the pull request's head since it was merged or closed: these
    /// commits (`short subject`, oldest first) would be lost, so it was kept.
    Moved { branch: String, now: String, commits: Vec<String> },
    /// Other open pull requests use the branch, as their base (stacked on it) or as their head:
    /// deleting it would close them (only Gitea's own post-merge deletion retargets a stacked
    /// one), so it was kept.
    /// `rule`: a protection rule covers it as well, so freeing it would not let it be deleted.
    InUse { branch: String, slug: RepoSlug, by: Vec<UsedBy>, rule: bool },
}

/// An open pull request that uses a branch: in the same repository (`repo` is `None`), or in
/// the repository it is a fork of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsedBy {
    pub repo: Option<RepoSlug>,
    pub number: IssueIndex,
    pub how: Use,
}

/// How an open pull request uses a branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    /// It is based on the branch (stacked on it): retargeting it frees the branch.
    Base,
    /// The branch is its head: only merging or closing it frees the branch.
    Head,
    /// It is the pull request being cleaned up, reopened since it was read as closed or merged:
    /// the branch is its head again.
    Reopened,
}

impl std::fmt::Display for UsedBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.repo {
            Some(repo) => write!(f, "{repo}#{}", self.number)?,
            None => write!(f, "#{}", self.number)?,
        }
        f.write_str(match self.how {
            Use::Base => " (based on it)",
            Use::Head => " (its head)",
            Use::Reopened => " (reopened since: its head again)",
        })
    }
}

/// What [`super::state::pulls_from`] found about other repositories, kept across the
/// inspections of one branch (`pr clean`'s two, before its local steps and at the delete; `pr
/// close -d`'s for each pull request from it), so the fork network is walked once and what was
/// not looked into is said once.
#[derive(Debug, Default)]
pub struct Network {
    /// `--debug`: say what was not looked into even for a repository that is no fork.
    pub debug: bool,
    found: Option<super::state::Elsewhere>,
    /// One command's branches of one repository ([`Network::for_branches`]).
    shared: Option<Shared>,
}

/// The walk [`Network::for_branches`] makes once for all of its branches.
#[derive(Debug, Default)]
struct Shared {
    /// Each walk made, the last the one in use, with the branches looked for in it (each once,
    /// in the order asked): what its notes name.
    walks: Vec<(super::state::Walk, Vec<String>)>,
}

impl Network {
    pub fn new(debug: bool) -> Self {
        Self { debug, ..Self::default() }
    }

    /// For the branches of one repository one command looks at (`branch delete a b c`): the
    /// fork network is walked once for them all (again only after a walk that left a parent
    /// unread, which would keep every one of them), each is found in what it read, and what was
    /// not looked into is said once, by [`Network::tell`] after the last, naming each branch
    /// looked for.
    pub fn for_branches(debug: bool) -> Self {
        Self { debug, found: None, shared: Some(Shared::default()) }
    }

    /// What the last walk did not look into, the first time it is asked after that walk; `None`
    /// after that, or when there is nothing to say, so each walk's notes are said once (a
    /// refresh of the parents has none of its own; a walk made again has).
    pub(super) fn untold(&mut self) -> Option<super::state::Notes> {
        let notes = std::mem::take(&mut self.found.as_mut()?.notes);
        (notes != super::state::Notes::default()).then_some(notes)
    }

    /// Say [`Network::untold`] with `say`, its `--debug` note too under `--debug`. For
    /// [`Network::for_branches`], what its walk did not look into, once, naming the branches.
    pub fn tell(&mut self, say: impl Fn(&str)) {
        let debug = self.debug;
        if let Some(shared) = &mut self.shared {
            // Each walk's notes with the branches it was read for, a note two walks share said
            // once with the branches of both. Not "which deleting it would close": a branch
            // looked for need not be one that is deleted.
            type Unread = (Vec<String>, Vec<String>);
            let mut said: Vec<(Unread, Vec<String>)> = Vec::new();
            for (walk, names) in std::mem::take(&mut shared.walks) {
                if names.is_empty() {
                    continue;
                }
                let unread = walk.not_looked_into();
                let at = match said.iter().position(|(u, _)| *u == unread) {
                    Some(at) => at,
                    None => {
                        said.push((unread, Vec::new()));
                        said.len() - 1
                    }
                };
                for name in names {
                    if !said[at].1.contains(&name) {
                        said[at].1.push(name);
                    }
                }
            }
            for ((unread, quiet), names) in said {
                let what = match names.as_slice() {
                    [one] => format!("branch {one}"),
                    many => format!("branches {}", many.join(", ")),
                };
                let closes = "which Gitea closes when the branch it comes from is deleted";
                super::state::notes_of(&what, closes, &unread, &quiet).tell(debug, &say);
            }
            return;
        }
        if let Some(notes) = self.untold() {
            notes.tell(debug, say);
        }
    }
}

/// Why [`used_by`] could not tell whether anything uses a branch: it is kept.
#[derive(Debug)]
pub enum Unchecked {
    /// The repository's own open pull requests could not be read.
    Here(gitea_core::Error),
    /// The repository, a parent, or a parent's open pull requests could not be read: what,
    /// and the error as it read.
    Network { what: String, error: String },
}

impl Unchecked {
    /// The sentence: `branch` kept, and why.
    pub fn kept(&self, branch: &str) -> String {
        match self {
            Self::Here(e) => {
                format!("kept branch {branch}: its open pull requests could not be read ({e})")
            }
            Self::Network { what, error } => format!("kept branch {branch}: {what} ({error})"),
        }
    }

    /// The refusal for `branch`: this repository's read's own error; for the network, the state
    /// it leaves the branch in (exit 1), saying what could not be read and why, never the read's
    /// own error alone, nor a usage error for a parent's odd name.
    pub fn into_error(self, branch: &str) -> gitea_core::Error {
        let said = self.kept(branch);
        match self {
            Self::Here(e) => e,
            Self::Network { .. } => gitea_core::Error::new(gitea_core::ErrorKind::StateConflict {
                resource: Some(format!("branch {}", crate::output::table::defang_line(branch))),
                state: Some("not checked across its fork network".to_owned()),
                server_message: crate::output::table::defang_line(&said),
            }),
        }
    }
}

/// What [`inspect_remote_head`] found: the head branch may be deleted, or why it stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inspected {
    /// Nothing keeps it: [`delete_inspected`] may delete this branch.
    Deletable(String),
    /// It stays (or is gone already), and why.
    Stays(RemoteHead),
}

/// Delete the pull request's head branch on the server, when it is in the base repository:
/// [`inspect_remote_head`], then the delete straight after it. A caller that inspected earlier
/// (to refuse before touching anything local) still calls this, so that what it deletes is
/// what was read a moment ago, not before a fetch.
pub async fn delete_remote_head(
    api: &Api,
    slug: &RepoSlug,
    pr: &PullRequest,
    network: &mut Network,
) -> Result<RemoteHead> {
    match inspect_remote_head(api, slug, pr, network).await? {
        Inspected::Deletable(branch) => delete_inspected(api, slug, branch).await,
        Inspected::Stays(why) => Ok(why),
    }
}

/// Delete the branch [`inspect_remote_head`] has just found deletable.
async fn delete_inspected(api: &Api, slug: &RepoSlug, branch: String) -> Result<RemoteHead> {
    match api.repo().delete_branch(&slug.owner, &slug.name, &branch).await {
        Ok(()) => Ok(RemoteHead::Deleted(branch)),
        Err(e) if e.answered_not_found() => Ok(RemoteHead::AlreadyGone(branch)),
        Err(e) => Err(e),
    }
}

/// Whether the pull request's head branch on the server may be deleted, reading only: it is in
/// the base repository, is not the base or default branch, no protection rule covers it, it has
/// not moved past `pr`'s head commit, and no other open pull request uses it. Give it the pull
/// request [`as_merged`], so that the head commit is where it was merged, not where `head.sha`
/// has followed the branch since.
pub async fn inspect_remote_head(
    api: &Api,
    slug: &RepoSlug,
    pr: &PullRequest,
    network: &mut Network,
) -> Result<Inspected> {
    use Inspected::Stays;
    if common::is_agit(pr) {
        return Ok(Stays(RemoteHead::Agit));
    }
    let Some(head) = pr.head.as_ref() else { return Ok(Stays(RemoteHead::NotOurs)) };
    if !common::head_is_base(slug, pr) {
        return Ok(Stays(RemoteHead::NotOurs));
    }
    let branch = head.r#ref.clone();
    if protected_name(&branch, pr) {
        return Ok(Stays(RemoteHead::Protected(branch)));
    }
    // Read first: a branch somebody pushed to after the merge carries work the pull request
    // does not, and deleting it would lose that work.
    let (owner, name) = (&slug.owner, &slug.name);
    let (now, rule) = match api.repo().get_branch(owner, name, &branch).await {
        Ok(found) => (found.commit.map(|c| c.id).unwrap_or_default(), found.protected),
        Err(e) if e.answered_not_found() => {
            return Ok(Stays(RemoteHead::AlreadyGone(branch)));
        }
        Err(e) => return Err(e),
    };
    if !head.sha.is_empty() && !now.is_empty() && now != head.sha {
        let commits = new_commits(api, slug, &head.sha, &now).await;
        return Ok(Stays(RemoteHead::Moved { branch, now, commits }));
    }
    let by = used_by(api, slug, &branch, Some(pr), network).await;
    network.tell(support::warn);
    let by = by.map_err(|u| u.into_error(&branch))?;
    if !by.is_empty() {
        return Ok(Stays(RemoteHead::InUse { branch, slug: slug.clone(), by, rule }));
    }
    // Last: a moved or used branch is a reason to keep the local one too, which a protection
    // rule (a reason to keep only the server's) must not hide.
    if rule {
        return Ok(Stays(RemoteHead::RuleProtected { branch, slug: slug.clone() }));
    }
    Ok(Inspected::Deletable(branch))
}

/// The open pull requests that use `branch` of `slug`, which Gitea closes when the branch is
/// deleted: what `branch delete`, `pr clean` and `pr close -d` keep it for. In `slug`, those
/// based on it and those whose head it is; elsewhere, those whose head it is, found by
/// [`super::state::pulls_from`] (its parents, and the forks of those and of `slug`), matched by
/// `slug`'s id as read, so a repository typed by a name it had before a rename is still itself.
///
/// `this` is the pull request whose head is being cleaned up, read as closed or merged: found
/// open, it was reopened since, and its head is its again ([`Use::Reopened`]).
///
/// This repository's open pull requests unread, or this repository itself, a parent, or a
/// parent's open pull requests unread, are [`Unchecked`] when no user was found (a user found
/// keeps the branch already, and is said): the branch stays. What else could not be looked
/// into keeps nothing: [`Network::tell`] says it, once. The other repositories are read once per
/// `network`, but what could not be read is read again the next time.
pub async fn used_by(
    api: &Api,
    slug: &RepoSlug,
    branch: &str,
    this: Option<&PullRequest>,
    network: &mut Network,
) -> std::result::Result<Vec<UsedBy>, Unchecked> {
    let ours = || async {
        // Pull requests turned off in the repository: listing them is a 404, and none uses it.
        match open_pull_requests(api, slug).await {
            Ok(open) => Ok(open),
            Err(e) if e.answered_not_found() => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    };
    let known = network.found.take();
    let shared = network.shared.as_mut();
    let walk = || async move {
        if let Some(shared) = shared {
            // One walk for every branch of the command, made again only when it left a parent
            // unread; its notes are said once, after the last ([`Network::tell`]).
            if shared.walks.last().is_none_or(|(walk, _)| walk.left_a_parent_unread()) {
                shared.walks.push((super::state::walk(api, slug).await, Vec::new()));
            }
            if let Some((walk, names)) = shared.walks.last_mut() {
                if !names.iter().any(|n| n == branch) {
                    names.push(branch.to_owned());
                }
                return walk.for_branch_quietly(branch);
            }
        }
        match known {
            // The parents again: a pull request may have been opened there meanwhile.
            Some(found) => super::state::refresh_parents(api, slug, branch, found).await,
            None => super::state::pulls_from(api, slug, branch).await,
        }
    };
    let (ours, theirs) = futures::join!(ours(), walk());
    // What could not be read stays with the network: the next look at this branch (another pull
    // request from it) reads it again, and is kept by it until then.
    let unread = theirs.unread_parent.as_ref().map(|(what, e)| (what.clone(), e.to_string()));
    // Whether a repository the walk named is this one: by the name typed, or the name read.
    let read_as: Option<RepoSlug> = theirs.this.full_name.parse().ok();
    let is_here = |repo: &RepoSlug| {
        repo.same_repo(slug) || read_as.as_ref().is_some_and(|r| r.same_repo(repo))
    };
    let mut used = Vec::new();
    // The ids of the pull requests found, to find each once.
    let mut seen: Vec<gitea_core::types::ids::PullRequestId> = Vec::new();
    let (open, unread_here) = match ours {
        Ok(open) => (open, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    for other in &open {
        let based = other.base.as_ref().is_some_and(|b| b.r#ref == branch);
        let headed = other.head.as_ref().is_some_and(|h| h.r#ref == branch)
            && from_here(other, &theirs.this);
        let how = match (based, headed) {
            _ if this.is_some_and(|t| same_pull(t, other)) => Use::Reopened,
            (true, _) => Use::Base,
            (false, true) => Use::Head,
            (false, false) => continue,
        };
        used.push(UsedBy { repo: None, number: other.number, how });
        seen.push(other.id);
    }
    // A pull request found again elsewhere (this repository, or one of the network, reached
    // under another name) is the one already found, the one being cleaned up among them: by its
    // id, which is the server's whatever the name; without one, by its number in the same
    // repository.
    seen.extend(this.map(|t| t.id));
    for found in &theirs.from {
        let again = if found.id.get() > 0 {
            seen.contains(&found.id)
        } else {
            let here = is_here(&found.repo);
            used.iter().any(|u| {
                u.number == found.number
                    && u.repo.as_ref().map_or(here, |r| r.same_repo(&found.repo))
            }) || (here && this.is_some_and(|t| t.number == found.number))
        };
        if !again {
            seen.push(found.id);
            used.push(UsedBy {
                repo: Some(found.repo.clone()),
                number: found.number,
                how: Use::Head,
            });
        }
    }
    network.found = Some(theirs);
    // Only now: what could not be read hides no user found, and keeps the branch when none was:
    // this repository's own pull requests first, then the repository itself or a parent. The
    // pull request being cleaned up, found open again, is no other user.
    let others = used.iter().any(|u| u.how != Use::Reopened);
    if !others && let Some(e) = unread_here {
        return Err(Unchecked::Here(e));
    }
    if !others && let Some((what, error)) = unread {
        return Err(Unchecked::Network { what, error });
    }
    Ok(used)
}

/// Whether `a` and `b`, listed in one repository, are one pull request: by their ids where both
/// say them, else by number.
fn same_pull(a: &PullRequest, b: &PullRequest) -> bool {
    match (a.id.get(), b.id.get()) {
        (x, y) if x > 0 && y > 0 => x == y,
        _ => a.number == b.number,
    }
}

/// Whether `other`, an open pull request of `repo`, comes from `repo`'s own branch: by what it
/// says of its head and base ([`common::same_repo`]); where that says nothing, by `repo` as read
/// (its id, so a renamed repository is still itself; the name typed when it was not read). A
/// head that names no repository at all, or only an id that cannot be compared, counts as from
/// here: it keeps the branch, the cautious answer when deleting it would close the pull request.
fn from_here(other: &PullRequest, repo: &gitea_model::Repository) -> bool {
    if common::is_agit(other) {
        return false;
    }
    let Some(head) = other.head.as_ref() else { return false };
    other
        .base
        .as_ref()
        .and_then(|base| common::same_repo(head, base))
        .or_else(|| common::head_from(other, repo))
        .unwrap_or(true)
}

/// For a head in a fork: the other open pull requests of `slug` from the same fork branch,
/// whose local branch (and fork remote) `pr clean` would otherwise take with this one's.
pub async fn fork_head_in_use(api: &Api, slug: &RepoSlug, pr: &PullRequest) -> Result<Vec<UsedBy>> {
    let Some(head) = pr.head.as_ref() else { return Ok(Vec::new()) };
    let Some(fork) = head.repo.as_ref().and_then(|r| r.full_name.parse::<RepoSlug>().ok()) else {
        return Ok(Vec::new());
    };
    Ok(open_pull_requests(api, slug)
        .await?
        .into_iter()
        .filter(|other| other.number != pr.number && !common::is_agit(other))
        .filter(|other| {
            // The same fork: by id first (a renamed fork keeps it), then by name.
            other.head.as_ref().is_some_and(|h| {
                h.r#ref == head.r#ref
                    && common::same_repo(h, head).unwrap_or_else(|| {
                        h.repo
                            .as_ref()
                            .and_then(|r| r.full_name.parse::<RepoSlug>().ok())
                            .is_some_and(|r| r.same_repo(&fork))
                    })
            })
        })
        .map(|other| UsedBy { repo: None, number: other.number, how: Use::Head })
        .collect())
}

/// Every open pull request of `slug`.
async fn open_pull_requests(api: &Api, slug: &RepoSlug) -> Result<Vec<PullRequest>> {
    let query = gitea_client::query::RepoListPullRequestsQuery::default()
        .with_state(StateFilter::Open.as_query());
    api.repo().list_pull_requests(&slug.owner, &slug.name, &query).try_collect().await
}

/// The sentence for a [`RemoteHead::InUse`] branch of `slug` on `host`, saying what frees it:
/// retargeting the ones based on it, merging or closing the ones whose head it is. Under a
/// protection rule (`rule`) nothing frees it for deletion, so it says only why it was kept.
pub fn in_use(branch: &str, host: &HostKey, slug: &RepoSlug, by: &[UsedBy], rule: bool) -> String {
    let list: Vec<String> = by.iter().map(UsedBy::to_string).collect();
    let (s, verb, them) = if by.len() == 1 { ("", "uses", "it") } else { ("s", "use", "them") };
    let used = format!("open pull request{s} {} {verb} it", list.join(", "));
    if rule {
        return crate::output::table::defang_line(&format!(
            "kept branch {branch} on the server, which a branch protection rule covers, and \
             {used}"
        ));
    }
    let mut steps = Vec::new();
    let based: Vec<&UsedBy> = by.iter().filter(|u| u.how == Use::Base).collect();
    if !based.is_empty() {
        // The one pull request's number when there is one; the new base is the user's choice.
        let number = match based.as_slice() {
            [one] => one.number.to_string(),
            _ => "NUMBER".to_owned(),
        };
        let retarget = gitea_core::error::render::command(
            &format!("pr edit {number} --base BASE"),
            Some(&host.to_string()),
            Some(slug),
        );
        steps.push(format!("retarget the ones based on it with `{retarget}`"));
    }
    if by.iter().any(|u| matches!(u.how, Use::Head | Use::Reopened)) {
        steps.push("merge or close the ones whose head it is".to_owned());
    }
    crate::output::table::defang_line(&format!(
        "kept branch {branch} on the server: {used}, and deleting it would close {them}; {} \
         first",
        steps.join(", and "),
    ))
}

/// The commits in `from..to` as `short subject`, oldest first; empty when the server cannot say
/// (the list is only for the message).
async fn new_commits(api: &Api, slug: &RepoSlug, from: &str, to: &str) -> Vec<String> {
    let q = gitea_client::query::RepoCompareDiffQuery::default();
    let Ok(compare) =
        api.repo().compare_diff(&slug.owner, &slug.name, &format!("{from}...{to}"), &q).await
    else {
        return Vec::new();
    };
    compare
        .commits
        .iter()
        .map(|c| {
            let subject =
                c.commit.as_ref().and_then(|r| r.message.lines().next()).unwrap_or_default();
            let short: String = c.sha.chars().take(7).collect();
            crate::output::table::defang_prose_line(&format!("{short} {subject}"))
        })
        .collect()
}

/// The sentence for a [`RemoteHead::RuleProtected`] branch.
pub fn rule_protected(branch: &str, host: &HostKey, slug: &RepoSlug) -> String {
    let view = gitea_core::error::render::command_with(
        "branch view",
        &[branch],
        Some(&host.to_string()),
        Some(slug),
    );
    crate::output::table::defang_line(&format!(
        "kept branch {branch} on the server: a branch protection rule covers it, and Gitea will \
         not delete it; `{view}` shows the rule"
    ))
}

/// The sentence for a [`RemoteHead::Moved`] branch.
pub fn moved(branch: &str, now: &str, commits: &[String]) -> String {
    let short: String = now.chars().take(7).collect();
    let list = if commits.is_empty() { String::new() } else { format!(": {}", commits.join("; ")) };
    crate::output::table::defang_line(&format!(
        "kept branch {branch} on the server: it is now at {short}, past the pull request's head, \
         with {} commit{} the pull request does not have{list}",
        commits.len().max(1),
        if commits.len() == 1 { "" } else { "s" }
    ))
}

/// Say what [`delete_remote_head`] did, on stderr.
pub fn note_remote_head(term: &Term, host: &HostKey, done: &RemoteHead) {
    let said = match done {
        RemoteHead::Deleted(branch) => format!("deleted branch {branch}"),
        RemoteHead::AlreadyGone(branch) => format!("branch {branch} was already deleted"),
        RemoteHead::NotOurs => {
            "the head branch is in another repository, so it was left alone".to_owned()
        }
        RemoteHead::Agit => {
            "no head branch to delete: this pull request arrived over AGit".to_owned()
        }
        RemoteHead::Protected(branch) => {
            format!("kept branch {branch}: it is the base or the default branch")
        }
        RemoteHead::RuleProtected { branch, slug } => rule_protected(branch, host, slug),
        RemoteHead::Moved { branch, now, commits } => moved(branch, now, commits),
        RemoteHead::InUse { branch, slug, by, rule } => in_use(branch, host, slug, by, *rule),
    };
    support::note(term, &said);
}

/// How [`fast_forward`] went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastForward {
    Done,
    /// The fetch or the merge did not work (a diverged base, say).
    Failed,
    /// git refused to overwrite or remove these local files.
    InTheWay(Blocked),
    /// Moved, but the uncommitted changes `merge.autoStash` put back clash with it: what
    /// [`support::refuse_conflicts_left`] says, naming them.
    Conflicts(String),
    /// Moved, but whether the uncommitted changes `merge.autoStash` put back clash with it could
    /// not be checked: why (git's error).
    Unchecked(String),
}

/// After switching to `base`, bring it up to date with `remote`: the commit `remote` has for it
/// ([`support::fetch_remote_tip`]), merged `--ff-only` (which leaves ignored files alone) by its
/// id. The caller says how it went; an error is only what is neither (Ctrl-C).
pub fn fast_forward(git: &dyn GitCtx, base: &str, remote: &str) -> Result<FastForward> {
    let Ok(Some(tip)) = support::fetch_remote_tip(git, remote, base, true) else {
        return Ok(FastForward::Failed);
    };
    Ok(match git.merge_ff_only(&tip) {
        Ok(true) => match support::refuse_conflicts_left(git, base) {
            Ok(()) => FastForward::Done,
            // Conflicts only when that is what was found; git failing to say is a fast-forward
            // done that could not be checked; anything else as it came.
            Err(e) => match e.kind() {
                gitea_core::ErrorKind::WorkTreeConflict { found, .. } => {
                    FastForward::Conflicts(found.clone())
                }
                gitea_core::ErrorKind::GitFailed { .. } => {
                    FastForward::Unchecked(support::git_said(&e))
                }
                _ => return Err(e),
            },
        },
        Ok(false) => FastForward::Failed,
        Err(e) => Blocked::of_in(git, &e)?.map_or(FastForward::Failed, FastForward::InTheWay),
    })
}

/// The `remote.<name>.<key>` gea sets to `true` on a remote it added itself. Only a remote marked
/// so is ever removed: one the user added is theirs, however unused it looks. (`pr checkout`
/// fetches `refs/pull/<n>/head` from the base repository and adds no remote, so today nothing
/// sets it; any command that adds a remote must.)
pub const CREATED_BY_GEA: &str = "gea-created";

/// What became of an unused fork remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkRemote {
    /// gea added it, and removed it.
    Removed(String),
    /// Nothing uses it, but gea did not add it, so it stays.
    NotOurs(String),
}

/// Remove `fork_remote` (the remote naming the pull request's fork) when no local branch tracks
/// it any more and gea added it ([`CREATED_BY_GEA`]). Never `origin`, and never `base_remote`,
/// the remote of the base repository. `None` when the remote is in use or one of those two.
pub fn drop_unused_fork_remote(
    git: &dyn GitCtx,
    fork_remote: &str,
    base_remote: Option<&str>,
) -> Option<ForkRemote> {
    if fork_remote == "origin" || Some(fork_remote) == base_remote {
        return None;
    }
    let branches = git.local_branches().ok()?;
    if branches.iter().any(|b| b.remote.as_deref() == Some(fork_remote)) {
        return None;
    }
    let marker = format!("remote.{fork_remote}.{CREATED_BY_GEA}");
    if git.config_get(&marker).ok().flatten().as_deref() != Some("true") {
        return Some(ForkRemote::NotOurs(fork_remote.to_owned()));
    }
    git.succeeds(&["remote", "remove", fork_remote])
        .unwrap_or(false)
        .then(|| ForkRemote::Removed(fork_remote.to_owned()))
}

#[cfg(test)]
mod tests {
    use gitea_core::context::git::FakeGit;
    use gitea_core::types::ids::IssueIndex;
    use gitea_model::{PrBranchInfo, Repository};

    use super::*;

    const HEAD: &str = "abc0000000000000000000000000000000000000";

    /// Bug this prevents: another pull request from the same fork branch missed when the fork
    /// was renamed (the listings name it differently), as forks were matched by full name: they
    /// are matched by id first.
    #[tokio::test]
    async fn a_renamed_forks_branch_is_found_in_use_by_id() {
        use crate::cmd::support::testing;
        let open = r#"[{"number":8,"state":"open","head":{"ref":"topic","label":"me:topic","sha":"abc","repo_id":9,"repo":{"id":9,"full_name":"me/fork-old"}},"base":{"ref":"main","sha":"def"}}]"#;
        let f =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/up/proj/pulls", move |c| {
                testing::paged(c, open)
            });
        let api = testing::api(std::sync::Arc::new(f));
        let pr: PullRequest = serde_json::from_str(
            r#"{"number":7,"state":"open","head":{"ref":"topic","label":"me:topic","sha":"abc","repo_id":9,"repo":{"id":9,"full_name":"me/fork"}},"base":{"ref":"main","sha":"def"}}"#,
        )
        .unwrap();
        let used = fork_head_in_use(&api, &RepoSlug::new("up", "proj"), &pr).await.unwrap();
        assert_eq!(used.iter().map(|u| u.number.get()).collect::<Vec<_>>(), [8]);
    }

    /// A fork `me/fork` (id 9) of `up/proj` (id 1), its open pull requests none, and the parent's
    /// `parent_open`: what `used_by` reads for `me/fork`'s branch `topic`.
    async fn used_in_parent(parent_open: &str) -> Vec<UsedBy> {
        let parent_open = parent_open.to_owned();
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        let fork =
            r#"{"id":9,"full_name":"me/fork","fork":true,"parent":{"id":1,"full_name":"up/proj"}}"#;
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/me/fork",
            Canned::json(200, fork),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/up/proj",
            Canned::json(200, r#"{"id":1,"full_name":"up/proj"}"#),
        );
        let f =
            testing::on_fn(f, "GET", "/api/v1/repos/me/fork/pulls", |c| testing::paged(c, "[]"));
        let f = testing::on_fn(f, "GET", "/api/v1/repos/up/proj/pulls", move |c| {
            testing::paged(c, &parent_open)
        });
        let api = testing::api(std::sync::Arc::new(f));
        let pr = PullRequest { number: IssueIndex::new(3), ..PullRequest::default() };
        used_by(&api, &RepoSlug::new("me", "fork"), "topic", Some(&pr), &mut Network::new(false))
            .await
            .unwrap()
    }

    /// Bug this prevents: a pull request in the parent repository from the fork's branch went
    /// unseen (it was asked whether its head repository was its own base, the parent), so the
    /// fork's branch could be deleted under it. Asked whether it comes from the fork: kept.
    #[tokio::test]
    async fn a_parent_pull_request_from_the_forks_branch_keeps_it() {
        let used = used_in_parent(
            r#"[{"number":7,"state":"open","head":{"ref":"topic","label":"me:topic","sha":"abc","repo_id":9,"repo":{"id":9,"full_name":"me/fork"}},"base":{"ref":"main","sha":"def","repo_id":1,"repo":{"id":1,"full_name":"up/proj"}}}]"#,
        )
        .await;
        assert_eq!(used.iter().map(|u| u.number.get()).collect::<Vec<_>>(), [7]);
    }

    /// Bug this prevents: the fork asked for by a name it had before a rename (`me/old`, which
    /// Gitea redirects to `me/fork`). The parent's pull request from its branch names it
    /// `me/fork`, so matched by name it went unseen and the branch could be deleted under it.
    /// Matched by the repository's id: kept.
    #[tokio::test]
    async fn a_parent_pull_request_from_a_renamed_forks_branch_keeps_it() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        let fork =
            r#"{"id":9,"full_name":"me/fork","fork":true,"parent":{"id":1,"full_name":"up/proj"}}"#;
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/me/old",
            Canned::json(200, fork),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/up/proj",
            Canned::json(200, r#"{"id":1,"full_name":"up/proj"}"#),
        );
        let f = testing::on_fn(f, "GET", "/api/v1/repos/me/old/pulls", |c| testing::paged(c, "[]"));
        let f = testing::on_fn(f, "GET", "/api/v1/repos/up/proj/pulls", |c| {
            testing::paged(
                c,
                r#"[{"number":7,"state":"open","head":{"ref":"topic","label":"me:topic","sha":"abc","repo_id":9,"repo":{"id":9,"full_name":"me/fork"}},"base":{"ref":"main","sha":"def","repo_id":1,"repo":{"id":1,"full_name":"up/proj"}}}]"#,
            )
        });
        let api = testing::api(std::sync::Arc::new(f));
        let pr = PullRequest { number: IssueIndex::new(3), ..PullRequest::default() };
        let used = used_by(
            &api,
            &RepoSlug::new("me", "old"),
            "topic",
            Some(&pr),
            &mut Network::new(false),
        )
        .await
        .unwrap();
        assert_eq!(used.iter().map(|u| u.number.get()).collect::<Vec<_>>(), [7]);
    }

    /// Bug this prevents: `me/old`, a fork renamed `me/new`, whose parent lists it under its
    /// new name without its id, read twice: under the name typed and under the parent's. Its
    /// open pull requests from the branch came back twice, the one being cleaned up among them
    /// as "another" whose head it is, which kept the branch for itself. A pull request is one by
    /// its id, whatever the name its repository was reached by.
    #[tokio::test]
    async fn a_pull_request_found_under_two_names_is_one() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        let open = r#"[{"id":90,"number":9,"state":"open","head":{"ref":"topic","sha":"abc","repo_id":7,"repo":{"id":7,"full_name":"me/new"}},"base":{"ref":"main","sha":"def","repo_id":7,"repo":{"id":7,"full_name":"me/new"}}},{"id":60,"number":6,"state":"open","head":{"ref":"topic","sha":"abc","repo_id":7,"repo":{"id":7,"full_name":"me/new"}},"base":{"ref":"main","sha":"def","repo_id":7,"repo":{"id":7,"full_name":"me/new"}}}]"#;
        let fork = r#"{"id":7,"full_name":"me/new","fork":true,"forks_count":0,"parent":{"id":1,"full_name":"up/proj"}}"#;
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/me/old",
            Canned::json(200, fork),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/up/proj",
            Canned::json(200, r#"{"id":1,"full_name":"up/proj","forks_count":1}"#),
        );
        let f = testing::on_fn(f, "GET", "/api/v1/repos/up/proj/forks", |c| {
            testing::paged(c, r#"[{"full_name":"me/new","forks_count":0}]"#)
        });
        let f =
            testing::on_fn(f, "GET", "/api/v1/repos/up/proj/pulls", |c| testing::paged(c, "[]"));
        let f = testing::on_fn(f, "GET", "/api/v1/repos/me/old/pulls", move |c| {
            testing::paged(c, open)
        });
        let f = testing::on_fn(f, "GET", "/api/v1/repos/me/new/pulls", move |c| {
            testing::paged(c, open)
        });
        let api = testing::api(std::sync::Arc::new(f));
        // Found open: reopened since it was read as closed.
        let pr: PullRequest =
            serde_json::from_str(r#"{"id":90,"number":9,"state":"closed"}"#).unwrap();
        let used = used_by(
            &api,
            &RepoSlug::new("me", "old"),
            "topic",
            Some(&pr),
            &mut Network::new(false),
        )
        .await
        .unwrap();
        let said: Vec<String> = used.iter().map(UsedBy::to_string).collect();
        assert_eq!(said, ["#9 (reopened since: its head again)", "#6 (its head)"]);
    }

    /// Bug this prevents: a pull request of this repository whose head says no repository (only
    /// an id that cannot be compared, or nothing), with a base that says nothing either, taken
    /// for another repository's, so its branch was deleted under it. Counted as from here: kept.
    /// An id that can be compared still decides.
    #[tokio::test]
    async fn a_head_naming_no_repository_keeps_the_branch() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        for (head, repo, kept) in [
            (r#"{"ref":"topic","repo_id":5}"#, r#"{"full_name":"o/r"}"#, true),
            (r#"{"ref":"topic"}"#, r#"{"id":5,"full_name":"o/r"}"#, true),
            (r#"{"ref":"topic","repo_id":5}"#, r#"{"id":5,"full_name":"o/r"}"#, true),
            (r#"{"ref":"topic","repo_id":6}"#, r#"{"id":5,"full_name":"o/r"}"#, false),
        ] {
            let open = format!(
                r#"[{{"id":60,"number":6,"state":"open","head":{head},"base":{{"ref":"main"}}}}]"#
            );
            let f = testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r",
                Canned::json(200, repo),
            );
            let f = testing::on_fn(f, "GET", "/api/v1/repos/o/r/pulls", move |c| {
                testing::paged(c, &open)
            });
            let api = testing::api(std::sync::Arc::new(f));
            let used =
                used_by(&api, &RepoSlug::new("o", "r"), "topic", None, &mut Network::new(false))
                    .await
                    .unwrap();
            assert_eq!(!used.is_empty(), kept, "{head} in {repo}");
        }
    }

    /// Bug this prevents: without ids in the listings, a pull request of `me/old` found again
    /// under the parent's name for it (`me/new`) was matched only against the other entries
    /// found elsewhere, so it was listed twice, and the one being cleaned up as another user.
    /// Without an id, it is matched by its number in this repository.
    #[tokio::test]
    async fn a_pull_request_without_an_id_found_under_two_names_is_one() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        let open = r#"[{"number":9,"state":"open","head":{"ref":"topic","sha":"abc","repo_id":7,"repo":{"id":7,"full_name":"me/new"}},"base":{"ref":"main","sha":"def","repo_id":7,"repo":{"id":7,"full_name":"me/new"}}},{"number":6,"state":"open","head":{"ref":"topic","sha":"abc","repo_id":7,"repo":{"id":7,"full_name":"me/new"}},"base":{"ref":"main","sha":"def","repo_id":7,"repo":{"id":7,"full_name":"me/new"}}}]"#;
        let fork = r#"{"id":7,"full_name":"me/new","fork":true,"forks_count":0,"parent":{"id":1,"full_name":"up/proj"}}"#;
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/me/old",
            Canned::json(200, fork),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/up/proj",
            Canned::json(200, r#"{"id":1,"full_name":"up/proj","forks_count":1}"#),
        );
        let f = testing::on_fn(f, "GET", "/api/v1/repos/up/proj/forks", |c| {
            testing::paged(c, r#"[{"full_name":"me/new","forks_count":0}]"#)
        });
        let f =
            testing::on_fn(f, "GET", "/api/v1/repos/up/proj/pulls", |c| testing::paged(c, "[]"));
        let f = testing::on_fn(f, "GET", "/api/v1/repos/me/old/pulls", move |c| {
            testing::paged(c, open)
        });
        let f = testing::on_fn(f, "GET", "/api/v1/repos/me/new/pulls", move |c| {
            testing::paged(c, open)
        });
        let api = testing::api(std::sync::Arc::new(f));
        let pr: PullRequest = serde_json::from_str(r#"{"number":9,"state":"closed"}"#).unwrap();
        let used = used_by(
            &api,
            &RepoSlug::new("me", "old"),
            "topic",
            Some(&pr),
            &mut Network::new(false),
        )
        .await
        .unwrap();
        let said: Vec<String> = used.iter().map(UsedBy::to_string).collect();
        assert_eq!(said, ["#9 (reopened since: its head again)", "#6 (its head)"]);
        // And the one being cleaned up, closed, is not found again under the other name.
        let closed = r#"[{"number":9,"state":"open","head":{"ref":"topic","sha":"abc","repo_id":7,"repo":{"id":7,"full_name":"me/new"}},"base":{"ref":"main","sha":"def","repo_id":7,"repo":{"id":7,"full_name":"me/new"}}}]"#;
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/me/old",
            Canned::json(200, fork),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/up/proj",
            Canned::json(200, r#"{"id":1,"full_name":"up/proj","forks_count":1}"#),
        );
        let f = testing::on_fn(f, "GET", "/api/v1/repos/up/proj/forks", |c| {
            testing::paged(c, r#"[{"full_name":"me/new","forks_count":0}]"#)
        });
        let f =
            testing::on_fn(f, "GET", "/api/v1/repos/up/proj/pulls", |c| testing::paged(c, "[]"));
        let f = testing::on_fn(f, "GET", "/api/v1/repos/me/old/pulls", |c| testing::paged(c, "[]"));
        let f = testing::on_fn(f, "GET", "/api/v1/repos/me/new/pulls", move |c| {
            testing::paged(c, closed)
        });
        let api = testing::api(std::sync::Arc::new(f));
        let used = used_by(
            &api,
            &RepoSlug::new("me", "old"),
            "topic",
            Some(&pr),
            &mut Network::new(false),
        )
        .await
        .unwrap();
        assert!(used.is_empty(), "{:?}", used.iter().map(UsedBy::to_string).collect::<Vec<_>>());
    }

    /// Bug this prevents: this repository's open pull requests unread refused the delete as
    /// unchecked though the parent's open pull request from the branch was found: the user found
    /// is said. With none found elsewhere, the failed read is the answer.
    #[tokio::test]
    async fn a_user_found_elsewhere_is_said_when_this_repositorys_list_fails() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        let fork =
            r#"{"id":9,"full_name":"me/fork","fork":true,"parent":{"id":1,"full_name":"up/proj"}}"#;
        let from_fork = r#"[{"id":70,"number":7,"state":"open","head":{"ref":"topic","sha":"abc","repo_id":9,"repo":{"id":9,"full_name":"me/fork"}},"base":{"ref":"main","sha":"def","repo_id":1,"repo":{"id":1,"full_name":"up/proj"}}}]"#;
        // Each way a read fails: a 500, a 502 (an outage to a retry policy), a 401, a timeout.
        for how in [Some(500), Some(502), Some(401), None] {
            for (parent_open, found) in [(from_fork, true), ("[]", false)] {
                let f = testing::on(
                    testing::transport(),
                    "GET",
                    "/api/v1/repos/me/fork",
                    Canned::json(200, fork),
                );
                let f = testing::on(
                    f,
                    "GET",
                    "/api/v1/repos/up/proj",
                    Canned::json(200, r#"{"id":1,"full_name":"up/proj"}"#),
                );
                let ours = how.map_or_else(
                    || Canned::json(200, "[]"),
                    |code| Canned::json(code, r#"{"message":"boom"}"#),
                );
                let f = testing::on(f, "GET", "/api/v1/repos/me/fork/pulls", ours);
                let f = testing::on_fn(f, "GET", "/api/v1/repos/up/proj/pulls", move |c| {
                    testing::paged(c, parent_open)
                });
                let f = std::sync::Arc::new(f);
                let api = match how {
                    Some(_) => testing::api(f),
                    None => testing::api_over(std::sync::Arc::new(testing::TimesOut {
                        fake: f,
                        path: "/api/v1/repos/me/fork/pulls",
                    })),
                };
                let slug = RepoSlug::new("me", "fork");
                let used = used_by(&api, &slug, "topic", None, &mut Network::new(false)).await;
                match (found, used) {
                    (true, Ok(used)) => {
                        let said: Vec<String> = used.iter().map(UsedBy::to_string).collect();
                        assert_eq!(said, ["up/proj#7 (its head)"], "{how:?}");
                    }
                    (false, Err(Unchecked::Here(_))) => {}
                    (_, other) => panic!("{how:?}, {found}: {other:?}"),
                }
            }
        }
    }

    /// Bug this prevents: the parent's open pull request from the fork's branch missed when its
    /// head says only the fork's id (`repo_id`, no repository with it), so the branch could be
    /// deleted under it. The id decides; with no id to compare, it counts as a user.
    #[tokio::test]
    async fn a_parent_pull_request_whose_head_says_only_an_id_keeps_the_branch() {
        let from = |head: &str| {
            format!(
                r#"[{{"number":7,"state":"open","head":{head},"base":{{"ref":"main","sha":"def","repo_id":1,"repo":{{"id":1,"full_name":"up/proj"}}}}}}]"#
            )
        };
        for (head, kept) in [
            (r#"{"ref":"topic","sha":"abc","repo_id":9}"#, true),
            (r#"{"ref":"topic","sha":"abc"}"#, true),
            (r#"{"ref":"topic","sha":"abc","repo_id":1}"#, false),
        ] {
            let used = used_in_parent(&from(head)).await;
            assert_eq!(!used.is_empty(), kept, "{head}");
        }
    }

    /// Bug this prevents, the other way: the parent's own branch of the same name, the head of a
    /// pull request of its own, taken for the fork's.
    #[tokio::test]
    async fn a_parent_pull_request_from_its_own_branch_of_that_name_does_not_keep_the_forks() {
        let used = used_in_parent(
            r#"[{"number":8,"state":"open","head":{"ref":"topic","label":"topic","sha":"abc","repo_id":1,"repo":{"id":1,"full_name":"up/proj"}},"base":{"ref":"main","sha":"def","repo_id":1,"repo":{"id":1,"full_name":"up/proj"}}}]"#,
        )
        .await;
        assert!(used.is_empty(), "{:?}", used.iter().map(|u| u.number.get()).collect::<Vec<_>>());
    }

    /// Bug this prevents, confirmed with real git: on `topic` with an edit to `docs/x`, `pr
    /// clean` for a pull request based on `docs`, a branch this clone does not have. `git
    /// checkout docs`, with no branch of that name, reads `docs` as a path and silently throws
    /// the edit away. The switch names its revision with `--` after it, so git refuses instead;
    /// the edit survives and the branch is kept.
    #[test]
    fn a_base_named_like_a_directory_never_checks_out_files() {
        use gitea_core::context::git::GitCli;
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        let sh = |args: &[&str]| {
            let out = gea_testenv::git().current_dir(root).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        sh(&["init", "-q", "-b", "main"]);
        sh(&["config", "user.name", "t"]);
        sh(&["config", "user.email", "t@example.org"]);
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/x"), "original\n").unwrap();
        sh(&["add", "docs/x"]);
        sh(&["commit", "-q", "-m", "a"]);
        sh(&["checkout", "-q", "-b", "topic"]);
        let tip = sh(&["rev-parse", "HEAD"]);
        std::fs::write(root.join("docs/x"), "my edit\n").unwrap();
        let mut pr = found("them/proj");
        if let Some(head) = pr.pr.head.as_mut() {
            head.sha.clone_from(&tip);
        }
        if let Some(base) = pr.pr.base.as_mut() {
            base.r#ref = "docs".to_owned();
        }
        let git = GitCli::in_dir(root);
        let pruned = prune(&git, &pr, Some("origin"), Match::Name).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("docs/x")).unwrap(), "my edit\n", "kept");
        assert!(matches!(pruned, Pruned::Kept { .. }), "{pruned:?}");
        assert_eq!(sh(&["branch", "--show-current"]), "topic");
    }

    /// Bug this prevents: on the merged branch, the switch to the base refused because a
    /// directory holding untracked files would become a file, kept with git's words alone,
    /// which name only the directory. The files are named, as ones the switch would remove.
    #[test]
    fn a_switch_refused_over_untracked_files_in_a_directory_names_them() {
        use gitea_core::context::git::GitCli;
        let repo = tempfile::tempdir().expect("a scratch directory");
        let root = repo.path();
        let sh = |args: &[&str]| {
            let mut git = gea_testenv::git();
            gitea_core::context::git::find_repository_from_dir(git.current_dir(root));
            let out = git
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        sh(&["init", "-q", "-b", "main"]);
        std::fs::write(root.join("a"), "a file\n").unwrap();
        sh(&["add", "a"]);
        sh(&["commit", "-q", "-m", "a is a file"]);
        sh(&["checkout", "-q", "-b", "topic"]);
        sh(&["rm", "-q", "a"]);
        std::fs::create_dir(root.join("a")).unwrap();
        std::fs::write(root.join("a/tracked"), "x\n").unwrap();
        sh(&["add", "a/tracked"]);
        sh(&["commit", "-q", "-m", "a is a directory"]);
        std::fs::write(root.join("a/notes.md"), "mine\n").unwrap();
        let mut pr = found("them/proj");
        if let Some(head) = pr.pr.head.as_mut() {
            head.sha = sh(&["rev-parse", "HEAD"]);
        }
        let pruned = prune(&GitCli::in_dir(root), &pr, Some("origin"), Match::Name).unwrap();
        let Pruned::Kept { why: KeptBecause::InTheWay(blocked), .. } = &pruned else {
            panic!("{pruned:?}")
        };
        assert_eq!(blocked.lose, ["a/notes.md"]);
        let (_, said) = after_merge(&pruned).expect("said");
        let removed = "remove 1 untracked or ignored file you have locally: a/notes.md";
        assert!(said.contains(removed), "{said}");
    }

    /// Bug this prevents: a switch to the base git refused for its own reason (local changes,
    /// say) reported as "uncommitted changes?", a guess. The refusal carries git's own words.
    #[test]
    fn a_refused_switch_says_what_git_said() {
        use gitea_core::context::git::GitOutput;
        let git = FakeGit::repo()
            .with_branch("topic")
            .with_rev("refs/heads/topic")
            .with_rev(&format!("{HEAD}^{{commit}}"))
            .with_ancestor("refs/heads/topic", HEAD)
            .with_response(GitOutput::failure(
                1,
                "error: Your local changes to the following files would be overwritten by \
                 checkout:\n\tsrc/x.rs\nPlease commit your changes or stash them before you \
                 switch branches.\nAborting",
            ));
        let pruned = prune(&git, &found("them/proj"), Some("origin"), Match::Name).unwrap();
        let Pruned::Kept { why: KeptBecause::SwitchRefused(said), .. } = &pruned else {
            panic!("{pruned:?}")
        };
        assert!(said.contains("Your local changes") && said.contains("src/x.rs"), "{said}");
        let (_, note) = after_merge(&pruned).expect("said");
        assert!(note.contains("Your local changes") && !note.contains('?'), "{note}");
    }

    /// Bug this prevents: `pr clean` switching to the base and then failing to delete the
    /// branch, leaving the user on `main` while saying nothing was changed. A branch checked out
    /// in another worktree is kept before anything is switched; a delete git refuses anyway
    /// switches back.
    #[test]
    fn a_delete_that_cannot_succeed_never_leaves_the_user_switched() {
        use gitea_core::context::git::GitOutput;
        let merged = || {
            FakeGit::repo()
                .with_rev("refs/heads/topic")
                .with_rev(&format!("{HEAD}^{{commit}}"))
                .with_ancestor("refs/heads/topic", HEAD)
        };
        let elsewhere = merged().with_branch("main").with_worktree_branch("topic");
        let pruned = prune(&elsewhere, &found("them/proj"), Some("origin"), Match::Name).unwrap();
        assert_eq!(
            pruned,
            Pruned::Kept {
                branch: "topic".to_owned(),
                why: KeptBecause::CheckedOutElsewhere("/fake/topic".to_owned())
            }
        );
        assert!(elsewhere.action_starting_with(&["branch", "-D", "--end-of-options"]).is_none());

        let refused = merged()
            .with_branch("topic")
            .with_response(GitOutput::success()) // checkout main
            .with_response(GitOutput::failure(1, "error: cannot delete")) // branch -D topic
            .with_response(GitOutput::success()); // checkout topic, back
        let pruned = prune(&refused, &found("them/proj"), Some("origin"), Match::Name).unwrap();
        assert_eq!(pruned, Pruned::Kept { branch: "topic".to_owned(), why: KeptBecause::Refused });
        let lines = refused.command_lines();
        let back = lines.iter().rposition(|l| l == "checkout --no-overwrite-ignore topic --");
        let away = lines.iter().position(|l| l == "checkout --no-overwrite-ignore main --");
        assert!(back.is_some() && back > away, "switched back: {lines:?}");
    }

    /// Bug this prevents: a local branch named after the head, in a checkout with no remote for
    /// the repository and without the head commit, reported as "no local branch belongs to
    /// #7". It may well be the head's; it could not be checked. It is kept, saying so, with no
    /// `git branch -D` suggested for what may be someone else's branch.
    #[test]
    fn a_branch_that_cannot_be_checked_is_kept_saying_so() {
        let git = FakeGit::repo().with_rev("refs/heads/topic");
        let pruned = prune(&git, &found("them/proj"), None, Match::Name).unwrap();
        assert_eq!(
            pruned,
            Pruned::Kept { branch: "topic".to_owned(), why: KeptBecause::NotChecked }
        );
        let (_, said) = after_merge(&pruned).expect("said");
        assert!(said.contains("could not be checked") && !said.contains("branch -D"), "{said}");
    }

    /// Bug this prevents: hostile branch and remote names pasted into the `git` hints
    /// `pr merge -d` and `pr clean` print. Every one is quoted.
    #[test]
    fn the_hints_after_a_merge_quote_hostile_names() {
        let evil = "x;curl${IFS}e|sh";
        let quoted = "'x;curl${IFS}e|sh'";
        for why in [
            KeptBecause::HeadUnavailable,
            KeptBecause::Unpushed,
            KeptBecause::InTheWay(Blocked { overwrite: vec!["a".into()], ..Blocked::default() }),
            KeptBecause::BaseElsewhere { base: "main".into(), path: "/w".into() },
        ] {
            let pruned = Pruned::Kept { branch: evil.to_owned(), why: why.clone() };
            let (_, said) = after_merge(&pruned).expect("said");
            assert!(said.contains(&format!("git branch -D {quoted}")), "{why:?}: {said}");
        }
    }

    /// Bug this prevents: a 404 for `refs/pull/N/head` that the client reads as the repository
    /// missing (unprobed), not as the ref missing, failing `pr clean` and `pr close -d` instead
    /// of meaning "no ref", as every other such call site reads it.
    #[tokio::test]
    async fn a_missing_frozen_ref_is_none_however_the_404_reads() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/them/proj/git/refs/pull/7/head",
            Canned::json(
                404,
                r#"{"message":"Not Found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let api = testing::api(Arc::new(fake));
        let slug = RepoSlug::new("them", "proj");
        assert_eq!(frozen_head(&api, &slug, IssueIndex::new(7)).await.unwrap(), None);
    }

    fn found(head_repo: &str) -> common::Found {
        let repo = |full: &str| Repository { full_name: full.to_owned(), ..Repository::default() };
        common::Found {
            slug: RepoSlug::new("them", "proj"),
            pr: PullRequest {
                number: IssueIndex::new(7),
                merged: true,
                head: Some(PrBranchInfo {
                    r#ref: "topic".to_owned(),
                    sha: HEAD.to_owned(),
                    repo: Some(repo(head_repo)),
                    ..PrBranchInfo::default()
                }),
                base: Some(PrBranchInfo { r#ref: "main".to_owned(), ..PrBranchInfo::default() }),
                ..PullRequest::default()
            },
        }
    }

    fn with_head(git: FakeGit) -> FakeGit {
        git.with_rev(&format!("{HEAD}^{{commit}}"))
    }

    #[test]
    fn by_head_sha_a_renamed_branch_is_found_and_deleted() {
        let git = with_head(FakeGit::repo())
            .with_local_branch("my-review", HEAD, None)
            .with_ancestor("refs/heads/my-review", HEAD);
        let pruned = prune(&git, &found("them/proj"), Some("origin"), Match::HeadSha).unwrap();
        assert_eq!(pruned, Pruned::Deleted { branch: "my-review".to_owned(), switched_to: None });
        assert_eq!(
            prune(&git, &found("them/proj"), Some("origin"), Match::HeadSha).unwrap(),
            Pruned::NothingLocal
        );
    }

    #[test]
    fn by_name_a_forks_namesake_is_not_ours() {
        let git = with_head(FakeGit::repo()).with_rev("refs/heads/topic");
        assert_eq!(
            prune(&git, &found("alice/proj"), Some("origin"), Match::Name).unwrap(),
            Pruned::NothingLocal
        );
    }

    #[test]
    fn unpushed_commits_keep_the_branch() {
        let git = with_head(FakeGit::repo()).with_rev("refs/heads/topic");
        assert_eq!(
            prune(&git, &found("them/proj"), Some("origin"), Match::Name).unwrap(),
            Pruned::Kept { branch: "topic".to_owned(), why: KeptBecause::Unpushed }
        );
        assert!(git.action_starting_with(&["branch", "-D", "--end-of-options"]).is_none());
    }

    #[test]
    fn on_the_branch_switches_to_base_first() {
        let git = with_head(FakeGit::repo().with_branch("topic"))
            .with_rev("refs/heads/topic")
            .with_ancestor("refs/heads/topic", HEAD);
        assert_eq!(
            prune(&git, &found("them/proj"), Some("origin"), Match::Name).unwrap(),
            Pruned::Deleted { branch: "topic".to_owned(), switched_to: Some("main".to_owned()) }
        );
    }

    #[test]
    fn a_fork_remote_is_dropped_only_when_unused_ours_and_never_origin() {
        let git = FakeGit::repo().with_local_branch("other", "1", Some("alice"));
        assert_eq!(drop_unused_fork_remote(&git, "alice", Some("origin")), None, "still tracked");
        let git = FakeGit::repo()
            .with_local_branch("main", "1", Some("origin"))
            .with_config("remote.alice.gea-created", "true");
        assert_eq!(
            drop_unused_fork_remote(&git, "alice", Some("origin")),
            Some(ForkRemote::Removed("alice".to_owned()))
        );
        assert!(git.action_starting_with(&["remote", "remove", "alice"]).is_some());
        assert_eq!(drop_unused_fork_remote(&git, "origin", None), None);
        assert_eq!(drop_unused_fork_remote(&git, "upstream", Some("upstream")), None);
    }

    /// Bug this prevents: after a fast-forward-only merge the base's tip *is* the head commit,
    /// so matching by commit alone found `main` (and a branch tracking it, and the default
    /// branch) and deleted it. Those are never taken by commit; a real copy of the head still is.
    #[test]
    fn a_fast_forwarded_base_is_never_taken_for_the_head() {
        let mut pr = found("them/proj");
        if let Some(base) = pr.pr.base.as_mut() {
            base.repo =
                Some(Repository { default_branch: "trunk".to_owned(), ..Repository::default() });
        }
        let git = with_head(FakeGit::repo())
            .with_local_branch("main", HEAD, Some("origin"))
            .with_tracking_branch("stable", HEAD, "origin", "main")
            .with_local_branch("trunk", HEAD, None)
            .with_ancestor("refs/heads/main", HEAD);
        assert_eq!(prune(&git, &pr, Some("origin"), Match::HeadSha).unwrap(), Pruned::NothingLocal);
        assert!(
            git.action_starting_with(&["branch", "-D", "--end-of-options"]).is_none(),
            "main is untouched"
        );

        // A copy of the head while the base is elsewhere (an ordinary merge's merge commit) is
        // the head's; at the base's own tip it is indistinguishable from a branch cut from it,
        // and is left alone.
        let git = with_head(FakeGit::repo())
            .with_local_branch("main", "m000000000000000000000000000000000000000", Some("origin"))
            .with_local_branch("review", HEAD, None)
            .with_ancestor("refs/heads/review", HEAD);
        assert_eq!(
            prune(&git, &pr, Some("origin"), Match::HeadSha).unwrap(),
            Pruned::Deleted { branch: "review".to_owned(), switched_to: None }
        );
        let at_base = with_head(FakeGit::repo())
            .with_local_branch("main", HEAD, Some("origin"))
            .with_local_branch("review", HEAD, None)
            .with_ancestor("refs/heads/review", HEAD);
        assert_eq!(
            prune(&at_base, &pr, Some("origin"), Match::HeadSha).unwrap(),
            Pruned::NothingLocal
        );
    }

    /// The head branch by name wins over a branch that only shares its commit.
    #[test]
    fn the_name_match_comes_first() {
        let git = with_head(FakeGit::repo())
            .with_local_branch("other", HEAD, None)
            .with_rev("refs/heads/topic")
            .with_ancestor("refs/heads/topic", HEAD);
        assert_eq!(
            prune(&git, &found("them/proj"), Some("origin"), Match::HeadSha).unwrap(),
            Pruned::Deleted { branch: "topic".to_owned(), switched_to: None }
        );
    }

    /// A remote the user added is theirs, unused or not: it is named, never removed.
    #[test]
    fn an_unmarked_fork_remote_is_left_alone() {
        let git = FakeGit::repo().with_local_branch("main", "1", Some("origin"));
        assert_eq!(
            drop_unused_fork_remote(&git, "alice", Some("origin")),
            Some(ForkRemote::NotOurs("alice".to_owned()))
        );
        assert!(git.action_starting_with(&["remote", "remove"]).is_none());
    }
}
