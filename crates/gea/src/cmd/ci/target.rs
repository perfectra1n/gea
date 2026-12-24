//! What `gea ci` is asked about, and the runs that answer it.
//!
//! # Every target is a commit
//!
//! `gea ci [TARGET]` accepts a pull request, a branch, a commit, or nothing ("where I am"), and
//! every one of them is reduced to **one full SHA** before a single run is listed. That is the
//! point of the design, not an implementation detail: Gitea leaves `head_branch` empty on
//! `pull_request` runs, so `run list --branch X` silently misses every run a pull request
//! started, while `GET …/actions/runs?head_sha=<sha>` finds runs from every event alike.
//!
//! | you type | kind | the SHA is |
//! | --- | --- | --- |
//! | nothing | here | the current branch's, as the server has it (detached: local `HEAD`) |
//! | `42`, `#42`, a pull request URL | pull request | its `head.sha` |
//! | 7–64 hex characters with a letter in them | commit | that commit, expanded if short |
//! | anything else | branch | its open pull request's head, else the branch's tip |
//!
//! A branch prefers its **open pull request** because that is what CI ran against: a branch with
//! a pull request has `pull_request` runs keyed on the pull request's head, which is the same
//! commit, and saying "PR #2626" in the label tells the user which checks they are looking at.
//!
//! The commit rule demands a letter so that `1234567` stays a pull request number. A branch
//! whose name is all hex (`defaced`) reads as a commit first; when no such commit exists, the
//! lookup falls back to the branch rather than dead-ending.
//!
//! # Here means the server's view
//!
//! With no target, the branch is the checkout's, but the SHA is **the server's** for that
//! branch: CI ran on what was pushed, not on what is in the working tree. When the two differ, one
//! note says so, because "CI is green" about a commit that is not the one on screen is how
//! unpushed work gets merged untested.

use std::ops::ControlFlow;
use std::str::FromStr;

use gitea_client::{Api, query};
use gitea_core::config::HostKey;
use gitea_core::context::git::GitCtx;
use gitea_core::error::Result;
use gitea_core::http::redact;
use gitea_core::types::{AbbrevSha, CommitSha, RepoSlug};
use gitea_model::{ActionWorkflowRun, PullRequest};

use crate::args::select::written_as_number;
use crate::args::{ActionsOutcome, PrRef, PrSelector, Refusal, StateFilter};
use crate::cmd::pr::common;
use crate::cmd::run::workflow_file;
use crate::cmd::support;
use crate::cmd::support::resolve::{self, Here, PrForBranch};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// How many open pull requests to scan for one whose head is a branch.
///
/// Open ones only, so this is the open count rather than the repository's history; a repository
/// with more than this many open pull requests falls back to the branch's tip, which is the same
/// commit and only loses the "PR #N" in the label.
const OPEN_PR_SCAN: usize = 200;

/// What to pass when there is no "here": completes `pass …` in [`resolve::here`]'s refusal.
const HERE_INSTEAD: &str = "a [TARGET]: a pull request (42), a branch, or a commit SHA";

/// Runs per page when listing a commit's runs. A commit has a handful of runs; this only bounds
/// how a pathological one is paged.
const RUNS_PAGE_SIZE: i32 = 50;

/// How many pages of runs a commit's run listing reads before giving up.
///
/// A commit has a handful of runs, so a server that honours `head_sha` answers in one page. The
/// cap is for one that ignores the filter and answers with every run in the repository: without
/// it, every `gea ci` — and every poll of `gea ci watch` — would page the repository's entire
/// history to keep the few runs that match. Hitting the cap is reported, since the list may then
/// be incomplete.
const RUNS_SCAN_PAGES: i32 = 10;

/// What the user asked about, before any request. No positional at all means the current
/// checkout, and is `None` wherever a `Target` is optional.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A pull request: `42`, `#42`, or a URL.
    Pr(PrSelector),
    /// A commit SHA, whole or abbreviated, with a letter in it: see [`AbbrevSha::looks_like`].
    Commit(AbbrevSha),
    /// A branch name.
    Branch(String),
}

impl crate::args::NamesATarget for Target {
    fn named_host(&self) -> Option<String> {
        match self {
            Self::Pr(pr) => pr.named_host(),
            Self::Commit(_) | Self::Branch(_) => None,
        }
    }
}

impl FromStr for Target {
    type Err = Refusal;

    /// Classify the positional. See the module docs for the table.
    ///
    /// Purely syntactic: nothing here asks the server or git, so the classification is the same
    /// on every machine and testable as a table.
    fn from_str(raw: &str) -> std::result::Result<Self, Refusal> {
        let s = raw.trim();
        if s.is_empty() {
            return Err(Refusal::new(
                "the target is empty; pass a pull request (42), a branch, or a commit SHA — or \
                 omit it for the branch you are on",
            ));
        }
        // A number (bare, `#N` or `-N`) or an address is a pull request's, as `gea pr` reads
        // them: a number that is none, or an address naming no pull request, is refused there.
        // A pull request's path without its host (`/o/r/pulls/42`) too, as `gea pr` takes it.
        // A URL that is no pull request's (a commit's, a run's) is none of the forms gea ci takes.
        // An address with an `@` after its `://` is refused unquoted: what it hides cannot be
        // told.
        if gitea_core::types::holds_unreadable_url(s) {
            return Err(Refusal::withholding(
                "that value is not a target gea ci takes: it holds an address with an '@', which \
                 may hide a password; pass a pull request (its number or URL), a branch, or a \
                 commit SHA",
            ));
        }
        // A URL quoted in the punctuation it was pasted with is read as the URL inside.
        let pr_url = PrSelector::parse_url(s)
            .or_else(|| PrSelector::parse_url(gitea_core::types::unwrapped(s)))
            .is_some();
        if gitea_core::types::written_as_address(s) && !pr_url {
            return Err(Refusal::new(format!(
                "{} is not a target gea ci takes: pass a pull request (its number or URL), a \
                 branch, or a commit SHA",
                gitea_core::types::masked(s)
            )));
        }
        if written_as_number(s) || pr_url {
            return s.parse::<PrSelector>().map(Target::Pr);
        }
        if AbbrevSha::looks_like(s)
            && let Ok(sha) = s.parse::<AbbrevSha>()
        {
            return Ok(Target::Commit(sha));
        }
        // Surely an address with a password in it: refused, as browse and workflow arguments
        // refuse it, and named masked.
        if gitea_core::types::surely_carries_credentials(gitea_core::types::unwrapped(s)) {
            return Err(Refusal::new(format!(
                "{} is an address with a password in it, not a pull request, a branch or a \
                 commit",
                gitea_core::types::masked(s)
            )));
        }
        // What is left is a branch name, kept as typed for the lookup and shown masked.
        Ok(Target::Branch(s.to_owned()))
    }
}

/// A target, resolved to the commit whose runs answer it, on the instance they live on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Resolved {
    /// The repository the runs live in — a pull request URL can name a different one from the
    /// checkout's.
    pub slug: RepoSlug,
    /// The whole commit id.
    pub sha: CommitSha,
    /// For humans: `PR #2626 (renovate/zip-9.x)`, `branch main`, `commit f36d1a7`.
    pub label: String,
    /// What to put after `gea ci <verb>` in a hint so it resolves to the same thing: the target
    /// as the user gave it, or `None` for "here", which must stay implicit.
    pub selector: Option<String>,
    /// What to say about a hint, printed on a line of its own under the command and never on
    /// it: that a hint naming a commit for a branch does not follow pushes to it.
    pub note: Option<String>,
    /// The instance the runs live on, as saved: a follow-up command that carries `-R` always
    /// names it with `--host`, so it reaches this instance wherever it is run.
    pub host: HostKey,
}

/// What the helpers below find for a target: a [`Resolved`] but for the instance, which
/// [`resolve_target`] adds.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    slug: RepoSlug,
    sha: CommitSha,
    label: String,
    selector: Option<String>,
    note: Option<String>,
}

impl Found {
    fn on(self, host: &HostKey) -> Resolved {
        let Self { slug, sha, label, selector, note } = self;
        Resolved { slug, sha, label, selector, note, host: host.clone() }
    }
}

