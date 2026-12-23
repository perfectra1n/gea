//! Finding a pull request, and the words used to describe one.
//!
//! # How a pull request is named
//!
//! Every `gea pr` verb takes the same optional selector, and it accepts four shapes because those
//! are the four things people have to hand:
//!
//! | you type | what happens |
//! | --- | --- |
//! | `42`, `#42` | that number |
//! | `https://…/pulls/42` | that number, in the repository the URL names |
//! | `my-branch` | the pull request whose head is that branch, in this repository (a fork's as `owner:branch`) |
//! | *nothing* | the pull request for the branch you are on |
//!
//! The last one is the whole reason this group exists. `gea pr merge` in a checkout, with no
//! argument, is the single most common thing anybody will type at this tool.
//!
//! # Drafts are a title prefix
//!
//! Gitea has **no draft field and no `ready` endpoint**. A pull request is a draft when its title
//! starts with one of the instance's work-in-progress prefixes — `WIP:` or `[WIP]` by default,
//! configurable as `repository.pull-request.WORK_IN_PROGRESS_PREFIXES`. `PullRequest.draft` is
//! derived from the title by the server, and `--draft` and `gea pr ready` are implemented by
//! editing the title. That is surprising enough to be worth stating once, here, rather than in five
//! places.

use gitea_client::Api;
use gitea_core::config::HostKey;
use gitea_core::context::git::{GitCtx, LocalBranch};
use gitea_core::context::remote_url::RemoteTarget;
use gitea_core::error::render::{self, Command};
use gitea_core::error::{NotFound, Resource};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::IssueIndex;
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::PullRequest;

use crate::args::{PrRef, PrSelector, PrState, StateFilter};
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::resolve::{self, PrForBranch};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::color::{paint, style_by_name};
use crate::output::table::Cell;
use crate::output::table::{defang_block, defang_line, defang_prose_line};
use crate::runtime::Runtime;

/// Gitea's default work-in-progress title prefixes.
///
/// Matched case-insensitively, and the instance may be configured with others; a title we do not
/// recognise simply is not treated as a draft, which is the safe direction — the server's own
/// `draft` flag is what the *display* uses, and this list only drives the two commands that have to
/// *write* a prefix.
pub const WIP_PREFIXES: &[&str] = &["WIP:", "[WIP]"];

/// How many pull requests to scan when matching a branch name.
///
/// A branch lookup that walked the whole collection would make `gea pr view` on a repository with
/// 4 000 pull requests take a minute, and Gitea's list route has no `head` filter to do it for us.
const BRANCH_SCAN: usize = 100;

/// A pull request, and the repository it belongs to.
///
/// The slug is carried alongside because a URL selector can name a *different* repository from the
/// resolved context, and every follow-up call needs the one the pull request actually lives in.
pub struct Found {
    pub slug: RepoSlug,
    pub pr: PullRequest,
}

impl Found {
    pub fn index(&self) -> i64 {
        self.pr.number.get()
    }

    /// `gea <words> --host <saved name> -R owner/name`: a command a hint or a refusal names next
    /// for this pull request, through the shared builder, so it reaches the pull request's
    /// repository on `host` (the instance the command runs against) from wherever it is pasted;
    /// one named by URL can live anywhere. `words` are pasted as given; a value the user or the
    /// server named goes in through [`Command::flag_value`] or [`Command::operand`], which quote it.
    pub fn command(&self, host: &HostKey, words: &str) -> Command {
        render::command_with(words, &[], Some(&host.to_string()), Some(&self.slug))
    }
}

/// Resolve the selector. See the module docs for the four shapes.
///
/// The pull request's base repository also tells the runtime the instance's `ROOT_URL` root, so
/// that the git fetches that commonly follow (`pr checkout`, `pr merge -d`) reach it under
/// `--insecure-skip-tls-verify`; see [`Runtime::learn_instance_root`].
pub async fn find(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    selector: Option<&PrSelector>,
) -> Result<Found> {
    Ok(learned(rt, locate(rt, globals, api, selector).await?))
}

/// Pull request `index` of `slug`, read as [`find`] reads one: for a repository the command
/// already knows, which no selector or context has to name.
pub async fn find_in(rt: &Runtime, api: &Api, slug: RepoSlug, index: IssueIndex) -> Result<Found> {
    let pr = api.repo().get_pull_request(&slug.owner, &slug.name, index.get()).await?;
    Ok(learned(rt, Found { slug, pr }))
}

/// `found`, once its base repository has told the runtime the instance's `ROOT_URL` root.
fn learned(rt: &Runtime, found: Found) -> Found {
    if let Some(base) = found.pr.base.as_ref().and_then(|b| b.repo.as_ref()) {
        rt.learn_instance_root(base);
    }
    found
}

async fn locate(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    selector: Option<&PrSelector>,
) -> Result<Found> {
    let Some(selector) = selector else {
        let repo = rt.repo(globals)?;
        // The branch checked out here names a pull request only in a checkout of the
        // repository: under `-R x/y` it is a branch of another one.
        let branch = support::resolve::current_branch_of(
            rt,
            repo,
            "a pull request's number, URL or branch name",
        )
        .await?;
        let slug = repo.slug.clone();
        return for_branch(rt, api, slug, &branch, Named::Current).await;
    };
    let (slug, index) = match selector.named() {
        PrRef::Url(url) => {
            // One client speaks to one host: a URL on another instance is refused, as a
            // repository argument naming one is, rather than read on this one.
            let url = url.clone().on(rt.host())?;
            resolve::repo_for_url(rt, globals, selector.as_str(), &url.slug)?;
            (url.slug, url.page)
        }
        PrRef::Number(index) => (rt.repo(globals)?.slug.clone(), *index),
        PrRef::Branch(branch) => {
            let slug = rt.repo(globals)?.slug.clone();
            return for_branch(rt, api, slug, branch, Named::Typed).await;
        }
    };
    let pr = api.repo().get_pull_request(&slug.owner, &slug.name, index.get()).await?;
    Ok(Found { slug, pr })
}

/// How the branch [`for_branch`] looks up was named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Named {
    /// The branch checked out: it is the local branch, so what `pr checkout` recorded on it
    /// speaks first.
    Current,
    /// Typed on the command line: a name on the server first, since `fix` typed means the
    /// pull request whose head is `fix`, not whatever a local branch of that name was once
    /// checked out for.
    Typed,
}