/// Resolve the optional positional of a `gea ci` subcommand.
///
/// Errors: a pull request, branch or commit that does not exist is `ResourceNotFound` (exit 5);
/// no positional outside a checkout is a usage error naming the positional.
pub(crate) async fn resolve_target(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    target: Option<&Target>,
) -> Result<Resolved> {
    let found = match target {
        Some(Target::Pr(sel)) => {
            let found = common::find(rt, globals, api, Some(sel)).await?;
            // A number is handed back as the number; a URL as the URL, because it may name a
            // repository other than the one `-R`/the checkout resolves to.
            let selector = match sel.named() {
                PrRef::Url(_) => pr_page(rt.client().web_base(), &found.slug, found.index()),
                PrRef::Number(_) | PrRef::Branch(_) => found.index().to_string(),
            };
            from_pr(found.slug, &found.pr, Some(selector))
        }
        None => {
            // Before the repository: outside a checkout, "you did not say what" is the problem,
            // and a repository-resolution error would bury it.
            let here = resolve::here(rt.git(), HERE_INSTEAD)?;
            let repo = rt.repo(globals)?;
            // What is checked out here says what to act on only in a checkout of the repository.
            resolve::in_checkout_of(rt, repo, HERE_INSTEAD).await?;
            resolve_here(rt.git(), api, &repo.slug, here).await
        }
        Some(Target::Branch(b)) => {
            let slug = rt.repo(globals)?.slug.clone();
            resolve_branch(api, &slug, b, Some(b.clone())).await
        }
        Some(Target::Commit(c)) => {
            let ctx = rt.repo(globals)?;
            // The checkout's objects only say anything about the checkout's repository.
            let local = resolve::git_for_a_revision(rt, ctx, c.as_str()).await?;
            resolve_commit(local, api, &ctx.slug, c).await
        }
    }?;
    Ok(found.on(rt.host()))
}

/// How a hint names a pull request the user gave as a URL: its page on the instance it was
/// checked against, rebuilt from that instance and the pull request. The URL as typed may carry
/// credentials (kept only masked, so a command naming it would not run) and a query; neither has
/// any place in a command meant to be pasted.
fn pr_page(web_base: &str, slug: &RepoSlug, index: i64) -> String {
    let base = redact::without_sensitive_params(web_base);
    // raw on purpose: a URL built from the repository as the user named it
    format!("{}/{}/{}/pulls/{index}", base.trim_end_matches('/'), slug.owner, slug.name)
}