/// `branch`'s pull request in `slug`.
///
/// The current branch ([`Named::Current`]) goes by [`the_branchs`]'s rule, the record first: a
/// pull request `pr checkout` recorded on it that is open needs no scan (`pr/7`, a fork's
/// checkout, is found only so); otherwise the one the branch's name finds, open, wins; with
/// both closed, the record does.
///
/// A typed branch ([`Named::Typed`]) is the server's first: the pull request whose head is
/// that branch, while it is open. The record answers only when it is open (an open recorded
/// pull request wins over a closed head), or when the server has none (`pr/7` again, which only
/// the record knows). With both closed, the server's closed head stays the answer, so a typed
/// and a current branch can then differ: that is the two rules, as meant.
async fn for_branch(
    rt: &Runtime,
    api: &Api,
    slug: RepoSlug,
    branch: &str,
    named: Named,
) -> Result<Found> {
    if named == Named::Typed {
        let scan = scan_branch(api, Clone::of(rt), &slug, branch).await?;
        let open = |pr: &PullRequest| PrState::from(pr).is_open();
        if let Some(pr) = scan.pr.as_ref().filter(|pr| open(pr)) {
            return Ok(Found { slug, pr: pr.clone() });
        }
        // Only a scan that saw every pull request lets the record answer: a capped one keeps
        // what it found (or its hint, pass the number), rather than acting on a record a pull
        // request past the cap might contradict.
        if scan.capped {
            return match scan.pr {
                Some(pr) => Ok(Found { slug, pr }),
                None => Err(no_pull_request_for(&slug, branch, scan.capped)),
            };
        }
        // A record that could not be read leaves the answer the scan's: its error is a note
        // beside it, not in place of it.
        let recorded = match recorded_on(rt.git(), api, &slug, branch).await {
            Ok(recorded) => recorded.map(|f| f.pr),
            // Ctrl-C, and a refused login or token (which every read after it would meet too),
            // are the answer.
            Err(e)
                if e.exit_code() == 4
                    || matches!(e.kind(), ErrorKind::Cancelled | ErrorKind::Forbidden { .. }) =>
            {
                return Err(e);
            }
            Err(e) => {
                // Shown as typed, but masked when it surely holds a password.
                let named = gitea_core::types::shown(branch, gitea_core::types::echoed);
                let note = defang_line(&format!(
                    "the pull request `pr checkout` recorded on {named} could not be read ({e})"
                ));
                let Some(pr) = scan.pr else {
                    let not_found = no_pull_request_for(&slug, branch, scan.capped);
                    let hint = not_found.ctx.hint.clone().unwrap_or_default();
                    return Err(not_found.with_hint(format!("{hint}; {note}")));
                };
                support::warn(&note);
                return Ok(Found { slug, pr });
            }
        };
        // The server's head, if any, is closed here: the record wins only when open, or when
        // the server has none ([`the_branchs`], the server's head in the record's place).
        return match the_branchs(scan.pr, recorded) {
            Some(pr) => Ok(Found { slug, pr }),
            None => Err(no_pull_request_for(&slug, branch, scan.capped)),
        };
    }
    let recorded = recorded_on(rt.git(), api, &slug, branch).await?.map(|f| f.pr);
    if let Some(pr) = recorded.as_ref().filter(|pr| PrState::from(*pr).is_open()) {
        return Ok(Found { slug, pr: pr.clone() });
    }
    // A scan that failed (the network, a 401, a 5xx) is the answer, not a reason to act on a
    // closed pull request; so is one that stopped at its cap, since a pull request past it may
    // have the branch. Only a complete scan that found none falls back to the record.
    let scan = scan_branch(api, Clone::of(rt), &slug, branch).await?;
    let pr = match (scan.pr, recorded) {
        (Some(named), recorded) => the_branchs(recorded, Some(named)).unwrap_or_default(),
        (None, Some(recorded)) if !scan.capped => recorded,
        (None, _) => return Err(no_pull_request_for(&slug, branch, scan.capped)),
    };
    Ok(Found { slug, pr })
}

/// Which pull request a local branch is: the one `pr checkout` `recorded` on it while that is
/// open; else the one found by its name or commit (`matched`) while that is open; else the
/// recorded one, else the matched one. The one rule for "this branch's pull request", which
/// `pr view` and the rest (with no argument) and `pr list --local` both follow, so they never
/// disagree: an open pull request always wins over a closed record.
pub fn the_branchs<P: std::borrow::Borrow<PullRequest>>(
    recorded: Option<P>,
    matched: Option<P>,
) -> Option<P> {
    let open = |p: &P| PrState::from(p.borrow()).is_open();
    match (recorded, matched) {
        (Some(r), _) if open(&r) => Some(r),
        (r, Some(m)) if open(&m) || r.is_none() => Some(m),
        (r, _) => r,
    }
}