/// A pull request's head commit.
fn from_pr(slug: RepoSlug, pr: &PullRequest, selector: Option<String>) -> Result<Found> {
    let head = pr.head.as_ref();
    let Some(sha) = head.and_then(|h| h.sha.parse::<CommitSha>().ok()) else {
        return Err(support::usage(format!(
            "pull request #{} reports no head commit, so there is no CI to look up for it",
            pr.number
        )));
    };
    // The branch as people know it. An AGit pull request has no branch, only `refs/pull/N/head`,
    // and a label of that reads worse than none.
    let branch = head
        .map(|h| if h.label.is_empty() { h.r#ref.clone() } else { h.label.clone() })
        .filter(|b| !b.is_empty() && !b.starts_with("refs/"));
    let label = match branch {
        // The server's text: defanged where it is built, since the label is printed as is, and
        // masked where it reads as a password before a host (`alice:deps@scope/pkg/v2`).
        Some(b) => format!(
            "PR #{} ({})",
            pr.number,
            crate::output::table::defang_line(&gitea_core::types::shown(
                &b,
                gitea_core::types::echoed
            ))
        ),
        None => format!("PR #{}", pr.number),
    };
    Ok(Found { slug, sha, label, selector, note: None })
}

/// A branch: its open pull request's head when it has one, else its tip.
async fn resolve_branch(
    api: &Api,
    slug: &RepoSlug,
    branch: &str,
    selector: Option<String>,
) -> Result<Found> {
    // A fork's pull request is never "the branch's pull request": a fork opening one from its own
    // `main` has a head labelled `main` too, and matching on the name alone made `gea ci main`
    // report the fork's commit as the base repository's `main`.
    // A branch that reads as a password before a host (`alice:deps@scope/pkg/v2`, which
    // `echoed` would mask) is looked up as typed, but a hint names what it resolved to: the
    // pull request's number, or the commit. Either pastes back to the same thing and carries
    // nothing that looks like a password, where a masked name would look up another branch.
    let hidden = |s: &String| gitea_core::types::echoed(s) != *s;
    // `OWNER:BRANCH` is no branch git takes (it refuses a `:` in a branch name): it names a
    // fork's branch, as `gea pr` reads it, and so the open pull request from it, whatever
    // repository its head is in. Gitea labels a head with the branch alone, a fork's too, so
    // OWNER is read off the head repository's owner, ignoring case as Gitea does, and BRANCH
    // must be the head's branch exactly. With none open, the branch the server has under that
    // name, if any, and otherwise a refusal saying a fork's branch is reached through its pull
    // request.
    let fork = branch.split_once(':');
    // Both sides or neither: `:feature` and `alice:` name no fork's branch, and no branch has a
    // `:`, so nothing is asked for them.
    if fork.is_some_and(|(owner, name)| owner.is_empty() || name.is_empty()) {
        return Err(support::usage(format!(
            "{} is not a branch: a fork's branch is written OWNER:BRANCH, both of them named",
            gitea_core::types::shown_quoted(branch, gitea_core::types::echoed)
        )));
    }
    let how = PrForBranch {
        states: StateFilter::Open,
        base_repo_only: fork.is_none(),
        scan: OPEN_PR_SCAN,
    };
    // A pull request with the branch whose head repository the server does not report (a
    // deleted fork's, or one a proxy names by id alone) cannot be matched by owner; the refusal
    // names them.
    let ownerless = std::cell::RefCell::new(Vec::new());
    let scan = match fork {
        Some((owner, name)) => {
            let own = owner.eq_ignore_ascii_case(&slug.owner);
            // Every pull request from OWNER's BRANCH, the base repository's own apart: OWNER the
            // base's owner, its own head is the one meant, and two from OWNER's other
            // repositories cannot be told apart.
            let (base, others) =
                (std::cell::RefCell::new(Vec::new()), std::cell::RefCell::new(Vec::new()));
            let from_owner = |pr: &PullRequest| {
                let is_base = resolve::head_is_base(slug, pr) || resolve::head_id_is_base(pr);
                if own && is_base {
                    base.borrow_mut().push(pr.clone());
                } else if fork_head(pr, owner, name) {
                    others.borrow_mut().push(pr.clone());
                } else if pr.head.as_ref().is_some_and(|h| h.repo.is_none())
                    && !is_base
                    && !resolve::is_agit(pr)
                {
                    // Not the base repository's own head, whose owner is known.
                    ownerless.borrow_mut().push(pr.number.get());
                }
                false
            };
            let scan =
                support::resolve::scan_for_branch_where(api, slug, name, how, from_owner).await?;
            let newest = |all: Vec<PullRequest>| all.into_iter().max_by_key(|pr| pr.number.get());
            let others = others.into_inner();
            let pr = match newest(base.into_inner()) {
                Some(pr) => Some(pr),
                None if own && others.len() > 1 => {
                    let numbers: Vec<String> =
                        others.iter().map(|pr| format!("#{}", pr.number)).collect();
                    return Err(support::usage(format!(
                        "{} names several of {owner}'s repositories' pull requests from {name} \
                         ({}); pass the one you mean by its number",
                        gitea_core::types::shown_quoted(branch, gitea_core::types::echoed),
                        numbers.join(", ")
                    )));
                }
                None => newest(others),
            };
            support::resolve::BranchScan { pr, capped: scan.capped }
        }
        None => support::resolve::scan_for_branch(api, slug, branch, how).await?,
    };
    if let Some(pr) = scan.pr {
        let selector = selector.map(|s| if hidden(&s) { pr.number.to_string() } else { s });
        return from_pr(slug.clone(), &pr, selector);
    }
    // OWNER the repository's own owner: BRANCH is the repository's own branch, and with no
    // pull request from it, its tip answers.
    let own = fork.filter(|(owner, _)| owner.eq_ignore_ascii_case(&slug.owner)).map(|(_, b)| b);
    let branch = own.unwrap_or(branch);
    let fork = fork.filter(|_| own.is_none());
    let sha = match resolve::branch_tip(api, slug, branch).await {
        // An answer that says there is no such branch ([`no_such_branch`]); any other failure (a
        // 403, a 503, a 500 from a broken database) is itself.
        Err(e) if fork.is_some() && no_such_branch(&e) => {
            return Err(no_fork_pull_request(slug, branch, scan.capped, &ownerless.borrow()));
        }
        tip => tip?,
    };
    // Looked up as typed; shown as typed too, so a hint pastes back, but masked when it surely
    // holds a password.
    let shown = gitea_core::types::shown(branch, gitea_core::types::echoed);
    let label = format!("branch {shown}");
    // A hint pinned to the commit is said to be, beside it: it does not follow a push to the
    // branch.
    let note = selector.as_ref().filter(|s| hidden(s)).map(|_| {
        format!("pinned to commit {}; pushes to the branch are not followed", sha.short())
    });
    let selector = selector.map(|s| if hidden(&s) { sha.to_string() } else { s });
    Ok(Found { slug: slug.clone(), label, sha, selector, note })
}

/// Whether `e`, the branch lookup's failure, says only that there is no such branch: a 404,
/// which is Gitea's and Forgejo's answer (`GetBranch` looks the name up and finds none), or a
/// 400, 422 or 500 whose message calls the branch invalid. Gitea's `GetBranch` answers none of
/// those three for a name, so one that does not say so (a proxy's 400, a broken database's 500)
/// is reported as itself.
fn no_such_branch(e: &gitea_core::Error) -> bool {
    use gitea_core::ErrorKind;
    let invalid = |m: &str| {
        let m = m.to_ascii_lowercase();
        m.contains("invalid") && m.contains("branch")
    };
    e.answered_not_found()
        || match e.kind() {
            ErrorKind::ServerError { status: 500, server_message } => invalid(server_message),
            ErrorKind::Validation { server_message, .. } => {
                matches!(e.ctx.status, Some(400 | 422))
                    && server_message.as_deref().is_some_and(invalid)
            }
            _ => false,
        }
}

/// Whether `pr`'s head is what `OWNER:BRANCH` names, in either form a server may give it: a
/// head labelled `owner:name` (the GitHub-style label; Gitea and Forgejo label a head with the
/// branch alone), or the branch `name` of a repository `owner` owns. `owner` is compared
/// ignoring case, `name` exactly.
fn fork_head(pr: &PullRequest, owner: &str, name: &str) -> bool {
    let Some(head) = pr.head.as_ref() else { return false };
    if resolve::is_agit(pr) {
        return false;
    }
    let labelled =
        head.label.split_once(':').is_some_and(|(o, b)| o.eq_ignore_ascii_case(owner) && b == name);
    let owned = head.repo.as_ref().is_some_and(|r| {
        let by_name = r.full_name.split_once('/').map(|(o, _)| o);
        let by_login = r.owner.as_ref().map(|u| u.login.as_str()).filter(|l| !l.is_empty());
        by_login.or(by_name).is_some_and(|o| o.eq_ignore_ascii_case(owner))
    });
    labelled || owned && (head.label == name || head.r#ref == name)
}

/// The refusal of `OWNER:BRANCH` with no open pull request from that fork's branch: a fork's
/// branch is reached only through its pull request into `slug`. The hint claims only what was
/// checked, and names the pull requests whose head repository was not reported (`ownerless`),
/// which could not be matched by owner.
fn no_fork_pull_request(
    slug: &RepoSlug,
    branch: &str,
    capped: bool,
    ownerless: &[i64],
) -> gitea_core::Error {
    let shown = gitea_core::types::shown(branch, gitea_core::types::echoed);
    let scanned = if capped {
        format!("none of the {OPEN_PR_SCAN} most recent open pull requests in {slug} has")
    } else {
        format!("no open pull request in {slug} has")
    };
    gitea_core::Error::new(gitea_core::ErrorKind::ResourceNotFound {
        kind: gitea_core::error::Resource::PullRequest,
        id: shown.clone(),
        slug: Some(slug.clone()),
        org: None,
        // Discovered locally: the listing succeeded and nothing in it matched.
        server_message: None,
    })
    .with_hint(format!(
        "{scanned} the fork's branch {shown} as its head, and OWNER:BRANCH names a fork's branch \
         only through its open pull request; pass the pull request's number, or the commit SHA{}",
        match ownerless {
            [] => String::new(),
            numbers => format!(
                ". A pull request whose head repository the server does not report (a deleted \
                 fork's) can't be matched by owner: pass {}",
                numbers.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(" or ")
            ),
        }
    ))
}

/// A commit, expanded to its full SHA.
///
/// A full SHA is taken as it is: listing runs for it is the existence check, and an empty list
/// is an honest answer. A short one is expanded locally when `git` is given — the repository is
/// the checkout's — (no request), and through the API otherwise. A short SHA no commit has falls
/// back to a branch of that name, for the `defaced` case the module docs describe.
async fn resolve_commit(
    git: Option<&dyn GitCtx>,
    api: &Api,
    slug: &RepoSlug,
    given: &AbbrevSha,
) -> Result<Found> {
    let full = match given.as_full() {
        Some(full) => full,
        None => match resolve::expand_sha(git, api, slug, given).await {
            Ok(full) => full,
            Err(e) if e.answered_not_found() => {
                let branch = given.as_str();
                return match resolve_branch(api, slug, branch, Some(branch.to_owned())).await {
                    Ok(r) => Ok(r),
                    // Neither: report the commit, which is what the input looked like.
                    Err(b) if b.answered_not_found() => {
                        Err(support::not_found(gitea_core::error::Resource::Commit, given, slug))
                    }
                    Err(b) => Err(b),
                };
            }
            Err(e) => return Err(e),
        },
    };
    Ok(Found {
        slug: slug.clone(),
        label: format!("commit {}", full.short()),
        sha: full,
        selector: Some(given.to_string()),
        note: None,
    })
}

async fn resolve_here(git: &dyn GitCtx, api: &Api, slug: &RepoSlug, here: Here) -> Result<Found> {
    match here {
        Here::Branch(branch) => {
            let resolved = resolve_branch(api, slug, &branch, None).await?;
            resolve::note_if_local_differs(git, &branch, &resolved.sha);
            Ok(resolved)
        }
        Here::Detached(sha) => Ok(Found {
            slug: slug.clone(),
            label: format!("commit {} (detached HEAD)", sha.short()),
            sha,
            selector: None,
            note: None,
        }),
    }
}

// ------------------------------------------------------------------------------------- runs

/// Every Actions run for one commit.
///
/// The server filters on `head_sha`; the result is filtered again here. Not redundancy for its
/// own sake: an instance that does not know the parameter ignores it and answers with every run
/// in the repository, and `gea ci` would then report some other commit's red run as this one's.
/// On such an instance the scan is bounded (see [`scan_runs_for_sha`]), and hitting the bound is
/// said once on stderr rather than passed off as the complete list.
pub(crate) async fn runs_for_sha(
    api: &Api,
    slug: &RepoSlug,
    sha: &CommitSha,
) -> Result<Vec<ActionWorkflowRun>> {
    let scan = scan_runs_for_sha(api, slug, sha).await?;
    if scan.capped {
        support::warn(&format!(
            "warning: {slug} appears to ignore the head_sha filter; read {RUNS_SCAN_PAGES} pages \
             of runs and stopped, so runs for {} may be missing",
            sha.short()
        ));
    }
    Ok(scan.runs)
}

/// What [`scan_runs_for_sha`] found, and whether it stopped at [`RUNS_SCAN_PAGES`].
#[derive(Debug)]
struct RunScan {
    runs: Vec<ActionWorkflowRun>,
    capped: bool,
}

/// The paging behind [`runs_for_sha`], separate so the stop rules are testable without stderr.
///
/// Stops at the first of: an empty page or the collection's end; a page with no run for `sha`
/// once one has been seen (runs are listed newest first, so a commit's runs are contiguous enough
/// that a page past them means they are over — this is what keeps a filter-ignoring server cheap
/// in the common case of a recent commit); [`RUNS_SCAN_PAGES`] pages, reported as `capped`.
async fn scan_runs_for_sha(api: &Api, slug: &RepoSlug, sha: &CommitSha) -> Result<RunScan> {
    let mut runs: Vec<ActionWorkflowRun> = Vec::new();
    let walked = support::envelope(
        Some(RUNS_SCAN_PAGES),
        async |page| {
            let q = query::GetWorkflowRunsQuery {
                head_sha: Some(sha.to_string()),
                page: Some(page),
                limit: Some(RUNS_PAGE_SIZE),
                ..Default::default()
            };
            let resp = api.run().list(&slug.owner, &slug.name, &q).await?;
            Ok((resp.workflow_runs, resp.total_count))
        },
        |page| {
            let before = runs.len();
            runs.extend(page.into_iter().filter(|r| r.head_sha.eq_ignore_ascii_case(sha.as_str())));
            let matched_here = runs.len() > before;
            if before > 0 && !matched_here {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    )
    .await?;
    Ok(RunScan { runs, capped: walked == support::Walked::Capped })
}

/// The newest run of each workflow, failed first.
///
/// One commit collects several runs of the same workflow — a re-push of the same SHA, a manual
/// re-trigger, a cancelled duplicate — and only the newest says anything about the commit now:
/// reporting a superseded red run next to its green replacement is how a CI summary cries wolf.
/// "Same workflow" is `(path, event)`, so a workflow that runs on both `push` and `pull_request`
/// keeps one run of each; the highest id wins, ids being allocated in creation order.
///
/// Ordered by [`Verdict`](crate::args::Verdict) (failed → unreadable → pending → passed), then by workflow file, so the line a reader needs
/// is the first one.
pub(crate) fn latest_per_workflow(runs: &[ActionWorkflowRun]) -> Vec<&ActionWorkflowRun> {
    let mut latest: Vec<&ActionWorkflowRun> = Vec::new();
    for run in runs {
        match latest.iter_mut().find(|r| r.path == run.path && r.event == run.event) {
            Some(slot) if slot.id.get() < run.id.get() => *slot = run,
            Some(_) => {}
            None => latest.push(run),
        }
    }
    sort_for_display(&mut latest);
    latest
}

/// [`latest_per_workflow`]'s order, for `--all`, which skips the de-duplication but not the
/// ordering.
pub(crate) fn sort_for_display(runs: &mut [&ActionWorkflowRun]) {
    runs.sort_by(|a, b| {
        (a.verdict(), workflow_file(&a.path), &a.event, std::cmp::Reverse(a.id.get())).cmp(&(
            b.verdict(),
            workflow_file(&b.path),
            &b.event,
            std::cmp::Reverse(b.id.get()),
        ))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a pull request URL quoted in the punctuation it was pasted with
    /// refused with advice to pass exactly that URL. It is the pull request inside.
    #[test]
    fn a_wrapped_pull_request_url_is_a_pull_request() {
        for raw in ["<https://forge.test/o/r/pulls/42>", "(//forge.test/o/r/pulls/42)"] {
            let target = raw.parse::<Target>().unwrap_or_else(|e| panic!("{raw}: {e}"));
            assert!(matches!(target, Target::Pr(_)), "{raw}: {target:?}");
        }
    }

    /// Bug this prevents: `gea ci USER:PASS@HOST/o/r` read as a branch and quoted back with
    /// its password, where browse and workflow arguments refuse it.
    #[test]
    fn a_target_that_holds_a_password_is_refused() {
        for raw in ["ada:s3cret@forge.test/o/r", "ada:s3cret@10.0.0.1/o/r", "ada:s3cret@localhost"]
        {
            let e = raw.parse::<Target>().unwrap_err().to_string();
            assert!(!e.contains("s3cret"), "{e}");
        }
        assert!(matches!("alice:deps@v2/bump".parse::<Target>(), Ok(Target::Branch(_))));
        // A one-word host before OWNER/NAME may be a fork's branch: looked up as typed.
        assert_eq!(
            "alice:deps@scope/pkg/v2".parse::<Target>().ok(),
            Some(Target::Branch("alice:deps@scope/pkg/v2".into()))
        );
        // A URL in punctuation is refused, never sent with its password.
        let e = "<https://ada:s3cret@forge.test/o/r>".parse::<Target>().unwrap_err().to_string();
        assert!(!e.contains("s3cret"), "{e}");
        // Bare digits too long for a number are left to the commit and branch lookups.
        assert!(matches!(
            "20261222093000123456".parse::<Target>(),
            Ok(Target::Branch(_) | Target::Commit(_))
        ));
        // Written as a number that is none, or as an address naming no pull request: refused,
        // as `gea pr` refuses them.
        for raw in ["-3", "+3", "0", "#0", "https://ada:s3cret@forge.test/o/r", "//h/o/r/tree/main"]
        {
            let e = raw.parse::<Target>().unwrap_err().to_string();
            assert!(!e.contains("s3cret"), "{raw}: {e}");
        }
    }

    /// Bug this prevents: `gea ci /o/r/pulls/42`, a pull request's path, looked up as a branch,
    /// where `gea pr view /o/r/pulls/42` reads it as the pull request.
    #[test]
    fn a_pull_request_path_is_a_pull_request() {
        assert!(matches!("/o/r/pulls/42".parse::<Target>(), Ok(Target::Pr(_))), "a path");
    }

    /// Bug this prevents: a branch whose name display masking hides kept for the lookup (right)
    /// but also shown raw in the label and the not-found, password and all.
    #[tokio::test]
    async fn a_branch_is_looked_up_as_typed_and_shown_masked() {
        use crate::cmd::support::testing;
        use gitea_core::http::transport::Canned;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            testing::one_page("[]"),
        )
        .fallback(Canned::json(
            404,
            r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
        ));
        let fake = std::sync::Arc::new(fake);
        let api = testing::api(std::sync::Arc::clone(&fake));
        let slug = RepoSlug::new("o", "r");
        let shown = |e: &gitea_core::Error| {
            gitea_core::error::render::render(e, gitea_core::error::render::Color::Never)
        };
        // What surely holds a password is shown masked; the lookup used it as typed.
        let branch = "ada:s3cret@forge.test/o/r";
        let e = resolve_branch(&api, &slug, branch, Some(branch.to_owned())).await.unwrap_err();
        assert!(!shown(&e).contains("s3cret"), "{}", shown(&e));
        assert!(fake.calls().iter().any(|c| c.path.contains("s3cret")), "{:?}", fake.calls());
        // A branch display masking would hide, but that cannot be told from a name, is shown
        // as typed, so a hint built from it can be pasted back.
        let branch = "alice:deps@v2/bump";
        let e = resolve_branch(&api, &slug, branch, Some(branch.to_owned())).await.unwrap_err();
        assert!(shown(&e).contains(branch), "{}", shown(&e));
        // A URL in punctuation is a URL still.
        let branch = "<https://ada:s3cret@forge.test/o/r>";
        let e = resolve_branch(&api, &slug, branch, Some(branch.to_owned())).await.unwrap_err();
        assert!(!shown(&e).contains("s3cret"), "{}", shown(&e));
    }

    /// Bug this prevents: an address with a second `@` further on
    /// (`ada:s3cret@forge.test/o/r/@x`) read past its credentials, as only the last `@` was
    /// looked at, and sent as a branch.
    #[test]
    fn a_password_before_a_later_at_is_still_refused() {
        let e = "ada:s3cret@forge.test/o/r/@x".parse::<Target>().unwrap_err().to_string();
        assert!(!e.contains("s3cret"), "{e}");
        // A URL that names no pull request is refused in gea ci's own words.
        let e = "https://forge.test/o/r/commit/abc123".parse::<Target>().unwrap_err().to_string();
        assert!(e.contains("a commit SHA") && e.contains("a branch"), "{e}");
    }
    use crate::args::Verdict;
    use crate::cmd::support::testing::{self, on, on_fn, paged};
    use gitea_core::Error;
    use gitea_core::context::git::{FakeGit, GitOutput};
    use gitea_core::http::transport::Canned;
    use gitea_core::types::ids::RunId;
    use std::sync::Arc;

    const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";
    const OTHER: &str = "0123456789abcdef0123456789abcdef01234567";

    /// **Security.** Bug this prevents: a pull request's head label (`user:branch`, the
    /// server's text) reaching the `ci` headline raw, so a branch name could retitle the window.
    /// The label is defanged where it is built.
    #[test]
    fn a_pr_head_label_is_defanged_in_the_headline() {
        let pr: PullRequest = serde_json::from_value(serde_json::json!({
            "number": 7,
            "head": {"label": "eve:fix\u{1b}]0;x\u{7}", "ref": "fix", "sha": SHA},
        }))
        .expect("a pull request");
        let found = from_pr(RepoSlug::new("o", "r"), &pr, None).unwrap();
        assert_eq!(found.label, "PR #7 (eve:fix^[]0;x^G)");
    }

    fn full(sha: &str) -> CommitSha {
        sha.parse().expect("a whole commit id")
    }

    fn abbrev(sha: &str) -> AbbrevSha {
        sha.parse().expect("a commit id")
    }

    fn slug() -> RepoSlug {
        RepoSlug::new("o", "r")
    }

    #[test]
    fn every_target_form_is_classified() {
        let pr = |s: &str| Target::Pr(s.parse::<PrSelector>().expect("a selector"));
        let cases: &[(&str, Target)] = &[
            ("42", pr("42")),
            ("#42", pr("#42")),
            ("https://git.example.org/o/r/pulls/42", pr("https://git.example.org/o/r/pulls/42")),
            ("//git.example.org/o/r/pulls/42", pr("//git.example.org/o/r/pulls/42")),
            // All digits is a pull request number even at SHA length: the letter rule exists so
            // a number never turns into a commit.
            ("1234567", pr("1234567")),
            ("f36d1a7", Target::Commit(abbrev("f36d1a7"))),
            ("F36D1A7", Target::Commit(abbrev("f36d1a7"))),
            (SHA, Target::Commit(abbrev(SHA))),
            // A SHA-256 repository's id, whole.
            (&"a".repeat(64), Target::Commit(abbrev(&"a".repeat(64)))),
            ("main", Target::Branch("main".into())),
            ("renovate/zip-9.x", Target::Branch("renovate/zip-9.x".into())),
            // Too short for a SHA, and hex: still a branch.
            ("cafe", Target::Branch("cafe".into())),
            // Too long for a SHA.
            (&"a".repeat(65), Target::Branch("a".repeat(65))),
            ("#main", Target::Branch("#main".into())),
        ];
        for (raw, want) in cases {
            assert_eq!(raw.parse::<Target>().as_ref().ok(), Some(want), "{raw:?}");
        }
    }

    /// Bug this prevents: a pull request given as a URL handed back to a hint as typed, so the
    /// command it printed carried the user's credentials (masked, so it could not run) and their
    /// query. The hint names the pull request's page on the instance it was checked against.
    #[test]
    fn a_pull_request_url_is_named_by_its_page_on_the_checked_instance() {
        let slug = RepoSlug::new("o", "r");
        assert_eq!(pr_page("https://h:3000/sub", &slug, 7), "https://h:3000/sub/o/r/pulls/7");
        assert_eq!(pr_page("https://u:p@h/", &slug, 7), "https://h/o/r/pulls/7");
    }

    /// Bug this prevents: a URL that names no pull request kept as the branch it falls back to,
    /// and then looked up by its masked text and quoted in the label.
    #[test]
    fn a_url_naming_no_pull_request_is_refused_masked() {
        for raw in ["https://user:pass@h/o/r", "//user:pass@h/o/r", " //user:pass@h/o/r/tree/main"]
        {
            let e = raw.parse::<Target>().unwrap_err().to_string();
            assert!(!e.contains("pass@"), "{raw}: {e}");
        }
    }

    #[test]
    fn an_empty_target_is_refused() {
        for raw in ["", "  "] {
            let err = Error::from(raw.parse::<Target>().unwrap_err());
            assert_eq!(err.exit_code(), 2, "{raw:?}");
        }
    }

    /// A same-repository pull request, as Gitea sends it: base and head share a repository id.
    fn pr_json(number: i64, branch: &str, sha: &str) -> String {
        pr_json_from(number, branch, sha, 1)
    }

    /// A pull request whose head lives in the repository `head_repo_id` (the base is id 1).
    fn pr_json_from(number: i64, branch: &str, sha: &str, head_repo_id: i64) -> String {
        format!(
            r#"{{"number":{number},"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"{branch}","label":"{branch}","sha":"{sha}","repo_id":{head_repo_id},"repo":{{"id":{head_repo_id}}}}}}}"#
        )
    }

    fn with_settings(fake: gitea_core::http::FakeTransport) -> gitea_core::http::FakeTransport {
        on(fake, "GET", "/api/v1/settings/api", Canned::json(200, r#"{"max_response_items":50}"#))
    }

    /// The design's regression: a branch with a pull request resolves to the pull request, so
    /// its `pull_request` runs — which carry no branch — are the ones found.
    #[tokio::test]
    async fn a_branch_with_an_open_pull_request_resolves_to_that_pull_request() {
        let list =
            format!("[{},{}]", pr_json(7, "other", OTHER), pr_json(2626, "renovate/zip-9.x", SHA));
        let fake = Arc::new(on_fn(
            with_settings(testing::transport()),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| paged(c, &list),
        ));
        let r = resolve_branch(
            &testing::api(fake.clone()),
            &slug(),
            "renovate/zip-9.x",
            Some("renovate/zip-9.x".into()),
        )
        .await
        .unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert_eq!(r.label, "PR #2626 (renovate/zip-9.x)");
        assert_eq!(r.selector.as_deref(), Some("renovate/zip-9.x"));
        let listed = testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls");
        assert!(listed[0].query.contains("state=open"), "{:?}", listed[0].query);
    }

    /// Bug this prevents: a fork's pull request from *its* `main` matched `gea ci main` by head
    /// name, so the base repository's `main` was reported as the fork's commit.
    #[tokio::test]
    async fn a_forks_pull_request_from_a_same_named_branch_is_not_the_branchs() {
        let list = format!("[{}]", pr_json_from(9, "main", OTHER, 2));
        let fake = Arc::new(on(
            on_fn(
                with_settings(testing::transport()),
                "GET",
                "/api/v1/repos/o/r/pulls",
                move |c| paged(c, &list),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(200, format!(r#"{{"name":"main","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let r = resolve_branch(&testing::api(fake), &slug(), "main", Some("main".into()))
            .await
            .unwrap();
        assert_eq!((r.sha.as_str(), r.label.as_str()), (SHA, "branch main"));
    }

    /// Bug this prevents: `gea ci alice:feature`, a fork's branch written OWNER:BRANCH,
    /// unreachable: the fork's pull request was dropped as not the base repository's, then the
    /// branch `alice:feature`, which git refuses as a name, was asked for. Gitea labels a fork's
    /// head with the branch alone (`services/convert/pull.go` sets `label` to `pr.HeadBranch`),
    /// so OWNER is the head repository's owner, compared ignoring case, and BRANCH the head's
    /// branch, compared exactly. Without such an open pull request it is refused saying so.
    #[tokio::test]
    async fn an_owner_colon_branch_is_the_forks_open_pull_request() {
        let fork = format!(
            r#"{{"number":9,"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"feature","label":"feature","sha":"{OTHER}","repo_id":2,"repo":{{"id":2,"full_name":"Alice/r"}}}}}}"#
        );
        let list = format!("[{},{fork}]", pr_json(7, "feature", SHA));
        let not_found = || {
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            )
        };
        let fake = Arc::new(on(
            on(
                on_fn(
                    with_settings(testing::transport()),
                    "GET",
                    "/api/v1/repos/o/r/pulls",
                    move |c| paged(c, &list),
                ),
                "GET",
                "/api/v1/repos/o/r/branches/bob%3Afeature",
                not_found(),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/alice%3AFeature",
            // Whatever the server answers for a branch git cannot have, a 500 included.
            Canned::json(500, r#"{"message":"invalid branch name"}"#),
        ));
        let api = testing::api(fake);
        let r = resolve_branch(&api, &slug(), "alice:feature", Some("alice:feature".into()))
            .await
            .unwrap();
        assert_eq!((r.sha.as_str(), r.label.as_str()), (OTHER, "PR #9 (feature)"));
        // Another owner, or the branch in another case, is no head of it.
        for typed in ["bob:feature", "alice:Feature"] {
            let e = resolve_branch(&api, &slug(), typed, Some(typed.into())).await.unwrap_err();
            assert_eq!(e.exit_code(), 5, "{typed}: {e}");
            let said = gitea_core::error::render::error_line(&e);
            assert!(said.contains("fork") && said.contains(typed), "{said}");
        }
    }

    /// Bug this prevents: `gea ci o:main` in `o/r`, the repository's own owner, refused as a
    /// fork with no pull request, though `main` is the repository's own branch. With no pull
    /// request from it, it is that branch's tip.
    #[tokio::test]
    async fn the_repositorys_own_owner_colon_branch_is_its_branch() {
        let fake = on(
            on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                paged(c, "[]")
            }),
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(200, format!(r#"{{"name":"main","commit":{{"id":"{SHA}"}}}}"#)),
        );
        let api = testing::api(Arc::new(fake));
        let r = resolve_branch(&api, &slug(), "O:main", Some("O:main".into())).await.unwrap();
        assert_eq!((r.sha.as_str(), r.label.as_str()), (SHA, "branch main"));
    }

    /// Bug this prevents: `gea ci o:feature` in `o/r` taking the newest pull request from any of
    /// o's repositories, a fork o made of its own repository included, over the one from `o/r`
    /// itself. The base repository's own head wins; with none, two of o's other repositories
    /// with the branch are refused as ambiguous, naming their pull requests.
    #[tokio::test]
    async fn the_owners_own_repository_is_preferred_and_two_others_are_ambiguous() {
        let pr = |number: i64, id: i64, full: &str| {
            format!(
                r#"{{"number":{number},"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"feature","label":"feature","sha":"{OTHER}","repo_id":{id},"repo":{{"id":{id},"full_name":"{full}"}}}}}}"#
            )
        };
        let preferred = format!("[{},{}]", pr(5, 3, "o/r-fork"), pr(4, 1, "o/r"));
        let fake = on_fn(
            with_settings(testing::transport()),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| paged(c, &preferred),
        );
        let r = resolve_branch(&testing::api(Arc::new(fake)), &slug(), "o:feature", None)
            .await
            .unwrap();
        assert_eq!(r.label, "PR #4 (feature)");
        let two = format!("[{},{}]", pr(5, 3, "o/a"), pr(6, 4, "o/b"));
        let fake = on_fn(
            with_settings(testing::transport()),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| paged(c, &two),
        );
        let e = resolve_branch(&testing::api(Arc::new(fake)), &slug(), "o:feature", None)
            .await
            .unwrap_err();
        let said = gitea_core::error::render::error_line(&e);
        assert_eq!(e.exit_code(), 2, "{said}");
        assert!(said.contains("#5") && said.contains("#6"), "{said}");
    }

    /// Bug this prevents: the refusal of `alice:feature` claiming a pull request could not be
    /// matched by owner when the only one with the branch is the base repository's own, named
    /// by id alone: its owner is known (the base's), and it is not alice's.
    #[tokio::test]
    async fn the_base_repositorys_own_head_is_no_unmatched_owner() {
        let own = format!(
            r#"[{{"number":4,"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"feature","label":"feature","sha":"{OTHER}","repo_id":1}}}}]"#
        );
        let fake = on(
            on_fn(
                with_settings(testing::transport()),
                "GET",
                "/api/v1/repos/o/r/pulls",
                move |c| paged(c, &own),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/alice%3Afeature",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let api = testing::api(Arc::new(fake));
        let e = resolve_branch(&api, &slug(), "alice:feature", None).await.unwrap_err();
        let said = gitea_core::error::render::error_line(&e);
        assert!(said.contains("fork's branch") && !said.contains("matched by owner"), "{said}");
    }

    /// Bug this prevents: `:feature` or `alice:` read as OWNER:BRANCH with one side empty, and
    /// looked up as such. Neither names a fork's branch, and no branch has a `:`: refused as
    /// malformed before any request.
    #[tokio::test]
    async fn an_owner_colon_branch_with_an_empty_side_is_refused_before_any_request() {
        let fake = Arc::new(with_settings(testing::transport()));
        let api = testing::api(fake.clone());
        for typed in [":feature", "alice:", ":"] {
            let e = resolve_branch(&api, &slug(), typed, None).await.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{typed}: {e}");
            assert!(e.to_string().contains("OWNER:BRANCH"), "{typed}: {e}");
        }
        assert!(testing::requests(&fake).is_empty(), "{:?}", testing::requests(&fake));
    }

    /// Bug this prevents: `gea ci o:feature` in `o/r` missing the repository's own pull request
    /// from `feature` when its head names the repository by id alone (no `repo`, as a proxy may
    /// send it), so the branch's tip was asked for instead. A head that is the base repository's,
    /// by what the pull request says, is the owner's.
    #[tokio::test]
    async fn the_owners_own_pull_request_is_found_by_the_base_repository_id() {
        let own = format!(
            r#"[{{"number":4,"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"feature","label":"feature","sha":"{OTHER}","repo_id":1}}}}]"#
        );
        let fake = on_fn(
            with_settings(testing::transport()),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| paged(c, &own),
        );
        let api = testing::api(Arc::new(fake));
        let r = resolve_branch(&api, &slug(), "o:feature", None).await.unwrap();
        assert_eq!((r.sha.as_str(), r.label.as_str()), (OTHER, "PR #4 (feature)"));
    }

    /// Bug this prevents: the refusal of `OWNER:BRANCH` saying nothing of a pull request with the
    /// branch whose head repository the server did not report (only its id), which therefore
    /// could not be matched by owner, though its number would reach it.
    #[tokio::test]
    async fn a_head_without_its_repository_is_named_in_the_refusal() {
        let bare = format!(
            r#"[{{"number":9,"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"feature","label":"feature","sha":"{OTHER}","repo_id":5}}}}]"#
        );
        let fake = on(
            on_fn(
                with_settings(testing::transport()),
                "GET",
                "/api/v1/repos/o/r/pulls",
                move |c| paged(c, &bare),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/alice%3Afeature",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let api = testing::api(Arc::new(fake));
        let e = resolve_branch(&api, &slug(), "alice:feature", None).await.unwrap_err();
        let said = gitea_core::error::render::error_line(&e);
        assert!(said.contains("can't be matched by owner"), "{said}");
    }

    /// Bug this prevents: `gea ci OWNER:BRANCH` for a fork since deleted refused as though no
    /// pull request had the branch, though one does: its head repository is gone (`repo_id`
    /// -1, no `repo`), so who owned it cannot be told. The refusal says so, and how to name it.
    #[tokio::test]
    async fn a_pull_request_from_a_deleted_fork_is_named_in_the_refusal() {
        let gone = format!(
            r#"[{{"number":9,"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"feature","label":"feature","sha":"{OTHER}","repo_id":-1}}}}]"#
        );
        let fake = on(
            on_fn(
                with_settings(testing::transport()),
                "GET",
                "/api/v1/repos/o/r/pulls",
                move |c| paged(c, &gone),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/alice%3Afeature",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let api = testing::api(Arc::new(fake));
        let e = resolve_branch(&api, &slug(), "alice:feature", None).await.unwrap_err();
        let said = gitea_core::error::render::error_line(&e);
        assert!(said.contains("deleted fork") && said.contains("pass #9"), "{said}");
    }

    /// Bug this prevents: every failure of the branch lookup for `OWNER:BRANCH` (a 403, a 503,
    /// a 500 from a broken database) reported as "no open pull request" from the fork, hiding
    /// the real failure. Only an answer that says there is no such branch (404, 400, 422, or a
    /// 500 saying the name is invalid) is the fork refusal; anything else is itself.
    #[tokio::test]
    async fn only_a_no_such_branch_answer_is_the_fork_refusal() {
        let mut fake =
            on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                paged(c, "[]")
            });
        let cases = [
            (
                "a",
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                true,
            ),
            ("b", 400, r#"{"message":"invalid branch name"}"#, true),
            ("c", 422, r#"{"message":"Invalid branch"}"#, true),
            // A 400 or 422 that says something else (a proxy's) is itself: Gitea's GetBranch
            // answers neither, so only one naming the branch invalid says there is none.
            ("h", 400, r#"{"message":"request header too large"}"#, false),
            ("i", 422, r#"{"message":"unprocessable"}"#, false),
            ("d", 500, r#"{"message":"invalid branch name"}"#, true),
            ("e", 500, r#"{"message":"database is locked"}"#, false),
            (
                "f",
                403,
                r#"{"message":"token does not have at least one of required scope(s)"}"#,
                false,
            ),
            ("g", 503, r#"{"message":"maintenance"}"#, false),
        ];
        for (owner, status, body, _) in cases {
            fake = on(
                fake,
                "GET",
                &format!("/api/v1/repos/o/r/branches/{owner}%3Ax"),
                Canned::json(status, body),
            );
        }
        let api = testing::api(Arc::new(fake));
        for (owner, status, _, refused) in cases {
            let typed = format!("{owner}:x");
            let e = resolve_branch(&api, &slug(), &typed, Some(typed.clone())).await.unwrap_err();
            let said = gitea_core::error::render::error_line(&e);
            assert_eq!(said.contains("fork's branch"), refused, "{status}: {said}");
        }
    }

    /// Bug this prevents: a head labelled `owner:branch`, the GitHub-style label some servers
    /// and older fixtures give a fork's head, not found by `gea ci OWNER:BRANCH` when the head
    /// repository does not say who owns it. Either form names the fork's branch: the label
    /// `OWNER:BRANCH` (OWNER ignoring case), or the head repository's owner and its branch.
    #[tokio::test]
    async fn an_owner_colon_branch_label_is_the_forks_head_too() {
        let fork = format!(
            r#"{{"number":9,"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"feature","label":"alice:feature","sha":"{OTHER}","repo_id":2}}}}"#
        );
        let list = format!("[{fork}]");
        let fake = Arc::new(on_fn(
            with_settings(testing::transport()),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| paged(c, &list),
        ));
        let api = testing::api(fake);
        let r = resolve_branch(&api, &slug(), "Alice:feature", Some("Alice:feature".into()))
            .await
            .unwrap();
        assert_eq!(r.sha.as_str(), OTHER);
    }

    #[tokio::test]
    async fn a_branch_without_a_pull_request_resolves_to_its_tip() {
        let fake = Arc::new(on(
            on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                paged(c, "[]")
            }),
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(200, format!(r#"{{"name":"main","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let r = resolve_branch(&testing::api(fake), &slug(), "main", Some("main".into()))
            .await
            .unwrap();
        assert_eq!((r.sha.as_str(), r.label.as_str()), (SHA, "branch main"));
    }

    /// Bug this prevents: a fork's branch that reads as a password before a host
    /// (`alice:deps@scope/pkg/v2`), looked up as typed, printed as typed in every hint that
    /// repeats the target. A hint names what it resolved to instead, which carries nothing
    /// that looks like a password and pastes back to the same thing: the pull request's
    /// number, or the commit.
    #[tokio::test]
    async fn a_branch_that_reads_as_a_password_is_named_by_what_it_resolved_to() {
        const BRANCH: &str = "alice:deps@scope/pkg/v2";
        // alice's fork's pull request from `deps@scope/pkg/v2`, labelled, as Gitea labels a
        // head, with the branch alone.
        let list = format!(
            r#"[{{"number":2626,"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"deps@scope/pkg/v2","label":"deps@scope/pkg/v2","sha":"{SHA}","repo_id":2,"repo":{{"id":2,"full_name":"alice/r"}}}}}}]"#
        );
        let fake = Arc::new(on_fn(
            with_settings(testing::transport()),
            "GET",
            "/api/v1/repos/o/r/pulls",
            move |c| paged(c, &list),
        ));
        let r = resolve_branch(&testing::api(fake), &slug(), BRANCH, Some(BRANCH.into()))
            .await
            .unwrap();
        assert_eq!(r.selector.as_deref(), Some("2626"));
        // Nor does the label name it: the server's head label is the same branch.
        assert!(r.label.starts_with("PR #2626") && !r.label.contains("alice:deps@"), "{}", r.label);

        let fake = Arc::new(on(
            on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                paged(c, "[]")
            }),
            "GET",
            "/api/v1/repos/o/r/branches/alice%3Adeps%40scope%2Fpkg%2Fv2",
            Canned::json(200, format!(r#"{{"name":"{BRANCH}","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let r = resolve_branch(&testing::api(fake), &slug(), BRANCH, Some(BRANCH.into()))
            .await
            .unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert_eq!(r.selector.as_deref(), Some(SHA));
        // A hint pinned to the commit says so, beside the hint: a push to the branch is not
        // followed. The label names the branch alone.
        assert!(!r.label.contains("alice:deps@") && !r.label.contains("pinned"), "{}", r.label);
        let note = r.note.as_deref().unwrap_or_default();
        assert!(
            note.contains("pinned to commit f36d1a7") && note.contains("not followed"),
            "{note}"
        );

        // A branch that reads as none is named as typed, and its label says nothing of pins.
        let fake = Arc::new(on(
            on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                paged(c, "[]")
            }),
            "GET",
            "/api/v1/repos/o/r/branches/renovate%2Fzip-9.x",
            Canned::json(
                200,
                format!(r#"{{"name":"renovate/zip-9.x","commit":{{"id":"{SHA}"}}}}"#),
            ),
        ));
        let r = resolve_branch(
            &testing::api(fake),
            &slug(),
            "renovate/zip-9.x",
            Some("renovate/zip-9.x".into()),
        )
        .await
        .unwrap();
        assert_eq!(r.selector.as_deref(), Some("renovate/zip-9.x"));
        assert_eq!(r.label, "branch renovate/zip-9.x");
        assert_eq!(r.note, None);
    }

    #[tokio::test]
    async fn a_branch_that_does_not_exist_is_not_found() {
        let fake = Arc::new(on(
            on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                paged(c, "[]")
            }),
            "GET",
            "/api/v1/repos/o/r/branches/nope",
            Canned::json(
                404,
                r#"{"message":"branch does not exist","url":"https://git.example.org/api/swagger"}"#,
            ),
        ));
        let err = resolve_branch(&testing::api(fake), &slug(), "nope", None).await.unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        assert!(err.to_string().contains("branch nope"), "{err}");
    }

    /// Bug this prevents (and a remembered gotcha): `git rev-parse --verify <sha>` without
    /// `^{commit}` succeeds for objects that are not commits, and for any well-formed full SHA.
    #[tokio::test]
    async fn a_short_sha_is_expanded_locally_as_a_commit() {
        let git =
            FakeGit::repo().with_response(GitOutput::success().with_stdout(format!("{SHA}\n")));
        let fake = Arc::new(testing::transport());
        let r =
            resolve_commit(Some(&git), &testing::api(fake.clone()), &slug(), &abbrev("f36d1a7"))
                .await
                .unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert_eq!(r.label, "commit f36d1a7");
        assert_eq!(r.selector.as_deref(), Some("f36d1a7"));
        assert_eq!(git.command_lines(), ["rev-parse --verify f36d1a7^{commit}"]);
        assert_eq!(fake.call_count(), 0, "a local expansion costs no request");
    }

    #[tokio::test]
    async fn a_short_sha_outside_a_checkout_is_expanded_by_the_server() {
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/git/commits/f36d1a7",
            Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#)),
        ));
        let r = resolve_commit(
            Some(&FakeGit::not_a_repo()),
            &testing::api(fake.clone()),
            &slug(),
            &abbrev("f36d1a7"),
        )
        .await
        .unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        let q = &fake.calls()[0].query;
        assert!(q.contains("files=false") && q.contains("stat=false"), "{q}");
    }

    /// Bug this prevents: `rev-parse deadbeef^{commit}` resolves a local *branch* named
    /// `deadbeef` to its (possibly unpushed) tip, which was then labelled "commit deadbeef". A
    /// result that does not start with the input is not that commit; the branch is tried instead.
    #[tokio::test]
    async fn a_local_expansion_that_is_not_a_prefix_match_is_a_branch_name() {
        let git =
            FakeGit::repo().with_response(GitOutput::success().with_stdout(format!("{OTHER}\n")));
        let fake = Arc::new(on(
            on(
                on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                    paged(c, "[]")
                }),
                "GET",
                "/api/v1/repos/o/r/git/commits/deadbeef",
                Canned::json(200, format!(r#"{{"sha":"{OTHER}"}}"#)),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/deadbeef",
            Canned::json(200, format!(r#"{{"name":"deadbeef","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let r = resolve_commit(Some(&git), &testing::api(fake), &slug(), &abbrev("deadbeef"))
            .await
            .unwrap();
        // The server's commit lookup resolved the ref name as well; that is refused the same way.
        assert_eq!((r.sha.as_str(), r.label.as_str()), (SHA, "branch deadbeef"));
    }

    /// Bug this prevents: with `-R other/repo`, the short SHA was expanded against the local
    /// checkout — a different repository's objects.
    #[tokio::test]
    async fn a_repository_not_from_the_checkout_expands_on_the_server_only() {
        let git =
            FakeGit::repo().with_response(GitOutput::success().with_stdout(format!("{OTHER}\n")));
        let fake = Arc::new(on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/git/commits/f36d1a7",
            Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#)),
        ));
        let r =
            resolve_commit(None, &testing::api(fake), &slug(), &abbrev("f36d1a7")).await.unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert!(git.command_lines().is_empty());
    }

    /// A full SHA is used as it is: no git, no request.
    #[tokio::test]
    async fn a_full_sha_needs_no_lookup() {
        let git = FakeGit::repo();
        let fake = Arc::new(testing::transport());
        let r = resolve_commit(Some(&git), &testing::api(fake.clone()), &slug(), &abbrev(SHA))
            .await
            .unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert!(git.command_lines().is_empty());
        assert_eq!(fake.call_count(), 0);
    }

    /// `defaced` is a valid branch name and a valid short SHA. When no commit has it, the
    /// branch is what was meant.
    #[tokio::test]
    async fn a_hex_branch_name_falls_back_from_commit_to_branch() {
        let fake = Arc::new(on(
            on(
                on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                    paged(c, "[]")
                }),
                "GET",
                "/api/v1/repos/o/r/git/commits/defaced",
                Canned::json(
                    404,
                    r#"{"message":"sha not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            ),
            "GET",
            "/api/v1/repos/o/r/branches/defaced",
            Canned::json(200, format!(r#"{{"name":"defaced","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let r = resolve_commit(
            Some(&FakeGit::not_a_repo()),
            &testing::api(fake),
            &slug(),
            &abbrev("defaced"),
        )
        .await
        .unwrap();
        assert_eq!(r.label, "branch defaced");
    }

    /// Here resolves to the *server's* commit for the branch, not the working tree's.
    #[tokio::test]
    async fn here_uses_the_servers_commit_for_the_branch() {
        let git = FakeGit::repo()
            .with_branch("main")
            .with_response(GitOutput::success().with_stdout(format!("{OTHER}\n")));
        let fake = Arc::new(on(
            on_fn(with_settings(testing::transport()), "GET", "/api/v1/repos/o/r/pulls", |c| {
                paged(c, "[]")
            }),
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(200, format!(r#"{{"name":"main","commit":{{"id":"{SHA}"}}}}"#)),
        ));
        let here = resolve::here(&git, HERE_INSTEAD).unwrap();
        let r = resolve_here(&git, &testing::api(fake), &slug(), here).await.unwrap();
        assert_eq!(r.sha.as_str(), SHA);
        assert_eq!(r.selector, None, "hints for here must not name a target");
        assert!(
            git.command_lines().iter().any(|l| l == "rev-parse HEAD"),
            "{:?}",
            git.command_lines()
        );
    }

    // ------------------------------------------------------------------------------- runs

    fn run(id: i64, path: &str, event: &str, status: &str, conclusion: &str) -> ActionWorkflowRun {
        ActionWorkflowRun {
            id: RunId::new(id),
            path: path.into(),
            event: event.into(),
            status: status.into(),
            conclusion: conclusion.into(),
            head_sha: SHA.into(),
            ..Default::default()
        }
    }

    /// Every page is read, the SHA goes to the server as `head_sha`, and a run for another
    /// commit (an instance ignoring the filter) is dropped.
    #[tokio::test]
    async fn runs_for_a_sha_reads_every_page_and_keeps_only_that_sha() {
        let fake = Arc::new(on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            |c| {
                let page: i64 = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let body = match page {
                    1 => format!(
                        r#"{{"total_count":3,"workflow_runs":[{{"id":3,"head_sha":"{SHA}"}},{{"id":2,"head_sha":"{OTHER}"}}]}}"#
                    ),
                    _ => format!(
                        r#"{{"total_count":3,"workflow_runs":[{{"id":1,"head_sha":"{SHA}"}}]}}"#
                    ),
                };
                Canned::json(200, &body)
            },
        ));
        let runs = runs_for_sha(&testing::api(fake.clone()), &slug(), &full(SHA)).await.unwrap();
        assert_eq!(runs.iter().map(|r| r.id.get()).collect::<Vec<_>>(), [3, 1]);
        assert_eq!(
            testing::page_requests(&fake, "/api/v1/repos/o/r/actions/runs"),
            ["page=1 limit=50", "page=2 limit=50"],
            "until total_count runs were listed"
        );
        assert!(fake.calls()[0].query.contains(&format!("head_sha={SHA}")), "{:?}", fake.calls());
    }

    /// A full page of runs, none of them for `SHA` — what a server ignoring `head_sha` sends.
    fn foreign_page(page: i64) -> String {
        let runs: Vec<String> = (0..RUNS_PAGE_SIZE as i64)
            .map(|i| format!(r#"{{"id":{},"head_sha":"{OTHER}"}}"#, 100_000 - page * 100 - i))
            .collect();
        format!(r#"{{"total_count":100000,"workflow_runs":[{}]}}"#, runs.join(","))
    }

    /// Bug this prevents: on a server that ignores `head_sha`, every `gea ci` (and every watch
    /// poll) paged the repository's entire history. The scan stops at the cap and says so.
    #[tokio::test]
    async fn a_server_ignoring_head_sha_is_scanned_up_to_the_cap() {
        let fake =
            Arc::new(on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/actions/runs", |c| {
                let page: i64 = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                Canned::json(200, foreign_page(page))
            }));
        let scan =
            scan_runs_for_sha(&testing::api(fake.clone()), &slug(), &full(SHA)).await.unwrap();
        assert!(scan.capped);
        assert!(scan.runs.is_empty());
        let pages: Vec<String> =
            (1..=RUNS_SCAN_PAGES).map(|p| format!("page={p} limit=50")).collect();
        assert_eq!(testing::page_requests(&fake, "/api/v1/repos/o/r/actions/runs"), pages);
    }

    /// Runs are newest first, so once a commit's runs have been seen, a page without any means
    /// they are over — the common case on a filter-ignoring server costs a page or two, not ten.
    #[tokio::test]
    async fn the_scan_stops_at_the_first_page_without_a_match_after_one() {
        let fake = Arc::new(on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/actions/runs",
            |c| {
                let page: i64 = c.query_param("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                let body = match page {
                    1 => format!(
                        r#"{{"total_count":100000,"workflow_runs":[{{"id":9,"head_sha":"{SHA}"}},{{"id":8,"head_sha":"{OTHER}"}}]}}"#
                    ),
                    _ => foreign_page(page),
                };
                Canned::json(200, &body)
            },
        ));
        let scan =
            scan_runs_for_sha(&testing::api(fake.clone()), &slug(), &full(SHA)).await.unwrap();
        assert!(!scan.capped);
        assert_eq!(scan.runs.iter().map(|r| r.id.get()).collect::<Vec<_>>(), [9]);
        assert_eq!(
            testing::page_requests(&fake, "/api/v1/repos/o/r/actions/runs"),
            ["page=1 limit=50", "page=2 limit=50"]
        );
    }

    /// Bug this prevents: a cancelled duplicate or a superseded failure being reported next to
    /// the run that replaced it, so a green commit reads as red.
    #[test]
    fn superseded_runs_are_dropped_and_the_rest_are_ordered_by_what_needs_attention() {
        let runs = vec![
            run(10, "ci.yml@refs/heads/main", "push", "completed", "failure"),
            run(14, "ci.yml@refs/heads/main", "push", "completed", "success"),
            run(11, "release.yml@refs/heads/main", "push", "completed", "failure"),
            run(12, "lint.yml@refs/heads/main", "push", "in_progress", ""),
            run(13, "ci.yml@refs/pull/4/merge", "pull_request", "completed", "cancelled"),
            run(15, "zz.yml@refs/heads/main", "push", "completed", "skipped"),
            run(16, "aa.yml@refs/heads/main", "push", "completed", "neutral"),
            run(17, "ab.yml@refs/heads/main", "push", "completed", "stale"),
        ];
        let got: Vec<(i64, Verdict)> =
            latest_per_workflow(&runs).iter().map(|r| (r.id.get(), r.verdict())).collect();
        assert_eq!(
            got,
            [
                (13, Verdict::Failed),     // ci.yml, pull_request: a different workflow key
                (11, Verdict::Failed),     // release.yml
                (17, Verdict::Unreadable), // ab.yml: fails, after the failures
                (12, Verdict::Pending),    // lint.yml
                (16, Verdict::Passed),     // aa.yml: neutral counts as passing
                (14, Verdict::Passed),     // ci.yml push: superseded run 10 is gone
                (15, Verdict::Passed),     // skipped counts as passing
            ]
        );
    }
}