/// The pull request `pr checkout` recorded on `branch` (`branch.<name>.gea-pr`), read under
/// [`super::cleanup::record_names`]'s rule: in `slug`, and never on the pull request's base or
/// default branch. The record is what finds `pr/<N>`, a fork's or a protected head's checkout,
/// whose name no pull request has as its head. `None` when there is no such record, or its pull
/// request is gone, so the scan by name runs as before.
async fn recorded_on(
    git: &dyn gitea_core::context::git::GitCtx,
    api: &Api,
    slug: &RepoSlug,
    branch: &str,
) -> Result<Option<Found>> {
    let recorded = super::cleanup::recorded_checkouts(git);
    let Some((_, repo, number)) =
        recorded.iter().find(|(name, repo, _)| name == branch && repo.same_repo(slug))
    else {
        return Ok(None);
    };
    let pr = match api.repo().get_pull_request(&slug.owner, &slug.name, *number).await {
        Ok(pr) => pr,
        Err(e) if e.is_not_found() || e.answered_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    let names = super::cleanup::record_names((branch, repo, *number), slug, &pr);
    Ok(names.then(|| Found { slug: slug.clone(), pr }))
}

/// [`by_branch`] for a caller that has an answer without one: `None` when no pull request has
/// `branch` as its head; any other failure is returned.
pub(crate) async fn branch_pr(
    api: &Api,
    clone: Clone<'_>,
    slug: &RepoSlug,
    branch: &str,
) -> Result<Option<PullRequest>> {
    match by_branch(api, clone, slug, branch).await {
        Ok(pr) => Ok(Some(pr)),
        Err(e) if e.not_found() == Some(NotFound::Object) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The pull request whose head is the branch `branch`, open or closed, under
/// [`heads_branch`]'s rule: see [`resolve::pr_for_branch`].
async fn by_branch(
    api: &Api,
    clone: Clone<'_>,
    slug: &RepoSlug,
    branch: &str,
) -> Result<PullRequest> {
    let scan = scan_branch(api, clone, slug, branch).await?;
    scan.pr.ok_or_else(|| no_pull_request_for(slug, branch, scan.capped))
}

/// The scan [`by_branch`] reads: the pull request found, if any, and whether the scan stopped at
/// its cap rather than at the end.
async fn scan_branch(
    api: &Api,
    clone: Clone<'_>,
    slug: &RepoSlug,
    branch: &str,
) -> Result<resolve::BranchScan> {
    let how = PrForBranch { states: StateFilter::All, base_repo_only: false, scan: BRANCH_SCAN };
    let local =
        clone.git.local_branches().ok().and_then(|all| all.into_iter().find(|b| b.name == branch));
    let keep = |pr: &PullRequest| heads_branch(clone, slug, branch, local.as_ref(), pr);
    resolve::scan_for_branch_where(api, slug, branch, how, keep).await
}

/// The clone a branch is read in: its branches' tips and upstreams, and the host its remotes'
/// URLs are read against.
#[derive(Clone, Copy)]
pub struct Clone<'a> {
    pub git: &'a dyn GitCtx,
    pub host: RemoteTarget<'a>,
}

impl<'a> Clone<'a> {
    pub fn of(rt: &'a Runtime) -> Self {
        Self { git: rt.git(), host: rt.remote_target() }
    }
}

/// Whether `pr`, whose head is named `branch`, is that branch's: the one rule every verb's
/// "this branch's pull request" follows, besides the record `pr checkout` leaves
/// ([`recorded_on`]).
///
/// A head in this repository is the branch of its name. A fork's is never the branch by its name
/// alone (`alice/r`'s `main` is not your `main`): only when it is typed as `owner:branch`, when
/// the local branch (`local`) tracks that fork's branch, or when the local branch is at the head
/// commit — and never by commit for the base or default branch, nor for one the base already has
/// that commit for ([`super::cleanup::commit_match_is_the_heads`]).
pub fn heads_branch(
    clone: Clone<'_>,
    slug: &RepoSlug,
    branch: &str,
    local: Option<&LocalBranch>,
    pr: &PullRequest,
) -> bool {
    let Some(head) = pr.head.as_ref() else { return false };
    if head_is_base(slug, pr) {
        return head.r#ref == branch;
    }
    if branch.contains(':') && head.label == branch {
        return true;
    }
    let Some(local) = local.filter(|l| l.name == branch) else { return false };
    let at_the_head = !head.sha.is_empty()
        && local.tip == head.sha
        && !super::cleanup::protected(local, pr)
        && super::cleanup::commit_match_is_the_heads(clone.git, local, pr);
    at_the_head || tracks_the_head(clone, local, pr)
}

/// Whether `local` tracks `pr`'s head branch in the head's own repository: its upstream is the
/// head's name, on a remote whose URL names that repository.
fn tracks_the_head(clone: Clone<'_>, local: &LocalBranch, pr: &PullRequest) -> bool {
    use gitea_core::context::remote_url::{self, Resolution};
    let Some(head) = pr.head.as_ref() else { return false };
    let Some(repo) = head.repo.as_ref().filter(|_| !is_agit(pr)) else { return false };
    let (Some(remote), Some(upstream)) = (&local.remote, &local.upstream) else { return false };
    if head.r#ref.is_empty() || *upstream != head.r#ref {
        return false;
    }
    let keys = [clone.host];
    let names_it = |url: &str| {
        matches!(remote_url::resolve(url, &keys),
            Resolution::Matched { slug, .. } if slug.is_full_name(&repo.full_name))
    };
    clone
        .git
        .remotes()
        .is_ok_and(|all| all.iter().any(|r| r.name == *remote && r.urls().any(names_it)))
}

/// The id is the branch alone, a name the headline can show as one; what it is the head of is
/// the hint. The hint claims only what was checked: when the scan stopped at [`BRANCH_SCAN`]
/// pull requests, an older one may still have the branch as its head.
fn no_pull_request_for(slug: &RepoSlug, branch: &str, capped: bool) -> Error {
    // Shown as typed, but masked when it surely holds a password.
    let branch = gitea_core::types::shown(branch, gitea_core::types::echoed);
    let hint = if capped {
        format!(
            "none of the {BRANCH_SCAN} most recent pull requests in {slug} has {branch} as its \
             head branch; for an older one, pass its number or URL"
        )
    } else {
        format!("no pull request in {slug}, open or closed, has {branch} as its head branch")
    };
    Error::new(ErrorKind::ResourceNotFound {
        kind: Resource::PullRequest,
        id: branch,
        slug: Some(slug.clone()),
        org: None,
        // Discovered locally: the listing succeeded and nothing in it matched.
        server_message: None,
    })
    .with_hint(hint)
}

/// `git remote add upstream <the base repository's clone URL>`, quoted to paste: the way out
/// when no remote in the checkout names the pull request's repository. `URL` stands for a URL
/// the server did not send.
pub fn add_remote(pr: &PullRequest) -> String {
    let url = pr
        .base
        .as_ref()
        .and_then(|b| b.repo.as_ref())
        .map(|r| r.clone_url.as_str())
        .filter(|u| !u.is_empty())
        .unwrap_or("URL");
    support::git_hint(&["remote", "add", "upstream", url])
}

// Whose a pull request's sides are: shared with the branch scan in `support::resolve`.
pub use crate::cmd::support::resolve::{head_from, head_is_base, is_agit, same_repo};

// -------------------------------------------------------------------------------------- vocabulary

/// Whether a title carries a work-in-progress prefix.
pub fn is_wip(title: &str) -> bool {
    let lower = title.trim_start().to_ascii_lowercase();
    WIP_PREFIXES.iter().any(|p| lower.starts_with(&p.to_ascii_lowercase()))
}

/// The title with any work-in-progress prefix removed — `gea pr ready`.
pub fn strip_wip(title: &str) -> String {
    let trimmed = title.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in WIP_PREFIXES {
        if lower.starts_with(&prefix.to_ascii_lowercase()) {
            return trimmed[prefix.len()..].trim_start().to_owned();
        }
    }
    trimmed.to_owned()
}

/// The title with a work-in-progress prefix added — `--draft`, and `gea pr ready --undo`.
pub fn add_wip(title: &str) -> String {
    if is_wip(title) { title.trim_start().to_owned() } else { format!("WIP: {}", title.trim()) }
}

/// The `NUMBER  TITLE  BRANCH  STATE  UPDATED` row shared by `pr list` and `pr status`. The
/// title and the branch are the author's text, defanged; the state is styled on purpose.
pub fn row(pr: &PullRequest, term: &Term) -> Vec<Cell> {
    vec![
        Cell::name(format!("#{}", pr.number)),
        Cell::prose(pr.title.clone()),
        Cell::name(pr.head.as_ref().map(|h| h.label.clone()).unwrap_or_default()),
        support::render::state_cell(term, PrState::from(pr)),
        Cell::name(support::render::ago(pr.updated_at.as_ref(), Blank::Empty)),
    ]
}

/// Who is asked to review: the users, then the teams as `ORG/TEAM`. A team's organization is
/// the base repository's owner when the server leaves it out, as only that owner's teams can be
/// asked.
pub fn requested_reviewers(pr: &PullRequest) -> Vec<String> {
    let owner = pr.base.as_ref().and_then(|b| b.repo.as_ref()).and_then(|r| r.owner.as_ref());
    let users = pr.requested_reviewers.iter().map(|u| u.login.clone());
    let owner = owner.map(|o| o.login.as_str());
    let teams = pr.requested_reviewers_teams.iter().map(|t| team_path(t, owner));
    users.chain(teams).collect()
}

/// A team as `ORG/TEAM`: its organization's name, else the organization's username, else
/// `owner`, the base repository's owner, whose team one asked to review is. The one spelling
/// `pr view` and `pr review list` share. Not defanged: the caller does that.
pub fn team_path(team: &gitea_model::Team, owner: Option<&str>) -> String {
    let org = team
        .organization
        .as_ref()
        .and_then(|o| [o.name.as_str(), o.username.as_str()].into_iter().find(|n| !n.is_empty()))
        .or(owner.filter(|o| !o.is_empty()))
        .unwrap_or_default();
    // raw on purpose: the caller defangs the team path
    if org.is_empty() { team.name.clone() } else { format!("{org}/{}", team.name) }
}

/// The detail view, shared by `pr view` and the tail of `pr create`.
///
/// Everything the server sent (the title, names, branches, the body, the URL) is defanged, so an
/// escape sequence in a title cannot reprogram the terminal it is shown on.
pub fn detail(pr: &PullRequest, term: &Term, body: bool) -> String {
    let bold = style_by_name("bold").unwrap_or_default();
    let dim = style_by_name("gray").unwrap_or_default();
    let mut out = String::new();

    out.push_str(&paint(term, bold, &defang_prose_line(&pr.title)));
    out.push_str(&paint(term, dim, &format!(" #{}", pr.number)));
    out.push('\n');

    let author = pr.user.as_ref().map(|u| u.login.clone()).unwrap_or_default();
    let base = pr.base.as_ref().map(|b| b.r#ref.clone()).unwrap_or_default();
    let head = pr.head.as_ref().map(|h| h.label.clone()).unwrap_or_default();
    out.push_str(&paint(
        term,
        dim,
        &format!(
            "{} • {} wants to merge into {} from {} • +{} -{}\n",
            PrState::from(pr),
            // name on purpose: `author` is the author's login here
            defang_line(&author),
            defang_line(&base),
            defang_line(&head),
            pr.additions,
            pr.deletions
        ),
    ));

    let mut facts: Vec<(&str, String)> = Vec::new();
    if !pr.labels.is_empty() {
        facts.push((
            "labels",
            pr.labels.iter().map(|l| l.name.clone()).collect::<Vec<_>>().join(", "),
        ));
    }
    if !pr.assignees.is_empty() {
        facts.push((
            "assignees",
            pr.assignees.iter().map(|u| u.login.clone()).collect::<Vec<_>>().join(", "),
        ));
    }
    let reviewers = requested_reviewers(pr);
    if !reviewers.is_empty() {
        facts.push(("reviewers", reviewers.join(", ")));
    }
    if let Some(m) = &pr.milestone {
        facts.push(("milestone", m.title.clone()));
    }
    // An AGit pull request has no branch in the repository and no fork. Worth saying, because it
    // changes what `pr checkout` and `pr merge -d` can do.
    if is_agit(pr) {
        facts.push(("flow", "AGit (no head branch in the repository)".to_owned()));
    }
    if !facts.is_empty() {
        let mut table = crate::output::table::Table::new(term);
        for (k, v) in facts {
            // A milestone's title is prose; the rest are names.
            let v = if k == "milestone" { Cell::prose(v) } else { Cell::name(v) };
            table.row([Cell::name(k), v]);
        }
        out.push('\n');
        out.push_str(&table.render_to_string());
    }

    if body {
        out.push('\n');
        if pr.body.trim().is_empty() {
            out.push_str(&paint(term, dim, "No description provided.\n"));
        } else {
            for line in defang_block(&pr.body).lines() {
                out.push_str(&format!("  {line}\n"));
            }
        }
    }

    out.push_str(&paint(
        term,
        dim,
        &format!("\nView this pull request on the web: {}\n", defang_line(&pr.html_url)),
    ));
    out
}

#[cfg(test)]
mod tests {

    /// Bug this prevents: a branch whose name holds an address shown with its password in the
    /// not-found that answers it.
    #[test]
    fn a_missing_branchs_pull_request_is_named_masked() {
        let slug = gitea_core::types::RepoSlug::new("o", "r");
        for capped in [false, true] {
            let e = super::no_pull_request_for(&slug, "ada:s3cret@forge.test/o/r", capped);
            let shown =
                gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
            assert!(!shown.contains("s3cret"), "{shown}");
            // A name that cannot be told from a branch is shown as typed.
            let e =
                super::no_pull_request_for(&slug, "(https://ada:s3cret@forge.test/o/r)", capped);
            let shown =
                gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
            assert!(!shown.contains("s3cret"), "{shown}");
            let e = super::no_pull_request_for(&slug, "alice:deps@v2/bump", capped);
            let shown =
                gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
            assert!(shown.contains("alice:deps@v2/bump"), "{shown}");
        }
    }
    use gitea_core::error::NotFound;

    /// A fork's pull request checked out as `pr/7`, its head `patch-1` in `alice/r`.
    fn on_a_fork_checkout() -> gitea_core::context::git::FakeGit {
        gitea_core::context::git::FakeGit::repo()
            .with_branch("pr/7")
            .with_remote("origin", "https://forge.test/o/r.git")
            .with_config("branch.pr/7.gea-pr", "o/r#7")
    }

    /// Bug this prevents: on `pr/7`, the branch `pr checkout` made for a fork's pull request,
    /// `pr view` with no argument scanning for a pull request whose head is `pr/7`, which none
    /// is, and saying there is none. The pull request recorded on the branch is the current
    /// branch's, before any scan by name.
    #[test]
    fn the_current_branchs_recorded_pull_request_is_found_first() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        ));
        let (result, out) = testing::run_captured(
            &["pr", "view", "--json", "number"],
            fake.clone(),
            on_a_fork_checkout,
        );
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":7}"#);
        assert!(testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls").is_empty(), "no scan");
    }

    /// Bug this prevents: `pr view pr/7`, the branch typed, scanning for a pull request whose
    /// head is `pr/7`, which none is, and saying there is none, though the branch with no
    /// argument finds #7 by its record. When the scan finds none, the record answers.
    #[test]
    fn a_typed_branchs_recorded_pull_request_is_found_too() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":7,"title":"t","state":"open","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, pr),
        );
        // No pull request has `pr/7` as its head: only the record knows it.
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", |c| {
            testing::paged(c, "[]")
        }));
        let on_main = || on_a_fork_checkout().with_branch("main");
        let (result, out) = testing::run_captured(
            &["pr", "view", "pr/7", "--json", "number"],
            fake.clone(),
            on_main,
        );
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":7}"#);
    }

    /// Bug this prevents: `pr checkout 7 -b fix`, then #12 opened from the server's branch
    /// `fix`: `pr merge fix` (any verb given `fix`) acting on #7, which the local branch `fix`
    /// was checked out for, rather than #12, whose head `fix` is. A typed branch is the server's
    /// first; the record answers only when no pull request has it.
    #[test]
    fn a_typed_branch_is_the_servers_head_before_a_record() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let seven = r#"{"number":7,"title":"t","state":"open","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let twelve = r#"{"number":12,"title":"fix","state":"open","head":{"ref":"fix","sha":"def","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, seven),
        );
        let list = format!("[{twelve},{seven}]");
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
            testing::paged(c, &list)
        }));
        let git = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.fix.gea-pr", "o/r#7")
        };
        let (result, out) =
            testing::run_captured(&["pr", "view", "fix", "--json", "number"], fake, git);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":12}"#);
    }

    /// Bug this prevents: `pr view fix`, the branch typed, showing #3, a closed pull request
    /// whose head was `fix`, though `pr checkout` recorded #7, open, on the local `fix`, which
    /// `pr view` with no argument on it finds. A closed head on the server is second to an open
    /// record, as on the current branch.
    #[test]
    fn a_typed_branchs_open_record_wins_over_a_closed_head() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let seven = r#"{"number":7,"title":"t","state":"open","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let three = r#"{"number":3,"title":"old","state":"closed","head":{"ref":"fix","sha":"def","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, seven),
        );
        let list = format!("[{three}]");
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
            testing::paged(c, &list)
        }));
        let git = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.fix.gea-pr", "o/r#7")
        };
        let (result, out) =
            testing::run_captured(&["pr", "view", "fix", "--json", "number"], fake, git);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":7}"#);
    }

    /// Bug this prevents: `pr view fix`, which no pull request has as its head, answered with the
    /// error of reading the pull request recorded on `fix` (a server error), in place of saying
    /// none has it. The not-found stays, with the error beside it.
    #[test]
    fn a_typed_branchs_unreadable_record_is_a_note_beside_the_not_found() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(500, r#"{"message":"boom"}"#),
        );
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", |c| {
            testing::paged(c, "[]")
        }));
        let git = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.fix.gea-pr", "o/r#7")
        };
        let (result, _) =
            testing::run_captured(&["pr", "view", "fix", "--json", "number"], fake, git);
        let e = result.unwrap_err();
        assert_eq!(e.not_found(), Some(NotFound::Object), "{e:?}");
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("has fix as its head branch"), "{hint}");
        assert!(hint.contains("recorded on fix could not be read"), "{hint}");
    }

    /// Bug this prevents: a refused token reading the record of a typed branch said as a note
    /// beside "no pull request has fix", as if the branch had none; and a capped scan that found
    /// a closed pull request letting the record answer, though one past the cap may have it.
    #[test]
    fn a_typed_branchs_record_answers_only_a_complete_scan_and_never_hides_a_refusal() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let git = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.fix.gea-pr", "o/r#7")
        };
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(401, r#"{"message":"token is required"}"#),
        );
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", |c| {
            testing::paged(c, "[]")
        }));
        let (result, _) =
            testing::run_captured(&["pr", "view", "fix", "--json", "number"], fake, git);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 4, "{e:?}");

        let seven = r#"{"number":7,"title":"t","state":"open","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let mut list: Vec<String> = (100..199)
            .map(|n| {
                format!(
                    r#"{{"number":{n},"title":"t","state":"open","head":{{"ref":"other-{n}","sha":"s{n}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main","repo":{{"full_name":"o/r"}}}}}}"#
                )
            })
            .collect();
        list.insert(0, r#"{"number":3,"title":"old","state":"closed","head":{"ref":"fix","sha":"def","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#.to_owned());
        let list = format!("[{}]", list.join(","));
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, seven),
        );
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
            testing::paged(c, &list)
        }));
        let (result, out) =
            testing::run_captured(&["pr", "view", "fix", "--json", "number"], fake.clone(), git);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":3}"#);
        assert!(testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls/7").is_empty(), "no record");
    }

    /// With the record (#7) and the server's head (#3) both closed, the two rules part, as
    /// meant ([`for_branch`]): `pr view fix`, typed, is the server's head; `pr view` on `fix`,
    /// the current branch, is the record.
    #[test]
    fn with_both_closed_a_typed_branch_is_the_servers_and_the_current_one_the_records() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let seven = r#"{"number":7,"title":"t","state":"closed","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let three = r#"{"number":3,"title":"old","state":"closed","head":{"ref":"fix","sha":"def","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = || {
            let fake = testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls/7",
                Canned::json(200, seven),
            );
            let list = format!("[{three}]");
            Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
                testing::paged(c, &list)
            }))
        };
        fn on(branch: &str) -> gitea_core::context::git::FakeGit {
            gitea_core::context::git::FakeGit::repo()
                .with_branch(branch)
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.fix.gea-pr", "o/r#7")
        }
        let (typed, out_typed) =
            testing::run_captured(&["pr", "view", "fix", "--json", "number"], fake(), || {
                on("main")
            });
        let (current, out_current) =
            testing::run_captured(&["pr", "view", "--json", "number"], fake(), || on("fix"));
        typed.unwrap();
        current.unwrap();
        assert_eq!(out_current.trim(), r#"{"number":7}"#);
        assert_eq!(out_typed.trim(), r#"{"number":3}"#);
    }

    /// Bug this prevents: a typed branch that may hold a password (`alice:pw@gitea/o/r`), masked in
    /// the not-found message, quoted whole in the note beside it about the record that could not
    /// be read.
    #[test]
    fn a_typed_branchs_unreadable_record_note_masks_a_password() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(500, r#"{"message":"boom"}"#),
        );
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", |c| {
            testing::paged(c, "[]")
        }));
        let git = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.alice:hunter2@gitea/o/r.gea-pr", "o/r#7")
        };
        let argv = ["pr", "view", "alice:hunter2@gitea/o/r", "--json", "number"];
        let (result, _) = testing::run_captured(&argv, fake, git);
        let e = result.unwrap_err();
        let said = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(said.contains("could not be read"), "the note is there: {said}");
        assert!(!said.contains("hunter2"), "{said}");
    }

    /// Bug this prevents: a typed branch the capped scan did not find answered by the record,
    /// though a pull request past the cap may have it as its head. Only a complete scan lets the
    /// record answer; a capped one keeps its hint to pass the number.
    #[test]
    fn a_capped_scan_does_not_fall_back_to_the_record() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let seven = r#"{"number":7,"title":"t","state":"open","head":{"ref":"patch-1","sha":"abc","repo":{"full_name":"alice/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let others: Vec<String> = (100..200)
            .map(|n| {
                format!(
                    r#"{{"number":{n},"title":"t","state":"open","head":{{"ref":"other-{n}","sha":"s{n}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main","repo":{{"full_name":"o/r"}}}}}}"#
                )
            })
            .collect();
        let list = format!("[{}]", others.join(","));
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, seven),
        );
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
            testing::paged(c, &list)
        }));
        let git = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.fix.gea-pr", "o/r#7")
        };
        let (result, _) =
            testing::run_captured(&["pr", "view", "fix", "--json", "number"], fake.clone(), git);
        let e = result.unwrap_err();
        assert_eq!(e.not_found(), Some(NotFound::Object), "{e:?}");
        let said = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(said.contains("100 most recent pull requests"), "{said}");
        assert!(testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls/7").is_empty(), "no record");
    }

    /// Bug this prevents: on `fix`, whose recorded #7 is closed, a capped scan that missed the
    /// branch falling back to #7, though a pull request past the cap may have it as its head.
    /// With no argument too, only a complete scan lets the record answer.
    #[test]
    fn a_capped_scan_does_not_fall_back_to_a_closed_record_for_the_current_branch() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let seven = r#"{"number":7,"title":"t","state":"closed","head":{"ref":"fix","sha":"abc","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let others: Vec<String> = (100..200)
            .map(|n| {
                format!(
                    r#"{{"number":{n},"title":"t","state":"open","head":{{"ref":"other-{n}","sha":"s{n}","repo":{{"full_name":"o/r"}}}},"base":{{"ref":"main","repo":{{"full_name":"o/r"}}}}}}"#
                )
            })
            .collect();
        let list = format!("[{}]", others.join(","));
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, seven),
        );
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
            testing::paged(c, &list)
        }));
        let git = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("fix")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.fix.gea-pr", "o/r#7")
        };
        let (result, _) = testing::run_captured(&["pr", "view", "--json", "number"], fake, git);
        let e = result.unwrap_err();
        assert_eq!(e.not_found(), Some(NotFound::Object), "{e:?}");
        let said = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(said.contains("100 most recent pull requests"), "{said}");
    }

    /// Bug this prevents: `feature`, recorded by `pr checkout` for #7, now closed, while #12 was
    /// opened from the same branch: `pr view` showed #7. A recorded pull request counts only
    /// while it is open, or when no open one has the branch, as `pr list --local` reads it.
    #[test]
    fn an_open_pull_request_wins_over_a_closed_recorded_one() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let closed = r#"{"number":7,"title":"old","state":"closed","head":{"ref":"feature","sha":"a","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let open = r#"{"number":12,"title":"new","state":"open","head":{"ref":"feature","sha":"b","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, closed),
        );
        let list = format!("[{open},{closed}]");
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls", move |c| {
            testing::paged(c, &list)
        }));
        let git = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.feature.gea-pr", "o/r#7")
        };
        let (result, out) = testing::run_captured(&["pr", "view", "--json", "number"], fake, git);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":12}"#);
    }

    /// A fork's pull request from `alice/r`'s `{head}`, at `{sha}`, into `o/r`'s `main`.
    fn forks_pr(head: &str, sha: &str) -> String {
        format!(
            r#"{{"number":3,"title":"t","state":"open","head":{{"ref":"{head}","label":"alice:{head}","sha":"{sha}","repo":{{"full_name":"alice/r"}}}},"base":{{"ref":"main","repo":{{"full_name":"o/r","default_branch":"main"}}}}}}"#
        )
    }

    /// `pr view --json number` with no argument, `git`'s current branch picking it, against a
    /// server whose pull requests are `listed`.
    fn viewed(
        listed: String,
        git: fn() -> gitea_core::context::git::FakeGit,
    ) -> (gitea_core::Result<()>, String) {
        use std::sync::Arc;

        use crate::cmd::support::testing;

        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", move |c| {
                testing::paged(c, &listed)
            });
        testing::run_captured(&["pr", "view", "--json", "number"], Arc::new(fake), git)
    }

    /// Bug this prevents: on the local `main`, `pr view` (and every verb with no argument)
    /// showing `alice/r:main`'s pull request, a fork's head that merely shares the name. A
    /// fork's head is the branch's only when the branch tracks it or is at its commit.
    #[test]
    fn a_forks_head_of_the_same_name_is_not_the_current_branchs() {
        let git = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("main")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_tracking_branch(
                    "main",
                    "1111111111111111111111111111111111111111",
                    "origin",
                    "main",
                )
        };
        let (result, out) = viewed(format!("[{}]", forks_pr("main", "9999")), git);
        let e = result.expect_err("no pull request is main's");
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(out.is_empty(), "{out}");
    }

    /// A fork's head is the branch's when the branch tracks that fork's branch, or is at the
    /// head commit: what `git checkout -b patch-1 alice/patch-1` makes.
    #[test]
    fn a_forks_head_the_branch_tracks_or_is_at_is_the_current_branchs() {
        let tracking = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("patch-1")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_remote("alice", "https://forge.test/alice/r.git")
                .with_tracking_branch(
                    "patch-1",
                    "1111111111111111111111111111111111111111",
                    "alice",
                    "patch-1",
                )
        };
        let (result, out) = viewed(format!("[{}]", forks_pr("patch-1", "9999")), tracking);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":3}"#);

        let at_the_head = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("patch-1")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_local_branch("patch-1", "9999999999999999999999999999999999999999", None)
        };
        let sha = "9999999999999999999999999999999999999999";
        let (result, out) = viewed(format!("[{}]", forks_pr("patch-1", sha)), at_the_head);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":3}"#);

        // Tracking a branch of that name in another repository is not tracking the fork's.
        let elsewhere = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("patch-1")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_tracking_branch(
                    "patch-1",
                    "1111111111111111111111111111111111111111",
                    "origin",
                    "patch-1",
                )
        };
        let (result, _) = viewed(format!("[{}]", forks_pr("patch-1", "9999")), elsewhere);
        assert_eq!(result.expect_err("origin is not alice's").exit_code(), 5);
    }

    /// A fork's head typed as `owner:branch` names it outright, with no local branch at all.
    #[test]
    fn a_forks_head_typed_with_its_owner_is_found() {
        use std::sync::Arc;

        use crate::cmd::support::testing;

        let listed = format!("[{}]", forks_pr("main", "9999"));
        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", move |c| {
                testing::paged(c, &listed)
            });
        let argv = ["pr", "view", "alice:main", "--json", "number"];
        let (result, out) = testing::run_captured(&argv, Arc::new(fake), testing::checkout);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":3}"#);
    }

    /// Bug this prevents: a branch whose name display masking hides (`deps@v2/bump`, under
    /// the owner `alice`) looked up by its masked text, so its pull request was never found.
    #[test]
    fn a_branch_masked_for_display_is_looked_up_as_typed() {
        use std::sync::Arc;

        use crate::cmd::support::testing;

        let listed = format!("[{}]", forks_pr("deps@v2/bump", "9999"));
        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", move |c| {
                testing::paged(c, &listed)
            });
        let argv = ["pr", "view", "alice:deps@v2/bump", "--json", "number"];
        let (result, out) = testing::run_captured(&argv, Arc::new(fake), testing::checkout);
        result.unwrap();
        assert_eq!(out.trim(), r#"{"number":3}"#);
    }

    /// Bug this prevents: `git remote add upstream <url>` in the hint for a checkout with no
    /// remote for the repository, which a shell reads as a redirect. The repository's clone URL
    /// is filled in; with none known, a bare word stands for it.
    #[test]
    fn the_add_a_remote_hint_names_the_url() {
        let pr: gitea_model::PullRequest = serde_json::from_str(
            r#"{"number":7,"base":{"ref":"main","repo":{"full_name":"o/r","clone_url":"https://forge.test/o/r.git"}}}"#,
        )
        .unwrap();
        assert_eq!(super::add_remote(&pr), "git remote add upstream https://forge.test/o/r.git");
        assert_eq!(
            super::add_remote(&gitea_model::PullRequest::default()),
            "git remote add upstream URL"
        );
    }

    /// Bug this prevents: `pr view` and `pr review list` spelling one team two ways, each
    /// reading a different field of its organization. Both name it by the organization's name,
    /// then its username, then the base repository's owner.
    #[test]
    fn a_team_reviewer_is_spelled_one_way() {
        let team = |org: &str| -> gitea_model::Team {
            serde_json::from_str(&format!(r#"{{"name":"core"{org}}}"#)).unwrap()
        };
        let named = team(r#","organization":{"name":"acme","username":"acme-login"}"#);
        assert_eq!(super::team_path(&named, Some("o")), "acme/core");
        let by_login = team(r#","organization":{"username":"acme"}"#);
        assert_eq!(super::team_path(&by_login, Some("o")), "acme/core");
        assert_eq!(super::team_path(&team(""), Some("o")), "o/core");
        assert_eq!(super::team_path(&team(""), None), "core");
        let pr: gitea_model::PullRequest = serde_json::from_str(
            r#"{"number":1,"requested_reviewers_teams":[{"name":"core","organization":{"username":"acme"}}],"base":{"ref":"main","repo":{"full_name":"o/r","owner":{"login":"o"}}}}"#,
        )
        .unwrap();
        assert_eq!(super::requested_reviewers(&pr), ["acme/core"]);
    }

    /// Bug this prevents: a failed scan (a 502, say) read as "no pull request has this
    /// branch", so `pr view` answered with the closed #7 recorded on the branch. Only a scan
    /// that found nothing falls back to the record; any other failure is the answer.
    #[test]
    fn a_failed_scan_is_not_taken_for_no_pull_request() {
        use std::sync::Arc;

        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let closed = r#"{"number":7,"title":"old","state":"closed","head":{"ref":"feature","sha":"a","repo":{"full_name":"o/r"}},"base":{"ref":"main","repo":{"full_name":"o/r"}}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/7",
            Canned::json(200, closed),
        );
        let fake = Arc::new(testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls",
            Canned::json(502, r#"{"message":"bad gateway"}"#),
        ));
        let git = || {
            gitea_core::context::git::FakeGit::repo()
                .with_branch("feature")
                .with_remote("origin", "https://forge.test/o/r.git")
                .with_config("branch.feature.gea-pr", "o/r#7")
        };
        let (result, out) = testing::run_captured(&["pr", "view", "--json", "number"], fake, git);
        let e = result.expect_err("the scan failed");
        assert_ne!(e.exit_code(), 0);
        assert!(!out.contains("\"number\":7"), "{out}");
    }

    /// Bug this prevents: the headline quoting prose as if it were a name, `there is no pull
    /// request "head branch feat" in o/r`. The id is the branch; what it is the head of is the
    /// hint.
    #[test]
    fn a_branch_with_no_pull_request_is_named_as_the_branch() {
        let e =
            super::no_pull_request_for(&gitea_core::types::RepoSlug::new("o", "r"), "feat", false);
        let gitea_core::ErrorKind::ResourceNotFound { id, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(id, "feat");
        let text = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(!text.contains('"'), "{text}");
        assert!(e.ctx.hint.as_deref().is_some_and(|h| h.contains("has feat as its head branch")));
    }

    /// Bug this prevents: "no pull request, open or closed, has feat as its head branch" when
    /// only the newest 100 were looked at. A scan that reached its cap says what it checked; one
    /// that reached the end of the collection may say there is none.
    #[test]
    fn a_branch_lookup_claims_only_what_it_scanned() {
        use std::sync::Arc;

        use crate::cmd::support::testing;

        let pulls = |n: usize| {
            let items: Vec<String> = (1..=n)
                .map(|i| format!(r#"{{"number":{i},"state":"open","head":{{"ref":"other-{i}","label":"other-{i}"}}}}"#))
                .collect();
            format!("[{}]", items.join(","))
        };
        let hint_for = |listing: String| {
            let fake = testing::on_fn(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls",
                move |call| testing::paged(call, &listing),
            );
            let e = testing::run_argv(&["pr", "view", "feat"], Arc::new(fake), testing::checkout)
                .expect_err("no pull request has feat as its head");
            assert_eq!(e.exit_code(), 5, "{e}");
            e.ctx.hint.clone().unwrap_or_default()
        };

        let capped = hint_for(pulls(super::BRANCH_SCAN));
        assert!(capped.contains("none of the 100 most recent pull requests in o/r"), "{capped}");
        assert!(!capped.contains("open or closed"), "{capped}");

        let all = hint_for(pulls(3));
        assert!(all.contains("no pull request in o/r, open or closed, has feat"), "{all}");
    }

    /// Bug this prevents: a pull request URL on another instance read as the same `owner/name`
    /// and number on this one, showing (or merging) an unrelated pull request. The URL's host is
    /// compared as a host key, so this instance written with its default port is still this one.
    #[test]
    fn a_pull_request_url_on_another_instance_is_refused() {
        use std::sync::Arc;

        use crate::cmd::support::testing;

        // A scheme-relative URL names its instance as surely as one with a scheme.
        for url in ["https://other.test/o/r/pulls/1", "//other.test/o/r/pulls/1"] {
            let fake = Arc::new(testing::transport());
            let e = testing::run_argv(&["pr", "view", url], fake.clone(), testing::checkout)
                .expect_err("another instance");
            assert_eq!(e.exit_code(), 2, "{url}: {e}");
            assert!(e.to_string().contains("add --host other.test"), "{url}: {e}");
            assert_eq!(fake.call_count(), 0, "{url}: {:?}", fake.calls());
        }

        let fake = Arc::new(testing::transport());
        let _ = testing::run_argv(
            &["pr", "view", "https://forge.test:443/o/r/pulls/1"],
            fake.clone(),
            testing::checkout,
        );
        let asked = testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls/1");
        assert_eq!(asked.len(), 1, "this instance's URL is read: {:?}", fake.calls());
    }

    /// Bug this prevents: credentials typed into a URL (`https://user:pass@host/…`) kept in the
    /// selector, the repository argument or a refusal, and so printed back in an error, as text
    /// or as JSON. They are masked where the value is stored.
    #[test]
    fn a_typed_urls_credentials_are_in_no_error() {
        use std::sync::Arc;

        use crate::args::{PrSelector, RepoArg};
        use crate::cmd::run_ref::RunRef;
        use crate::cmd::support::testing;

        // `:pass` and `pass@`, the secret's own edges: a refusal may say "password".
        let quiet = |shown: &str, what: &str| {
            assert!(!shown.contains(":pass") && !shown.contains("pass@"), "{what}: {shown}");
        };
        let check = |e: &gitea_core::Error, what: &str| {
            quiet(&e.to_string(), what);
            quiet(
                &gitea_core::error::render::render(e, gitea_core::error::render::Color::Never),
                what,
            );
            quiet(&crate::exit::error_json(e).to_string(), what);
        };
        // A selector with a userinfo is refused as it is parsed, unquoted.
        for argv in [
            &["pr", "view", "https://user:pass@other.test/o/r/pulls/1"][..],
            &["pr", "view", "//user:pass@other.test/o/r/pulls/1"][..],
            &["ci", "status", "https://user:pass@other.test/o/r/pulls/1"][..],
        ] {
            let words: Vec<std::ffi::OsString> =
                std::iter::once("gea").chain(argv.iter().copied()).map(Into::into).collect();
            let Err(crate::exit::Fail::Run(e)) = crate::cli::Parsed::from_argv(&words) else {
                panic!("{argv:?} was not refused as it was parsed");
            };
            check(&e, &argv.join(" "));
        }
        // A repository URL's credentials are dropped, and its instance checked.
        let argv = &["pr", "view", "1", "-R", "https://user:pass@other.test/o/r"][..];
        let fake = Arc::new(testing::transport());
        let e = testing::run_argv(argv, fake, testing::checkout).expect_err("another instance");
        check(&e, &argv.join(" "));

        let url = "https://user:pass@forge.test/o/r/pulls/1";
        let refused = url.parse::<PrSelector>().expect_err("a URL with a userinfo");
        quiet(&refused.to_string(), url);
        let repo: RepoArg = "https://user:pass@h/o/r".parse().expect("a repository");
        quiet(&repo.to_string(), "repo");
        quiet(&format!("{repo:?}"), "repo");
        for refused in [
            "https://user:pass@h".parse::<RepoArg>().map(|_| ()).expect_err("no path"),
            "https://user:pass@h/o/r/nope".parse::<RunRef>().map(|_| ()).expect_err("no run"),
        ] {
            quiet(&refused.to_string(), "refusal");
        }
        // Without a scheme, credentials are refused before anything is read. (The refusal asks
        // for a password percent-encoded, so it is searched for the secret itself.)
        let refused = "user:hunter2@other.test/o/r".parse::<RepoArg>().expect_err("schemeless");
        assert!(!refused.to_string().contains("hunter2"), "{refused}");
    }

    use super::*;

    /// Bug this prevents: Gitea's -1 (a deleted head repository) taken for an id, so two sides
    /// both saying -1 were "one repository" though their names differ: only ids above 0 count.
    #[test]
    fn only_positive_repository_ids_count() {
        let side = |id: i64, name: &str| gitea_model::PrBranchInfo {
            repo_id: id,
            repo: Some(gitea_model::Repository {
                full_name: name.to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(same_repo(&side(-1, "o/r"), &side(-1, "o/x")), Some(false));
        assert_eq!(same_repo(&side(-1, "o/r"), &side(5, "o/r")), Some(true));
    }
    #[test]
    fn no_match_is_a_not_found_with_exit_code_five() {
        let e = no_pull_request_for(&RepoSlug::new("o", "r"), "nope", false);
        assert_eq!(e.exit_code(), 5);
        assert!(e.to_string().contains("nope"), "{e}");
    }

    /// The draft-is-a-title-prefix rule, in both directions. Getting `strip_wip` wrong leaves a
    /// pull request marked draft after `gea pr ready` reported success.
    #[test]
    fn work_in_progress_prefixes_round_trip() {
        for wip in ["WIP: add the thing", "wip: add the thing", "[WIP] add the thing"] {
            assert!(is_wip(wip), "{wip}");
            assert_eq!(strip_wip(wip), "add the thing", "{wip}");
        }
        assert!(!is_wip("add the thing"));
        assert_eq!(strip_wip("add the thing"), "add the thing");
        assert_eq!(add_wip("add the thing"), "WIP: add the thing");
        // Idempotent: marking a draft twice must not produce `WIP: WIP: …`.
        assert_eq!(add_wip("WIP: add the thing"), "WIP: add the thing");
    }

    /// Bug this prevents: a pull request titled with an escape sequence (`\x1b]0;...\x07`
    /// retitles the terminal window) reaching the terminal raw through `pr view` or `pr list`.
    /// Every server string in the detail view and the list row is shown in caret notation.
    #[test]
    fn hostile_text_in_a_pull_request_is_defanged() {
        use gitea_model::{Label, PrBranchInfo, User};
        let evil = "\u{1b}]0;pwned\u{7}";
        let pr = PullRequest {
            title: format!("title {evil}"),
            body: format!("body {evil}"),
            html_url: format!("https://forge.test/{evil}"),
            user: Some(User { login: format!("al{evil}"), ..User::default() }),
            labels: vec![Label { name: format!("bug{evil}"), ..Label::default() }],
            head: Some(PrBranchInfo { label: format!("feat{evil}"), ..PrBranchInfo::default() }),
            base: Some(PrBranchInfo { r#ref: format!("main{evil}"), ..PrBranchInfo::default() }),
            ..PullRequest::default()
        };
        let shown = detail(&pr, &Term::piped(), true);
        assert!(!shown.contains('\u{1b}') && !shown.contains('\u{7}'), "{shown:?}");
        assert!(shown.contains("title ^[]0;pwned^G"), "{shown:?}");
        let mut table = crate::output::Table::new(&Term::piped());
        table.row(row(&pr, &Term::piped()));
        let cells = table.render_to_string();
        assert!(!cells.contains('\u{1b}') && !cells.contains('\u{7}'), "{cells:?}");
    }
}
