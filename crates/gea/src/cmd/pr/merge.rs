//! `gea pr merge` — one style enum, and the server's own reason when it says no.
//!
//! # One enum, not three booleans
//!
//! `gh` has `--merge`, `--squash` and `--rebase` as three independent booleans, and then has to
//! reject two of them together. Gitea's API takes a single `do` field whose value is one of
//! `merge`, `rebase`, `rebase-merge`, `squash`, `fast-forward-only`, `manually-merged` — so `-s`
//! takes that value directly and cannot express a contradiction. `--merge`, `--squash` and
//! `--rebase` are kept as aliases because the muscle memory is real, and they are `conflicts_with`
//! each other so the contradiction is still a usage error rather than a coin toss.
//!
//! `fast-forward-only` has no `gh` equivalent at all. It is the option for a repository that wants a
//! linear history with no merge commit and no rewriting, and it is worth knowing exists.
//!
//! # The refusal
//!
//! **Gitea answers an un-mergeable pull request with HTTP 405** and a body explaining why: the
//! branch is behind, a required check has not passed, a review is missing, the pull request is a
//! draft. `tea`'s single worst bug is printing `failed to merge PR, is it still open?` for every one
//! of those.
//!
//! Nothing in this module is needed to avoid it any more. `gitea_core`'s classifier splits a 405
//! on its body: an HTML page or an empty body really is a missing route and stays
//! `RouteNotFound`, while a 405 that carries words becomes `ErrorKind::StateConflict`, which names
//! the resource (`pull request 4212`) and prints the server's own reason. So the merge goes
//! through the typed client like every other call, and the reason survives because the taxonomy
//! has somewhere to put it.

use clap::Args as ClapArgs;
use gitea_core::config::HostKey;
use gitea_core::types::{AbbrevSha, CommitSha, RepoSlug};
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::{MergePullRequestOption, MergeStyle, PullRequest};

use super::cleanup::prune_local;
use super::common;
use crate::args::{PrSelector, known_enum};
use crate::cmd::support::{self, BodyOpts};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Merge a pull request.

Select a merge style with -s, including fast-forward-only. --merge, --rebase,
and --squash are also accepted. If merging is refused, the server's reason is shown.

--match-head-commit merges only if the head is still the commit you reviewed.
--admin merges even where branch protection would refuse (it needs admin rights).
--disable-auto cancels a merge scheduled with --auto, and merges nothing.

-s manually-merged records a pull request whose change already reached the base
branch outside Gitea; --commit names the commit that landed it. The repository
must allow it first: gea raw repo edit --allow-manual-merge

  gea pr merge
  gea pr merge 42 --squash -d
  gea pr merge -s fast-forward-only
  gea pr merge --auto --squash
  gea pr merge 42 --disable-auto
  gea pr merge 42 --squash --match-head-commit 1a2b3c4 -F message.txt
  gea pr merge 42 -s manually-merged --commit \"$(git rev-parse origin/main)\"")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Merge style
    #[arg(short = 's', long, value_name = "STYLE", value_parser = known_enum::<MergeStyle>())]
    pub style: Option<MergeStyle>,

    /// Alias for `-s merge`
    #[arg(long, conflicts_with_all = ["style", "rebase", "squash", "rebase_merge", "fast_forward_only"])]
    pub merge: bool,
    /// Alias for `-s rebase`
    #[arg(long, conflicts_with_all = ["style", "squash", "rebase_merge", "fast_forward_only"])]
    pub rebase: bool,
    /// Alias for `-s squash`
    #[arg(long, conflicts_with_all = ["style", "rebase_merge", "fast_forward_only"])]
    pub squash: bool,
    /// Alias for `-s rebase-merge`
    #[arg(long, conflicts_with_all = ["style", "fast_forward_only"])]
    pub rebase_merge: bool,
    /// Alias for `-s fast-forward-only`
    #[arg(long, conflicts_with = "style")]
    pub fast_forward_only: bool,

    /// Merge as soon as every required check has passed
    #[arg(long)]
    pub auto: bool,

    /// Cancel a scheduled automatic merge instead of merging
    #[arg(long, conflicts_with_all = [
        "style", "merge", "rebase", "squash", "rebase_merge", "fast_forward_only", "auto",
        "delete_branch", "subject", "body", "body_file", "editor", "admin", "match_head_commit",
        "commit",
    ])]
    pub disable_auto: bool,

    /// Merge even if branch protection would refuse (needs admin rights)
    #[arg(long, conflicts_with = "auto")]
    pub admin: bool,

    /// Merge only if the pull request's head is still this commit
    #[arg(long, value_name = "SHA", value_parser = crate::args::refusing::<AbbrevSha>)]
    pub match_head_commit: Option<AbbrevSha>,

    /// Delete the head branch afterwards
    #[arg(short = 'd', long)]
    pub delete_branch: bool,

    /// Merge commit subject. There is no `-t`: that is the global `--template`
    #[arg(long, value_name = "TEXT")]
    pub subject: Option<String>,

    // The merge commit's body: `-b` text, `-F` file (`-` is stdin), or `-e` to write the
    // subject and body in the editor.
    #[command(flatten)]
    pub body: BodyOpts,

    /// The commit on the base branch that already contains this pull request's changes
    /// (required with -s manually-merged)
    #[arg(value_parser = crate::args::refusing::<AbbrevSha>, long, value_name = "SHA")]
    pub commit: Option<AbbrevSha>,
}

/// `-s manually-merged` with no `--commit`. `BASE` stands for the base branch, which is not
/// known before the pull request is read.
const NEEDS_COMMIT: &str = "-s manually-merged needs --commit: the commit on the base branch \
     that already contains the change; `git rev-parse origin/BASE` prints it";

/// What the merge request asks the server to do, resolved and checked before any request.
///
/// Three shapes. Two because Gitea's merge handler has two paths (`routers/api/v1/repo/pull.go`,
/// `MergePullRequest`): a real merge is checked, can be scheduled with `--auto`, and deletes the
/// head branch itself with `-d` (retargeting pull requests stacked on it first), while
/// `manually-merged` skips every check, records the pull request as merged by the commit in
/// `merge_commit_id`, and returns — before the auto-merge schedule and before the branch deletion
/// and its retargeting, reading neither the merge commit's subject nor its body (there is no merge
/// commit to write them on). The third, `--disable-auto`, is another route altogether: it cancels
/// a scheduled merge and merges nothing. So the commit lives only in the manual variant, and
/// "when", the message, `--admin`, `--match-head-commit` and `-d` only in the real merge:
/// "manually merged with no commit", "squash with a commit", "manually merged once checks pass",
/// "manually merged with a subject" and "manually merged, deleting the head" cannot be
/// represented past this point.
///
/// `C` is a commit as far as it is known: an [`AbbrevSha`] as typed, then a [`CommitSha`] after
/// [`Strategy::expand`]. Only a `Strategy<CommitSha>` can become a request body, so an
/// abbreviated id can never be sent — Gitea up to 1.26 refuses one (see [`CommitSha`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Strategy<C = CommitSha> {
    /// The server merges, with this style.
    Merge {
        style: MergeStyle,
        when: When,
        message: Message,
        delete_head: bool,
        /// `--admin`: merge past branch protection.
        admin: bool,
        /// `--match-head-commit`: merge only if the head is still this commit.
        head: Option<C>,
    },
    /// The change already landed on the base branch, in this commit; the server only records it.
    ManuallyMerged(C),
    /// `--disable-auto`: cancel a merge `--auto` scheduled.
    CancelAuto,
}

/// `--subject` and the body flags: the merge commit's message, when the server writes one.
///
/// The body is read once the runtime exists (a file, stdin, or the editor), so it starts out
/// `None` and [`run`] fills it in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Message {
    subject: Option<String>,
    body: Option<String>,
}

/// When the server merges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum When {
    Now,
    /// `--auto`: once every required check has passed.
    ChecksPass,
}

impl Strategy<AbbrevSha> {
    /// `-s` or its alias, `--commit`, `--auto`, `--admin`, `--match-head-commit`, `--subject`,
    /// the body and `--disable-auto` as one value — or a usage error naming the fix.
    ///
    /// `globals` are the `--host` and `-R` typed, which a refusal's printed command carries so it
    /// reaches the same repository: nothing else is known before the runtime exists.
    fn resolve(args: &Args, globals: &GlobalOpts) -> Result<Self> {
        if args.disable_auto {
            // clap refuses every other merge flag beside it.
            return Ok(Self::CancelAuto);
        }
        match style_of(args) {
            MergeStyle::ManuallyMerged => Self::manual(args, globals),
            style => Self::merge(args, style),
        }
    }

    /// `-s manually-merged`: a commit, and none of the flags only a real merge reads.
    fn manual(args: &Args, globals: &GlobalOpts) -> Result<Self> {
        let refused = if args.auto {
            Some(
                "--auto does not apply to -s manually-merged: the change is already on the base \
                 branch, so there is nothing to wait for; drop --auto"
                    .to_owned(),
            )
        } else if args.subject.is_some() || args.body.given() {
            Some(
                "--subject and the body flags do not apply to -s manually-merged: Gitea writes \
                 no merge commit for it, so there is no message to set; drop them"
                    .to_owned(),
            )
        } else if args.delete_branch {
            // gea does not delete the branch in Gitea's place: the server's own deletion also
            // retargets pull requests stacked on the head branch, and deleting it any other way
            // closes them.
            Some(format!(
                "-d does not apply to -s manually-merged: Gitea deletes no branch on that \
                 path, and deleting it from here would close any pull request based on it; \
                 drop -d, retarget those, then delete the head yourself with \
                 `git push origin --delete BRANCH` or `{}`",
                delete_head(globals)
            ))
        } else if args.admin || args.match_head_commit.is_some() {
            Some(
                "--admin and --match-head-commit do not apply to -s manually-merged: Gitea \
                 checks nothing on that path; drop them"
                    .to_owned(),
            )
        } else {
            None
        };
        if let Some(why) = refused {
            return Err(support::usage(why));
        }
        match &args.commit {
            Some(commit) => Ok(Self::ManuallyMerged(commit.clone())),
            None => Err(support::usage(NEEDS_COMMIT)),
        }
    }

    /// Any other style: the server merges.
    fn merge(args: &Args, style: MergeStyle) -> Result<Self> {
        if args.commit.is_some() {
            return Err(support::usage(format!(
                "--commit only applies to -s manually-merged, not -s {style}; drop --commit to \
                 merge with {style}"
            )));
        }
        if !writes_merge_commit(&style) && (args.subject.is_some() || args.body.given()) {
            return Err(support::usage(format!(
                "--subject and the body flags do not apply to -s {style}: it writes no merge \
                 commit, so there is no message to set; drop them, or use -s merge, \
                 -s rebase-merge or -s squash"
            )));
        }
        Ok(Self::Merge {
            style,
            when: if args.auto { When::ChecksPass } else { When::Now },
            message: Message { subject: args.subject.clone(), body: None },
            delete_head: args.delete_branch,
            admin: args.admin,
            head: args.match_head_commit.clone(),
        })
    }

    /// Replace each typed commit with the full id it names: `--commit` in `slug`, through the
    /// server; `--match-head-commit` against `pr`'s head, which is already known.
    async fn expand(
        self,
        api: &gitea_client::Api,
        slug: &RepoSlug,
        pr: &PullRequest,
    ) -> Result<Strategy> {
        match self {
            Self::Merge { style, when, message, delete_head, admin, head } => {
                let head = head.map(|typed| still_the_head(pr, &typed)).transpose()?;
                Ok(Strategy::Merge { style, when, message, delete_head, admin, head })
            }
            Self::ManuallyMerged(typed) => {
                Ok(Strategy::ManuallyMerged(full_commit(api, slug, &typed).await?))
            }
            Self::CancelAuto => Ok(Strategy::CancelAuto),
        }
    }
}

/// Whether `style` writes a commit whose message `--subject` and the body flags set: a rebase
/// and a fast-forward only move the base branch, and a manual merge records one already made.
fn writes_merge_commit(style: &MergeStyle) -> bool {
    // `MergeStyle` is open (`#[non_exhaustive]`), so a style this build does not know counts as
    // writing one: the server decides what it does with the message.
    !matches!(style, MergeStyle::Rebase | MergeStyle::FastForwardOnly | MergeStyle::ManuallyMerged)
}

/// `--match-head-commit`: the pull request's head, when it starts with what was typed; refused
/// before the merge request otherwise. The server checks `head_commit_id` again when the merge
/// runs, which closes the window between this read and the merge.
fn still_the_head(pr: &PullRequest, typed: &AbbrevSha) -> Result<CommitSha> {
    let head = pr.head.as_ref().and_then(|h| h.sha.parse::<CommitSha>().ok());
    let said = match head {
        Some(head) if typed.is_prefix_of(&head) => return Ok(head),
        Some(head) => format!(
            "the head of #{} is now {}, not {typed}; review the new commits, then merge with \
             --match-head-commit {}",
            pr.number,
            head.short(),
            head.short()
        ),
        // Nothing to compare with, and no commit to name for a retry.
        None => format!(
            "the head of #{} could not be read, so it cannot be checked against {typed}; nothing \
             was merged",
            pr.number
        ),
    };
    Err(Error::new(ErrorKind::StateConflict {
        resource: Some(format!("pull request {}", pr.number)),
        state: None,
        server_message: said,
    }))
}

/// The full id of `typed` in `slug`, asked of the server through
/// [`support::resolve::expand_sha`], with no local checkout: what is recorded is what the server
/// has, so the server is the one asked, and the lookup also confirms the commit exists there
/// before anything is recorded.
///
/// Every time, even for 40 digits: in a SHA-256 repository 40 digits are an abbreviation.
/// `expand_sha` refuses an answer that does not start with what was typed (a branch or tag named
/// `abc1234` would otherwise stand in for the commit); this names each refusal for `--commit`.
async fn full_commit(
    api: &gitea_client::Api,
    slug: &RepoSlug,
    typed: &AbbrevSha,
) -> Result<CommitSha> {
    let err = match support::resolve::expand_sha(None, api, slug, typed).await {
        Ok(full) => return Ok(full),
        Err(err) => err,
    };
    if err.ctx.status == Some(404) {
        return Err(support::usage(format!(
            "--commit {typed} is not a commit in {slug}; push it first, or pass the full id from \
             `{}`",
            support::git_hint(&["rev-parse", typed.as_str()])
        )));
    }
    // Gitea answers an abbreviation that matches several objects with an internal error rather
    // than a 404, so that is the likely cause; more digits settle it either way. Only a 500, and
    // only for an abbreviation (a full SHA-1 id cannot be ambiguous): a 502, 503 or 504, or a 500
    // on a full id, is the server failing, and keeps its own error and exit code.
    if err.ctx.status == Some(500) && typed.as_str().len() < FULL_SHA1 {
        return Err(support::usage(format!(
            "{slug} could not resolve --commit {typed}, which may match more than one commit; \
             pass the full id from `{}`",
            support::git_hint(&["rev-parse", typed.as_str()])
        )));
    }
    if err.answered_not_found() {
        return Err(support::usage(format!(
            "--commit {typed} resolved to something in {slug} that is not a commit starting with \
             {typed} (a branch or tag of that name?); pass the full id from `git rev-parse`"
        )));
    }
    Err(err)
}

/// Hex digits in a full SHA-1 id; anything shorter is an abbreviation.
const FULL_SHA1: usize = 40;

/// The request body for a merge the server performs or records; `None` for `--disable-auto`,
/// which is not a merge request at all.
///
/// A manual merge sends only `do` and `merge_commit_id`: Gitea's manual path reads nothing else.
fn merge_body(strategy: &Strategy) -> Option<MergePullRequestOption> {
    match strategy {
        Strategy::Merge { style, when, message, delete_head, admin, head } => {
            Some(MergePullRequestOption {
                r#do: style.clone(),
                merge_title_field: message.subject.clone(),
                merge_message_field: message.body.clone(),
                delete_branch_after_merge: Some(*delete_head),
                merge_when_checks_succeed: Some(*when == When::ChecksPass),
                force_merge: admin.then_some(true),
                head_commit_id: head.as_ref().map(ToString::to_string),
                ..MergePullRequestOption::default()
            })
        }
        Strategy::ManuallyMerged(commit) => Some(MergePullRequestOption {
            r#do: MergeStyle::ManuallyMerged,
            merge_commit_id: Some(commit.to_string()),
            ..MergePullRequestOption::default()
        }),
        Strategy::CancelAuto => None,
    }
}

/// `gea api -X DELETE 'repos/{owner}/{repo}/branches/BRANCH'`, with the `--host` and `-R` typed:
/// `gea api` fills in `{owner}` and `{repo}` from the repository the command resolves, which
/// those flags make the one this merge was asked about.
fn delete_head(globals: &GlobalOpts) -> gitea_core::error::render::Command {
    support::Reach::of(globals)
        .typed("api -X DELETE")
        .operand("repos/{owner}/{repo}/branches/BRANCH")
}

/// The merge the flags ask for, resolved before the runtime exists, so a contradiction is refused
/// without a credential lookup or a request.
pub struct Requested(Strategy<AbbrevSha>);

impl Requested {
    /// Resolve the flags into one strategy, or a usage error naming the fix.
    pub fn check(args: &Args, globals: &GlobalOpts) -> Result<Self> {
        Strategy::resolve(args, globals).map(Self)
    }
}

pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    Requested(strategy): Requested,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let number = found.pr.number;
    // Before the merge request: an unknown or ambiguous id, or a head that moved, is refused
    // with nothing recorded.
    let mut strategy = strategy.expand(&api, &found.slug, &found.pr).await?;
    match &mut strategy {
        Strategy::CancelAuto => {
            cancel_auto(&api, &found, rt.host()).await?;
            support::note(rt.term(), &format!("Cancelled the automatic merge of #{number}"));
            return Ok(());
        }
        Strategy::ManuallyMerged(commit) => rt.trace(&format!("merge_commit_id {commit}")),
        Strategy::Merge { style, message, .. } => {
            // Said before the request, because the server's refusal for a draft is technically
            // correct and completely unhelpful ("Not mergeable") when the cause is a `WIP:`
            // prefix the user forgot about. Not for a manual merge: Gitea skips every check on
            // that path, the draft one included, so there is no refusal to explain. With `-e`
            // it is a refusal instead: the editor would cover the note, and the message
            // written in it would be for a merge the server refuses.
            if found.pr.draft && args.body.editor {
                return Err(Error::new(ErrorKind::StateConflict {
                    resource: Some(format!("pull request #{number}")),
                    state: Some("a draft".to_owned()),
                    server_message: format!(
                        "Gitea will not merge a draft; mark it ready with `{}`, then run the \
                         merge again",
                        found.command(rt.host(), &format!("pr ready {number}"))
                    ),
                }));
            }
            if found.pr.draft {
                support::note(
                    rt.term(),
                    &format!(
                        "#{number} is a draft ({}). Mark it ready with `{}` before merging.",
                        crate::output::table::defang_quoted_prose(&found.pr.title),
                        found.command(rt.host(), &format!("pr ready {number}"))
                    ),
                );
            }
            *message = read_message(rt, args, &found.pr, style)?;
        }
    }
    if let Some(body) = merge_body(&strategy) {
        let merged = api
            .repo()
            .merge_pull_request(&found.slug.owner, &found.slug.name, found.index(), &body)
            .await;
        match (merged, &strategy) {
            (Ok(_), _) => {}
            (Err(err), Strategy::ManuallyMerged(commit)) => {
                let base = found.pr.base.as_ref().map_or("", |b| b.r#ref.as_str());
                let remote = crate::cmd::repo::remote_for(rt, &found.slug).ok().flatten();
                let place = BaseBranch { slug: &found.slug, name: base, remote: remote.as_deref() };
                return Err(explain_manual_refusal(err, commit, &place));
            }
            // `--auto` that failed may have been scheduled all the same: what it says about that
            // is kept, never replaced by a reading of the dependencies.
            (Err(err), Strategy::Merge { when: When::ChecksPass, .. }) => {
                return Err(maybe_scheduled(err, &found, rt.host()));
            }
            (Err(err), _) => return Err(blocked_by_dependencies(&api, &found, err).await),
        }
    }
    report(rt, &found, &strategy);
    Ok(())
}

/// A merge refused with a bare 500, as Gitea answers one blocked by an open dependency (its
/// `ErrDependenciesLeft` reaches the API as an internal error, whose message only an admin
/// sees): when the pull request has open dependencies, the refusal names them. Any other error,
/// or one the dependencies cannot be read for, is returned as it came.
async fn blocked_by_dependencies(
    api: &gitea_client::Api,
    found: &common::Found,
    err: Error,
) -> Error {
    use futures::TryStreamExt;
    if !matches!(err.kind(), ErrorKind::ServerError { status: 500, .. }) {
        return err;
    }
    let index = found.pr.number.to_string();
    let q = gitea_client::query::IssueListIssueDependenciesQuery::default();
    let Ok(deps) = api
        .issue()
        .list_issue_dependencies(&found.slug.owner, &found.slug.name, &index, &q)
        .try_collect::<Vec<_>>()
        .await
    else {
        return err;
    };
    let open: Vec<String> = deps
        .iter()
        .filter(|d| d.state == gitea_model::StateType::Open)
        .map(|d| match d.repository.as_ref().map(|r| r.full_name.as_str()) {
            Some(repo) if !found.slug.is_full_name(repo) => format!("{repo}#{}", d.number),
            _ => format!("#{}", d.number),
        })
        .collect();
    if open.is_empty() {
        return err;
    }
    Error::new(ErrorKind::StateConflict {
        resource: Some(format!("pull request #{}", found.pr.number)),
        state: Some("blocked by open dependencies".to_owned()),
        server_message: crate::output::table::defang_line(&format!(
            "#{} depends on {}, which {} still open; Gitea merges it only once {} closed or \
             merged",
            found.pr.number,
            open.join(", "),
            if open.len() == 1 { "is" } else { "are" },
            if open.len() == 1 { "that is" } else { "they are" },
        )),
    })
}

/// `--auto` that failed where the server may have scheduled the merge before the failure (the
/// answer lost, a timeout once connected, a server error after the request): gea cannot tell, so
/// the error says how to look, and how to cancel a merge that should not happen. Not for a
/// request that never left.
fn maybe_scheduled(err: Error, found: &common::Found, host: &HostKey) -> Error {
    // A request that never left scheduled nothing: a name that did not resolve, a connection,
    // a TLS handshake or a proxy that never opened, a timeout while connecting.
    let never_left = err.ctx.unsent
        || matches!(
            err.kind(),
            ErrorKind::Dns { .. }
                | ErrorKind::Connect { .. }
                | ErrorKind::Tls { .. }
                | ErrorKind::TlsElsewhere { .. }
                | ErrorKind::Proxy { .. }
                | ErrorKind::Timeout { phase: gitea_core::error::Phase::Connect, .. }
        );
    if never_left || !matches!(err.exit_code(), 6 | 7) {
        return err;
    }
    let n = found.pr.number;
    let view = found.command(host, &format!("pr view {n}"));
    let cancel = found.command(host, &format!("pr merge {n} --disable-auto"));
    err.with_hint(format!(
        "the server may have scheduled the merge before this failed; `{view}` shows whether it \
         did, and `{cancel}` cancels it"
    ))
}

/// The base branch a manual merge's commit has to be on, and the checkout's remote for its
/// repository, when gea found one.
struct BaseBranch<'a> {
    slug: &'a RepoSlug,
    name: &'a str,
    remote: Option<&'a str>,
}

/// A manual merge refused because the base branch does not hold `commit`, said as that; any
/// other refusal as it came.
///
/// Gitea checks the commit is on the base branch (`services/pull/merge.go`, `MergedManually`).
/// Gitea 28 says so: a 400 "commit not found in base branch", which gea would otherwise report as
/// a rejected field. Up to 1.26 it answers a 409 whose body is `{}` — its handler encodes the
/// bare Go error ("Wrong commit ID") as JSON, which has no fields — so that diagnosis is
/// inferred, said to be, and attached as a hint to the conflict, which keeps its exit code. Only
/// the stated 400 becomes a usage error, exit 2, like an id that is not a commit at all
/// ([`full_commit`]).
fn explain_manual_refusal(err: Error, commit: &CommitSha, base: &BaseBranch<'_>) -> Error {
    let slug = base.slug;
    // An unknown base is named as what it is, and gets no `rev-parse`: a placeholder in a
    // command would be pasted as written.
    let (on, to) = match base.name {
        "" => ("the base branch".to_owned(), "the base branch".to_owned()),
        name => (format!("{name}, the base branch"), name.to_owned()),
    };
    let fix = match (base.remote, base.name) {
        (Some(remote), name) if !name.is_empty() => format!(
            "push the merge to {to} first, or pass the commit that did reach it (`{}`)",
            support::git_hint(&["rev-parse", &format!("{remote}/{name}")])
        ),
        _ => format!("push the merge to {to} first, or pass the commit that did reach it"),
    };
    let rule = "a manual merge is recorded only by a commit the base branch already holds";
    match (err.ctx.status, err.kind()) {
        // The classifier relays a body with no message as it came: `{}`. A guess at the cause,
        // so the conflict stays what it was, exit code included, with the guess as its hint.
        (Some(409), ErrorKind::Conflict { server_message })
            if matches!(server_message.trim(), "" | "{}") =>
        {
            err.with_hint(format!(
                "{slug} gave no reason (HTTP 409). The likely cause is that --commit {commit} is \
                 not on {on}: {rule}. {}",
                capitalised(&fix)
            ))
        }
        // Stated by the server: the commit the user typed is the fault, a usage error.
        (Some(400), ErrorKind::Validation { server_message: Some(m), .. })
            if m.contains("not found in base branch") =>
        {
            support::usage(format!(
                "--commit {commit} is not on {on} in {slug} (HTTP 400: {}). \
                 A manual merge is recorded only by a commit the base branch already holds: {fix}",
                m.trim()
            ))
        }
        _ => err,
    }
}

/// `s` with its first letter in upper case.
fn capitalised(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

/// `DELETE /repos/{owner}/{repo}/pulls/{index}/merge`.
///
/// The pull request was just read, so a 404 here means nothing was scheduled. The classifier
/// would call it a missing repository (a bare 404 under `/repos/{owner}/{repo}` is one), so it is
/// said as what it is: the pull request is not in the state the command needs, exit 1.
async fn cancel_auto(api: &gitea_client::Api, found: &common::Found, host: &HostKey) -> Result<()> {
    let number = found.pr.number;
    match api
        .repo()
        .cancel_scheduled_auto_merge(&found.slug.owner, &found.slug.name, found.index())
        .await
    {
        Err(e) if e.answered_not_found() => Err(Error::new(ErrorKind::StateConflict {
            resource: Some(format!("pull request {number}")),
            state: Some("not scheduled to merge".to_owned()),
            server_message: format!("no automatic merge is scheduled for #{number}"),
        })
        .with_hint(format!(
            "`{}` schedules one",
            found.command(host, &format!("pr merge {number} --auto"))
        ))),
        other => other,
    }
}

/// `--subject` and the merge commit's body from `-b`, `-F` or `-e`. The editor opens on the
/// subject Gitea would write by default for this style (or `--subject`), and its first line
/// becomes the subject.
fn read_message(
    rt: &Runtime,
    args: &Args,
    pr: &PullRequest,
    style: &MergeStyle,
) -> Result<Message> {
    let seed = match &args.subject {
        Some(subject) => subject.clone(),
        None => default_subject(pr, style),
    };
    let read = args.body.resolve(rt, &support::editor_seed(&seed, ""))?;
    if args.body.editor {
        return edited_message(read, args.subject.as_ref(), &seed);
    }
    Ok(message_from(read, args.subject.as_ref()))
}

/// What `-e` left in the buffer, opened on `seed`. Emptied, it cancels the merge: that is how an
/// editor says "never mind". A first line left as gea's default seed (no `--subject` typed)
/// sends no subject, so Gitea writes its own, a repository's merge message template included,
/// which the seed cannot reproduce.
fn edited_message(
    read: support::TitleBody,
    subject: Option<&String>,
    seed: &str,
) -> Result<Message> {
    if read.title.is_none() && read.body.as_deref().is_none_or(|b| b.trim().is_empty()) {
        return Err(Error::new(ErrorKind::Cancelled));
    }
    let untouched = subject.is_none() && read.title.as_deref().map(str::trim) == Some(seed.trim());
    let message = message_from(read, subject);
    Ok(if untouched { Message { subject: None, ..message } } else { message })
}

/// The editor's first line is the subject, over `--subject`; `-b` and `-F` give a body only.
fn message_from(read: support::TitleBody, subject: Option<&String>) -> Message {
    Message { subject: read.title.or_else(|| subject.cloned()), body: read.body }
}

/// The subject Gitea writes when none is given and the repository has no merge message
/// template: `<title> (#N)` for a squash, and its `Merge pull request` line for every other
/// style. A fork's head is named as Gitea's `GetDefaultMergeMessage` names it: by the head
/// repository's full name, `owner/repo:branch` (`HeadRepo.FullName()`, not the head user's
/// login), and `<deleted>:branch` once that repository is gone, which the API shows as a head
/// with no repository and a `repo_id` of -1.
fn default_subject(pr: &PullRequest, style: &MergeStyle) -> String {
    let branch = |side: Option<&gitea_model::PrBranchInfo>| {
        side.map_or_else(String::new, |b| b.r#ref.clone())
    };
    if *style == MergeStyle::Squash {
        // raw on purpose: the merge commit's title, sent to the server
        return format!("{} (#{})", pr.title, pr.number);
    }
    let repo = |side: Option<&gitea_model::PrBranchInfo>| {
        side.and_then(|b| b.repo.as_ref()).map(|r| r.full_name.clone()).filter(|n| !n.is_empty())
    };
    let head = match (repo(pr.head.as_ref()), repo(pr.base.as_ref())) {
        (Some(head), Some(base)) if head != base => format!("{head}:{}", branch(pr.head.as_ref())),
        (None, _) if pr.head.as_ref().is_some_and(|h| h.repo_id == -1) => {
            format!("<deleted>:{}", branch(pr.head.as_ref()))
        }
        _ => branch(pr.head.as_ref()),
    };
    // raw on purpose: the merge commit's message, sent to the server
    format!(
        "Merge pull request '{}' (#{}) from {head} into {}",
        pr.title,
        pr.number,
        branch(pr.base.as_ref())
    )
}

/// What happened, on stderr; and after a merge with `-d`, the local branch tidied too.
fn report(rt: &Runtime, found: &common::Found, strategy: &Strategy) {
    let number = found.pr.number;
    match strategy {
        Strategy::Merge { style, when: When::ChecksPass, .. } => support::note(
            rt.term(),
            &format!("#{number} will be merged with {style} once its checks pass"),
        ),
        Strategy::Merge { style, when: When::Now, delete_head, .. } => {
            support::note(rt.term(), &format!("Merged #{number} with {style}"));
            if *delete_head {
                let remote = crate::cmd::repo::remote_for(rt, &found.slug).ok().flatten();
                prune_local(rt.git(), rt.term(), found, remote.as_deref());
            }
        }
        Strategy::ManuallyMerged(commit) => {
            support::note(rt.term(), &format!("Marked #{number} as merged by {commit}"));
        }
        // Said by `run`, which returns before the merge request.
        Strategy::CancelAuto => {}
    }
}

/// `-s`, or whichever alias was given, or `merge`.
///
/// `do` is a required field of the merge request, so something has to be sent; `merge` is the
/// value the API itself documents as the default.
pub(crate) fn style_of(args: &Args) -> MergeStyle {
    if let Some(style) = &args.style {
        return style.clone();
    }
    [
        (args.merge, MergeStyle::Merge),
        (args.rebase, MergeStyle::Rebase),
        (args.squash, MergeStyle::Squash),
        (args.rebase_merge, MergeStyle::RebaseMerge),
        (args.fast_forward_only, MergeStyle::FastForwardOnly),
    ]
    .into_iter()
    .find_map(|(given, style)| given.then_some(style))
    // `merge` is Gitea's own default for the field, and `MergeStyle::default()` says so.
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    /// Bug this prevents: `origin/<base>` in a hint, which a shell reads as a redirect.
    #[test]
    fn the_missing_commit_hint_pastes() {
        crate::cmd::support::testing::assert_pasteable(super::NEEDS_COMMIT);
    }

    use super::super::cleanup::head_commit_available;
    use std::sync::Arc;

    use gitea_core::ErrorKind;
    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;
    use support::testing;

    use super::*;

    fn args(words: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        <Harness as clap::Parser>::try_parse_from(words)
            .unwrap_or_else(|e| panic!("{words:?}: {e}"))
            .args
    }

    /// Bug this prevents: `--squash` being accepted and ignored, so a repository's history gains a
    /// merge commit somebody explicitly asked not to have.
    #[test]
    fn the_gh_shaped_aliases_all_map_onto_the_style_enum() {
        assert_eq!(style_of(&args(&["gea", "--squash"])), MergeStyle::Squash);
        assert_eq!(style_of(&args(&["gea", "--rebase"])), MergeStyle::Rebase);
        assert_eq!(style_of(&args(&["gea", "--merge"])), MergeStyle::Merge);
        assert_eq!(style_of(&args(&["gea", "--rebase-merge"])), MergeStyle::RebaseMerge);
        assert_eq!(style_of(&args(&["gea", "--fast-forward-only"])), MergeStyle::FastForwardOnly);
        // `-s` and the aliases agree, and `-s` wins when it is the one given.
        assert_eq!(style_of(&args(&["gea", "-s", "squash"])), MergeStyle::Squash);
        assert_eq!(style_of(&args(&["gea"])), MergeStyle::Merge);
    }

    /// Two styles at once is a contradiction, and picking one silently would produce a history the
    /// user did not ask for.
    #[test]
    fn two_styles_at_once_are_refused() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        for words in [
            &["gea", "--squash", "--rebase"][..],
            &["gea", "--merge", "--squash"][..],
            &["gea", "-s", "squash", "--rebase"][..],
            &["gea", "--fast-forward-only", "--merge"][..],
        ] {
            assert!(<Harness as clap::Parser>::try_parse_from(words).is_err(), "{words:?}");
        }
    }

    /// Every style the API knows must be accepted by `-s`, or a spec bump leaves a value reachable
    /// through `gea raw` and not through here.
    #[test]
    fn every_style_the_api_knows_is_accepted() {
        for style in MergeStyle::KNOWN {
            assert_eq!(style_of(&args(&["gea", "-s", style])).as_str(), *style);
        }
        assert!(MergeStyle::KNOWN.contains(&"fast-forward-only"), "the one gh does not have");
    }

    /// **The headline test of this module.** `tea` answers every refusal with `failed to merge PR,
    /// is it still open?`, discarding the actual reason. Gitea sends that reason in the body of
    /// a **405**, so this goes through the real request path — typed client, real classifier —
    /// and asserts the server's words reach the rendered error.
    ///
    /// This used to be a unit test of a local helper that read the 405 body itself, because the
    /// classifier mapped every 405 to `RouteNotFound`, which has nowhere to put a message. The
    /// classifier now splits on the body, so the helper is gone and the property is asserted where
    /// it actually has to hold.
    #[tokio::test]
    async fn a_refused_merge_carries_the_servers_own_reason() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/42/merge",
            Canned::json(405, r#"{"message":"Please rebase your branch onto main first"}"#),
        ));
        let err = testing::api_at(testing::EXAMPLE, t)
            .repo()
            .merge_pull_request("them", "proj", 42, &MergePullRequestOption::default())
            .await
            .expect_err("a 405 is a refusal");

        let rendered =
            gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(rendered.contains("Please rebase your branch onto main first"), "{rendered}");
        // ...and it names what was refused, which `RouteNotFound` could not.
        assert!(rendered.contains("pull request 42"), "{rendered}");
        // Not a usage error: the user typed nothing wrong.
        assert_eq!(err.exit_code(), 1);
        assert!(matches!(err.kind(), ErrorKind::StateConflict { .. }), "{:?}", err.kind());
    }

    /// The other half of the split, and the reason the 405 arm is not simply "always a refusal":
    /// a 405 whose body is an HTML page from a reverse proxy carries no reason to relay, and
    /// really does mean this instance has no such route. Reporting it as a merge refusal would
    /// invent a cause.
    #[tokio::test]
    async fn a_405_with_no_message_is_reported_as_a_missing_route() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/42/merge",
            Canned::new(405)
                .with_header("content-type", "text/html")
                .with_body("<html>405 Not Allowed</html>"),
        ));
        let err = testing::api_at(testing::EXAMPLE, t)
            .repo()
            .merge_pull_request("them", "proj", 42, &MergePullRequestOption::default())
            .await
            .expect_err("a 405 is not a success");
        assert!(matches!(err.kind(), ErrorKind::RouteNotFound { .. }), "{:?}", err.kind());
    }

    /// `--auto` and `-d` are independent, and both have to reach the wire under their Gitea
    /// names — which are neither of the flag names.
    #[test]
    fn auto_and_delete_branch_use_the_apis_field_names() {
        let body = MergePullRequestOption {
            r#do: MergeStyle::Squash,
            delete_branch_after_merge: Some(true),
            merge_when_checks_succeed: Some(true),
            ..MergePullRequestOption::default()
        };
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["do"], "squash", "Gitea spells it `do`, where Forgejo spells it `Do`");
        assert_eq!(json["delete_branch_after_merge"], true);
        assert_eq!(json["merge_when_checks_succeed"], true);
    }

    #[test]
    fn a_subject_and_body_reach_the_merge_commit_fields() {
        let body = MergePullRequestOption {
            merge_title_field: Some("Merge the thing".to_owned()),
            merge_message_field: Some("because".to_owned()),
            ..MergePullRequestOption::default()
        };
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["merge_title_field"], "Merge the thing");
        assert_eq!(json["merge_message_field"], "because");
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    /// `Strategy::resolve` then, for a full `--commit` or `--match-head-commit`, the expansion
    /// that needs no request.
    fn resolved(a: &Args) -> Strategy {
        let full = |typed: AbbrevSha| -> CommitSha {
            typed.as_str().parse().expect("tests pass a full id here")
        };
        match Strategy::resolve(a, &GlobalOpts::default()).expect("valid") {
            Strategy::Merge { style, when, message, delete_head, admin, head } => {
                Strategy::Merge { style, when, message, delete_head, admin, head: head.map(full) }
            }
            Strategy::ManuallyMerged(typed) => Strategy::ManuallyMerged(full(typed)),
            Strategy::CancelAuto => Strategy::CancelAuto,
        }
    }

    /// Bug this prevents: `-s manually-merged` reaching the server with no `merge_commit_id`,
    /// which Gitea refuses — the style was unusable from `gea`.
    #[tokio::test]
    async fn manually_merged_sends_merge_commit_id() {
        let strategy = resolved(&args(&["gea", "7", "-s", "manually-merged", "--commit", SHA]));
        assert_eq!(strategy, Strategy::ManuallyMerged(SHA.parse().expect("a full sha")));

        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/7/merge",
            testing::empty(),
        ));
        testing::api_at(testing::EXAMPLE, t.clone())
            .repo()
            .merge_pull_request("them", "proj", 7, &merge_body(&strategy).expect("a merge"))
            .await
            .expect("the canned merge succeeds");
        let sent = testing::body(&t, "POST", "/api/v1/repos/them/proj/pulls/7/merge");
        assert_eq!(sent["do"], "manually-merged");
        assert_eq!(sent["merge_commit_id"], SHA);
    }

    /// The error a manual merge by [`SHA`] into `main` gets from a server answering `canned`.
    async fn manual_refusal(canned: Canned) -> Error {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/7/merge",
            canned,
        ));
        let commit: CommitSha = SHA.parse().expect("a full sha");
        let body = merge_body(&Strategy::ManuallyMerged(commit.clone())).expect("a merge");
        let err = testing::api_at(testing::EXAMPLE, t)
            .repo()
            .merge_pull_request("them", "proj", 7, &body)
            .await
            .expect_err("refused");
        let slug: RepoSlug = "them/proj".parse().expect("a slug");
        let base = BaseBranch { slug: &slug, name: "main", remote: Some("upstream") };
        explain_manual_refusal(err, &commit, &base)
    }

    /// Bug this prevents: a manual merge by a commit the base branch does not hold, reported as
    /// a conflict with no reason at all. Gitea up to 1.26 answers it with a 409 whose body is
    /// `{}` (its handler encodes a bare Go error, "Wrong commit ID", as JSON); Gitea 28 with a 400
    /// saying "commit not found in base branch". Both now say which commit, which branch, and
    /// how to find the right one.
    #[tokio::test]
    async fn a_manual_merge_by_a_commit_off_the_base_branch_says_so() {
        // An empty 409 is a guess at the cause, so it keeps the conflict's own exit code; the
        // 400 states it, and the commit the user typed is the fault: a usage error, exit 2.
        let conflict =
            gitea_core::Error::new(ErrorKind::Conflict { server_message: String::new() });
        for (canned, exit) in [
            (Canned::json(409, "{}"), conflict.exit_code()),
            (
                Canned::json(
                    400,
                    r#"{"message":"commit not found in base branch","url":"https://x/api/swagger"}"#,
                ),
                2,
            ),
        ] {
            let err = manual_refusal(canned).await;
            let rendered =
                gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
            assert!(rendered.contains(&format!("{SHA} is not on main")), "{rendered}");
            assert!(rendered.contains("git rev-parse upstream/main"), "{rendered}");
            assert_eq!(err.exit_code(), exit, "{rendered}");
        }
        assert_ne!(conflict.exit_code(), 2, "the two cases are told apart");
    }

    /// An empty 409 says nothing, so the diagnosis is offered as the likely one, with the
    /// status; Gitea 28's 400 states it, and its words are kept.
    #[tokio::test]
    async fn an_inferred_diagnosis_says_so_and_a_stated_one_keeps_the_servers_words() {
        let render = |e: &Error| {
            gitea_core::error::render::render(e, gitea_core::error::render::Color::Never)
        };
        let inferred = render(&manual_refusal(Canned::json(409, "{}")).await);
        assert!(inferred.contains("HTTP 409"), "{inferred}");
        assert!(inferred.contains("likely cause"), "{inferred}");
        let stated = render(
            &manual_refusal(Canned::json(400, r#"{"message":"commit not found in base branch"}"#))
                .await,
        );
        assert!(stated.contains("HTTP 400: commit not found in base branch"), "{stated}");
        assert!(!stated.contains("likely"), "{stated}");
    }

    /// Bug this prevents: the hint naming `origin` when the base repository is reached through
    /// another remote, or through none. With no remote found it names none.
    #[tokio::test]
    async fn the_hint_names_the_remote_gea_found_or_none() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/7/merge",
            Canned::json(409, "{}"),
        ));
        let commit: CommitSha = SHA.parse().expect("a full sha");
        let body = merge_body(&Strategy::ManuallyMerged(commit.clone())).expect("a merge");
        let err = testing::api_at(testing::EXAMPLE, t)
            .repo()
            .merge_pull_request("them", "proj", 7, &body)
            .await
            .expect_err("refused");
        let slug: RepoSlug = "them/proj".parse().expect("a slug");
        let base = BaseBranch { slug: &slug, name: "main", remote: None };
        let said = gitea_core::error::render::render(
            &explain_manual_refusal(err, &commit, &base),
            gitea_core::error::render::Color::Never,
        );
        assert!(!said.contains("rev-parse"), "{said}");
        assert!(!said.contains("origin/"), "{said}");
        assert!(said.contains("Push the merge to main first"), "{said}");
    }

    /// Bug this prevents: an unknown base branch printed as `BASE`, in a `git rev-parse
    /// origin/BASE` that would be pasted as written.
    #[tokio::test]
    async fn an_unknown_base_gets_no_command() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/pulls/7/merge",
            Canned::json(400, r#"{"message":"commit not found in base branch"}"#),
        ));
        let commit: CommitSha = SHA.parse().expect("a full sha");
        let body = merge_body(&Strategy::ManuallyMerged(commit.clone())).expect("a merge");
        let err = testing::api_at(testing::EXAMPLE, t)
            .repo()
            .merge_pull_request("them", "proj", 7, &body)
            .await
            .expect_err("refused");
        let slug: RepoSlug = "them/proj".parse().expect("a slug");
        let base = BaseBranch { slug: &slug, name: "", remote: Some("origin") };
        let said = gitea_core::error::render::render(
            &explain_manual_refusal(err, &commit, &base),
            gitea_core::error::render::Color::Never,
        );
        assert!(!said.contains("rev-parse"), "{said}");
        assert!(!said.contains("BASE"), "{said}");
        assert!(said.contains(&format!("{SHA} is not on the base branch")), "{said}");
    }

    /// Any other refusal keeps the server's own words.
    #[tokio::test]
    async fn another_manual_merge_refusal_is_left_as_the_server_said() {
        let err = manual_refusal(Canned::json(
            405,
            r#"{"message":"merge strategy is not allowed or is invalid"}"#,
        ))
        .await;
        let rendered =
            gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(rendered.contains("merge strategy is not allowed"), "{rendered}");
        assert!(!rendered.contains("is not on main"), "{rendered}");
    }

    const MERGE: &str = "/api/v1/repos/acme/r/pulls/5/merge";

    /// `gea pr merge 5 -R acme/r <extra>`, run whole, against a server whose merge route
    /// answers `reply`.
    fn merge_answering(reply: Canned, extra: &[&str]) -> (Result<()>, Arc<FakeTransport>) {
        let pr = r#"{"number":5,"title":"t","state":"open","mergeable":true,
            "html_url":"https://forge.test/acme/r/pulls/5",
            "head":{"ref":"feature","sha":"0123456789abcdef0123456789abcdef01234567"},
            "base":{"ref":"main"}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/acme/r/pulls/5",
            Canned::json(200, pr),
        );
        let fake = Arc::new(testing::on(fake, "POST", MERGE, reply));
        let mut argv = vec!["pr", "merge", "5", "-R", "acme/r"];
        argv.extend_from_slice(extra);
        (testing::run_argv(&argv, fake.clone(), testing::checkout), fake)
    }

    /// Bug this prevents: `pr merge --auto` whose answer was lost (a server error, a timeout)
    /// failing with no word of the merge the server may have scheduled before it; nothing in gea
    /// could clear it up afterwards. The error says how to look, and how to cancel it.
    #[test]
    fn an_auto_merge_that_may_have_been_scheduled_says_how_to_cancel_it() {
        let (result, _) = merge_answering(Canned::json(502, r#"{"message":""}"#), &["--auto"]);
        let err = result.expect_err("a server error");
        let hint = err.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("may have scheduled the merge"), "{hint}");
        assert!(
            hint.contains("`gea pr merge 5 --disable-auto --host forge.test -R acme/r`"),
            "{hint}"
        );
        testing::assert_pasteable(&hint);
        // A refusal is not a lost answer: nothing was scheduled.
        let (result, _) =
            merge_answering(Canned::json(405, r#"{"message":"not allowed"}"#), &["--auto"]);
        assert!(result.unwrap_err().ctx.hint.is_none_or(|h| !h.contains("--disable-auto")));
    }

    /// Bug this prevents: "the server may have scheduled the merge" said of a request that never
    /// left (a name that did not resolve, a connection or a proxy that never opened). Only a
    /// failure after the request may have reached the server says it.
    #[test]
    fn only_a_request_that_may_have_been_sent_may_have_scheduled_the_merge() {
        use gitea_core::error::Phase;
        let found = common::Found { slug: RepoSlug::new("o", "r"), pr: PullRequest::default() };
        let host = HostKey::parse("forge.test").unwrap();
        let hinted = |e: Error| maybe_scheduled(e, &found, &host).ctx.hint.is_some();
        let never_left = [
            Error::new(ErrorKind::Dns { host: "h".into() }),
            Error::new(ErrorKind::Connect {
                host: "h".into(),
                port: 443,
                cause: "refused".into(),
                scheme: "https".into(),
            }),
            Error::new(ErrorKind::Proxy { proxy: "p".into(), cause: "refused".into() }),
            Error::new(ErrorKind::Timeout {
                host: "h".into(),
                after: std::time::Duration::from_secs(1),
                phase: Phase::Connect,
            }),
            Error::new(ErrorKind::Timeout {
                host: "h".into(),
                after: std::time::Duration::from_secs(1),
                phase: Phase::Headers,
            })
            .unsent(),
        ];
        for e in never_left {
            assert!(!hinted(e), "never sent");
        }
        let timeout = ErrorKind::Timeout {
            host: "h".into(),
            after: std::time::Duration::from_secs(1),
            phase: Phase::Headers,
        };
        assert!(hinted(Error::new(timeout)), "the answer was lost");
        let server = ErrorKind::ServerError { status: 502, server_message: String::new() };
        assert!(hinted(Error::new(server)), "the server failed after it");
    }

    /// Bug this prevents: a merge blocked by an open dependency shown as a bare 500 (Gitea's
    /// `ErrDependenciesLeft` is an internal error, its message shown to admins only). The
    /// refusal names the open dependencies; a 500 with none open stays the server's error.
    #[test]
    fn a_merge_blocked_by_an_open_dependency_names_it() {
        let run_with = |extra: &[&str], deps: &'static str| {
            let pr = r#"{"number":5,"title":"t","state":"open","mergeable":true,
                "html_url":"https://forge.test/acme/r/pulls/5",
                "head":{"ref":"feature","sha":"0123456789abcdef0123456789abcdef01234567"},
                "base":{"ref":"main"}}"#;
            let fake = testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/acme/r/pulls/5",
                Canned::json(200, pr),
            );
            let fake = testing::on_fn(
                fake,
                "GET",
                "/api/v1/repos/acme/r/issues/5/dependencies",
                move |c| testing::paged(c, deps),
            );
            let fake =
                Arc::new(testing::on(fake, "POST", MERGE, Canned::json(500, r#"{"message":""}"#)));
            let mut argv = vec!["pr", "merge", "5", "-R", "acme/r"];
            argv.extend_from_slice(extra);
            testing::run_argv(&argv, fake, testing::checkout)
        };
        let run = |deps: &'static str| run_with(&[], deps);
        // `--auto` whose request failed may have been scheduled all the same: that says so, and
        // is never replaced by the dependencies.
        let err = run_with(&["--auto"], r#"[{"number":3,"state":"open"}]"#).expect_err("failed");
        let hint = err.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("--disable-auto"), "{hint}");
        let err = run(r#"[{"number":3,"state":"open"},{"number":4,"state":"closed"},{"number":9,"state":"open","repository":{"full_name":"other/lib"}}]"#)
            .expect_err("blocked");
        assert_eq!(err.exit_code(), 1, "{err}");
        let said = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(said.contains("#5 depends on #3, other/lib#9, which are still open"), "{said}");
        assert!(!said.contains("#4"), "{said}");
        let err = run("[]").expect_err("a server error");
        assert!(matches!(err.kind(), ErrorKind::ServerError { .. }), "{err:?}");
    }

    /// `pr merge -d` on a pull request that is already merged deletes nothing: gea deletes the
    /// head branch only through the merge itself (Gitea's own `delete_branch_after_merge`,
    /// which retargets what is stacked on it), and the server refuses that merge. No branch on
    /// the server is touched, a fork's another pull request comes from included, and no local
    /// branch either.
    #[test]
    fn merge_d_on_a_merged_pull_request_deletes_nothing() {
        let pr = r#"{"number":5,"title":"t","state":"closed","merged":true,
            "html_url":"https://forge.test/acme/r/pulls/5",
            "head":{"ref":"feature","sha":"0123456789abcdef0123456789abcdef01234567",
                    "repo":{"full_name":"alice/r"}},
            "base":{"ref":"main"}}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/acme/r/pulls/5",
            Canned::json(200, pr),
        );
        let fake = Arc::new(testing::on(
            fake,
            "POST",
            MERGE,
            Canned::json(405, r#"{"message":"The PR is already merged"}"#),
        ));
        let result =
            testing::run_argv(&["pr", "merge", "5", "-R", "acme/r", "-d"], fake.clone(), || {
                gitea_core::context::git::FakeGit::repo().with_branch("feature")
            });
        result.expect_err("already merged");
        let deletes: Vec<String> =
            testing::requests(&fake).into_iter().filter(|r| r.starts_with("DELETE")).collect();
        assert!(deletes.is_empty(), "{deletes:?}");
    }

    /// Bug this prevents: a refused merge reported as done, exit 0. The refusal handling for a
    /// manual merge once swallowed every other style's error, and no test ran the command
    /// whole: the tests above call the client or the helper, never `run`, which is where the
    /// error was dropped.
    #[test]
    fn a_refused_merge_fails_the_command_whatever_the_style() {
        let refusals = [
            Canned::json(409, r#"{"message":"merge push out of date"}"#),
            Canned::json(405, r#"{"message":"Please try again later"}"#),
            Canned::json(403, r#"{"message":"user is not allowed to merge"}"#),
        ];
        for style in ["--squash", "--merge", "--rebase"] {
            for reply in refusals.clone() {
                let status = reply.status;
                let (result, fake) = merge_answering(reply, &[style]);
                assert_eq!(testing::calls(&fake, "POST", MERGE).len(), 1, "{style} {status}");
                let err = result.expect_err(&format!("{style}: a {status} is not a merge"));
                assert_ne!(err.exit_code(), 0, "{style} {status}");
            }
        }
    }

    /// And the happy path through the same seam, so the test above is known to reach the
    /// merge route rather than failing earlier.
    #[test]
    fn an_accepted_merge_succeeds() {
        let (result, fake) = merge_answering(testing::empty(), &["--squash"]);
        result.expect("merged");
        assert_eq!(testing::body(&fake, "POST", MERGE)["do"], "squash");
    }

    /// Without a commit there is nothing for the server to record; refused locally, exit 2.
    #[test]
    fn manually_merged_without_commit_is_a_usage_error_and_sends_nothing() {
        let err =
            Strategy::resolve(&args(&["gea", "-s", "manually-merged"]), &GlobalOpts::default())
                .expect_err("no commit");
        assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--commit")), "{err:?}");
        assert_eq!(err.exit_code(), 2);
    }

    /// Bug this prevents: `--commit` silently ignored by a squash, so the user believes they
    /// recorded something they did not.
    #[test]
    fn commit_with_another_style_is_a_usage_error() {
        for words in [
            &["gea", "--squash", "--commit", SHA][..],
            &["gea", "-s", "rebase", "--commit", SHA][..],
            &["gea", "--commit", SHA][..],
        ] {
            let err = Strategy::resolve(&args(words), &GlobalOpts::default())
                .expect_err("a commit with no manual merge");
            assert!(
                matches!(err.kind(), ErrorKind::Usage(m) if m.contains("manually-merged")),
                "{words:?}: {err:?}"
            );
        }
    }

    /// Bug this prevents: `-s rebase -e` opening an editor for a message the server then drops
    /// without a word, since a rebase or a fast-forward writes no merge commit.
    #[test]
    fn a_message_with_a_style_that_writes_no_merge_commit_is_a_usage_error() {
        for words in [
            &["gea", "-s", "rebase", "--subject", "x"][..],
            &["gea", "-s", "rebase", "-e"][..],
            &["gea", "-s", "fast-forward-only", "-b", "why"][..],
        ] {
            let err = Strategy::resolve(&args(words), &GlobalOpts::default())
                .expect_err("no merge commit");
            assert!(
                matches!(err.kind(), ErrorKind::Usage(m) if m.contains("no merge commit")),
                "{words:?}: {err:?}"
            );
        }
        for words in [
            &["gea", "-s", "rebase-merge", "--subject", "x"][..],
            &["gea", "--squash", "-b", "why"][..],
            &["gea", "-s", "rebase"][..],
        ] {
            Strategy::resolve(&args(words), &GlobalOpts::default())
                .unwrap_or_else(|e| panic!("{words:?}: {e:?}"));
        }
    }

    /// A branch name is refused by clap, before the runtime exists: Gitea would resolve it to
    /// wherever the branch points now, which is not what a manual merge should record.
    #[test]
    fn a_branch_name_is_refused_as_a_commit_at_parse_time() {
        #[derive(Debug, clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let err = <Harness as clap::Parser>::try_parse_from([
            "gea",
            "-s",
            "manually-merged",
            "--commit",
            "main",
        ])
        .expect_err("a branch is not a commit id");
        assert!(err.to_string().contains("git rev-parse"), "{err}");
    }

    /// Bug this prevents: `-s manually-merged --auto` printing "will be merged once its checks
    /// pass" about a pull request Gitea had already recorded as merged — its manual path returns
    /// before the auto-merge schedule is ever consulted.
    #[test]
    fn auto_with_a_manual_merge_is_refused() {
        let err = Strategy::resolve(
            &args(&["gea", "-s", "manually-merged", "--commit", SHA, "--auto"]),
            &GlobalOpts::default(),
        )
        .expect_err("nothing to wait for");
        assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--auto")), "{err:?}");
        assert_eq!(
            Strategy::resolve(&args(&["gea", "--squash", "--auto"]), &GlobalOpts::default())
                .expect("a scheduled squash"),
            Strategy::Merge {
                style: MergeStyle::Squash,
                when: When::ChecksPass,
                message: Message::default(),
                delete_head: false,
                admin: false,
                head: None,
            }
        );
    }

    /// A manual merge sends what Gitea's manual path reads and nothing it would ignore.
    #[test]
    fn a_manual_merge_body_carries_no_flags_the_server_ignores() {
        let a = args(&["gea", "-s", "manually-merged", "--commit", SHA]);
        let json = serde_json::to_value(merge_body(&resolved(&a))).expect("serialisable");
        assert_eq!(json["do"], "manually-merged");
        for ignored in
            ["delete_branch_after_merge", "merge_when_checks_succeed", "merge_title_field"]
        {
            assert!(json.get(ignored).is_none_or(serde_json::Value::is_null), "{ignored}: {json}");
        }
    }

    #[test]
    fn an_ordinary_merge_sends_no_merge_commit_id() {
        let a = args(&["gea", "--squash"]);
        let body = merge_body(&resolved(&a));
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["do"], "squash");
        assert!(json.get("merge_commit_id").is_none_or(serde_json::Value::is_null), "{json}");
    }

    /// Bug this prevents: `--subject`/`--body` silently dropped by a manual merge, which writes
    /// no merge commit to put them on.
    #[test]
    fn a_message_with_a_manual_merge_is_refused() {
        for flag in ["--subject", "--body"] {
            let err = Strategy::resolve(
                &args(&["gea", "-s", "manually-merged", "--commit", SHA, flag, "x"]),
                &GlobalOpts::default(),
            )
            .expect_err("no merge commit to write it on");
            assert!(
                matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--subject")),
                "{err:?}"
            );
        }
    }

    const COMMIT_ROUTE: &str = "/api/v1/repos/them/proj/git/commits/0123456";

    async fn expand_with(reply: Canned) -> (Result<Strategy>, Arc<FakeTransport>) {
        let t = Arc::new(testing::on(testing::transport(), "GET", COMMIT_ROUTE, reply));
        let api = testing::api_at(testing::EXAMPLE, t.clone());
        let a = args(&["gea", "-s", "manually-merged", "--commit", "0123456"]);
        let strategy = Strategy::resolve(&a, &GlobalOpts::default()).expect("valid");
        (strategy.expand(&api, &RepoSlug::new("them", "proj"), &PullRequest::default()).await, t)
    }

    /// Bug this prevents: sending an abbreviated `merge_commit_id`, which Gitea up to 1.26
    /// refuses with "Wrong commit ID". It is expanded through the server first.
    #[tokio::test]
    async fn an_abbreviated_commit_is_expanded_to_the_full_id_before_it_is_sent() {
        let (expanded, t) = expand_with(Canned::json(200, format!(r#"{{"sha":"{SHA}"}}"#))).await;
        assert_eq!(
            expanded.expect("resolved"),
            Strategy::ManuallyMerged(SHA.parse().expect("full"))
        );
        let call = &testing::calls(&t, "GET", COMMIT_ROUTE)[0];
        assert_eq!(call.query_param("stat"), Some("false"), "the cheap form");
    }

    /// Bug this prevents: a 40-digit `--commit` treated as full in a SHA-256 repository, where it
    /// is an abbreviation of a 64-digit id. Forty digits are resolved like any other.
    #[tokio::test]
    async fn forty_digits_are_resolved_too_and_may_name_a_sha256_commit() {
        let full = format!("{SHA}{}", "ab".repeat(12));
        let route = format!("/api/v1/repos/them/proj/git/commits/{SHA}");
        let reply = Canned::json(200, format!(r#"{{"sha":"{full}"}}"#));
        let t = Arc::new(testing::on(testing::transport(), "GET", &route, reply));
        let api = testing::api_at(testing::EXAMPLE, t.clone());
        let a = args(&["gea", "-s", "manually-merged", "--commit", SHA]);
        let slug = RepoSlug::new("them", "proj");
        let expanded = Strategy::resolve(&a, &GlobalOpts::default())
            .expect("valid")
            .expand(&api, &slug, &PullRequest::default())
            .await;
        assert_eq!(
            expanded.expect("resolved"),
            Strategy::ManuallyMerged(full.parse().expect("64"))
        );
        assert_eq!(testing::calls(&t, "GET", &route).len(), 1);
    }

    /// Only a 500 reads as "possibly ambiguous". A gateway error is an outage, and keeps the
    /// classifier's own error and exit code rather than a usage error blaming the input.
    #[tokio::test]
    async fn a_gateway_error_during_expansion_is_not_called_ambiguous() {
        for status in [502, 503, 504] {
            let (expanded, _) =
                expand_with(Canned::json(status, r#"{"message":"bad gateway"}"#)).await;
            let err = expanded.expect_err("an outage");
            assert!(!matches!(err.kind(), ErrorKind::Usage(_)), "{status}: {err:?}");
            assert_ne!(err.exit_code(), 2, "{status}");
        }
    }

    /// An unknown id, an ambiguous one (Gitea answers a 500), and an answer that is not the
    /// commit typed (a branch named like an id) are all refused, with nothing merged.
    #[tokio::test]
    async fn an_unknown_ambiguous_or_mismatched_commit_is_refused() {
        for (reply, says) in [
            (
                Canned::json(
                    404,
                    r#"{"message":"commit doesn't exist","url":"https://git.example.org/api/swagger"}"#,
                ),
                "is not a commit",
            ),
            (Canned::json(500, r#"{"message":"internal"}"#), "more than one commit"),
            (Canned::json(200, format!(r#"{{"sha":"{}"}}"#, "f".repeat(40))), "branch or tag"),
        ] {
            let (expanded, _) = expand_with(reply).await;
            let err = expanded.expect_err(says);
            assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains(says)), "{err:?}");
        }
    }

    /// Bug this prevents: `-d` on a manual merge deleting the head branch outside Gitea's own
    /// post-merge path, which retargets pull requests stacked on that branch — deleted any other
    /// way, they are closed. Refused before any request, naming how to do it by hand.
    #[test]
    fn delete_branch_with_a_manual_merge_is_refused() {
        let err = Strategy::resolve(
            &args(&["gea", "-s", "manually-merged", "--commit", SHA, "-d"]),
            &GlobalOpts::default(),
        )
        .expect_err("no deletion on the manual path");
        assert_eq!(err.exit_code(), 2);
        let ErrorKind::Usage(m) = err.kind() else { panic!("{err:?}") };
        assert!(m.contains("`git push origin --delete BRANCH`"), "{m}");
        crate::cmd::support::testing::assert_pasteable(m);
        // The `gea api` alternative reaches the repository the merge was asked about.
        let typed = GlobalOpts {
            host: Some("work".to_owned()),
            repo: Some(gitea_core::types::RepoRef {
                host: None,
                slug: gitea_core::types::RepoSlug::new("o", "r"),
            }),
            ..GlobalOpts::default()
        };
        let err = Strategy::resolve(
            &args(&["gea", "-s", "manually-merged", "--commit", SHA, "-d"]),
            &typed,
        )
        .expect_err("no deletion on the manual path");
        let ErrorKind::Usage(m) = err.kind() else { panic!("{err:?}") };
        assert!(
            m.contains(
                "`gea api -X DELETE 'repos/{owner}/{repo}/branches/BRANCH' --host work -R o/r`"
            ),
            "{m}"
        );
        let Strategy::Merge { delete_head, .. } =
            Strategy::resolve(&args(&["gea", "--squash", "-d"]), &GlobalOpts::default())
                .expect("a real merge")
        else {
            panic!("a real merge")
        };
        assert!(delete_head, "-d still reaches a real merge");
    }

    const HEAD_SHA: &str = "1111111111111111111111111111111111111111";

    /// A merged pull request whose head `topic` lives in `head_repo`, into `them/proj`.
    fn merged_from(head_repo: &str) -> common::Found {
        use gitea_model::{PrBranchInfo, Repository};
        common::Found {
            slug: RepoSlug::new("them", "proj"),
            pr: PullRequest {
                number: gitea_core::types::ids::IssueIndex::new(7),
                head: Some(PrBranchInfo {
                    r#ref: "topic".into(),
                    label: "topic".into(),
                    sha: HEAD_SHA.into(),
                    repo: Some(Repository { full_name: head_repo.into(), ..Repository::default() }),
                    ..PrBranchInfo::default()
                }),
                base: Some(PrBranchInfo { r#ref: "main".into(), ..PrBranchInfo::default() }),
                ..PullRequest::default()
            },
        }
    }

    fn merged_pr() -> common::Found {
        merged_from("them/proj")
    }

    fn deleted(git: &gitea_core::context::git::FakeGit) -> bool {
        git.action_starting_with(&["branch", "-D", "--end-of-options", "topic"]).is_some()
    }

    /// The local branch goes when everything on it reached the server: its tip is the pull
    /// request's head commit, or an ancestor of it.
    #[test]
    fn a_local_branch_with_nothing_unpushed_is_deleted() {
        let git = gitea_core::context::git::FakeGit::repo()
            .with_rev("refs/heads/topic")
            .with_rev(&format!("{HEAD_SHA}^{{commit}}"))
            .with_ancestor("refs/heads/topic", HEAD_SHA);
        prune_local(&git, &testing::term(), &merged_pr(), Some("origin"));
        assert!(deleted(&git), "{:?}", git.command_lines());
    }

    /// Bug this prevents: `pr merge -d` force-deleting a local branch that carried commits never
    /// pushed — they were in no merge, and `-D` threw them away.
    #[test]
    fn a_local_branch_with_unpushed_commits_is_kept() {
        let git = gitea_core::context::git::FakeGit::repo()
            .with_branch("topic")
            .with_rev("refs/heads/topic")
            .with_rev(&format!("{HEAD_SHA}^{{commit}}"));
        prune_local(&git, &testing::term(), &merged_pr(), Some("origin"));
        assert!(!deleted(&git), "{:?}", git.command_lines());
        assert!(
            git.action_starting_with(&["checkout"]).is_none(),
            "nothing switched either: {:?}",
            git.command_lines()
        );
    }

    /// The same with real git, as `pr merge -d` meets it: on `topic`, pushed and then given a
    /// commit of its own. The branch and the commit stay, and nothing is switched; once the
    /// commit is the head's too, the branch goes and the checkout moves to the base.
    #[test]
    fn a_checked_out_branch_with_an_unpushed_commit_survives_merge_d_with_real_git() {
        use gitea_core::context::git::{GitCli, GitCtx};
        let scratch = tempfile::tempdir().expect("a scratch directory");
        let root = scratch.path();
        let sh = |args: &[&str]| -> String {
            let mut git = std::process::Command::new("git");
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
        sh(&["commit", "-q", "--allow-empty", "-m", "base"]);
        sh(&["checkout", "-q", "-b", "topic"]);
        sh(&["commit", "-q", "--allow-empty", "-m", "pushed"]);
        let pushed = sh(&["rev-parse", "HEAD"]);
        sh(&["commit", "-q", "--allow-empty", "-m", "not pushed"]);
        let mine = sh(&["rev-parse", "HEAD"]);
        let mut found = merged_pr();
        found.pr.head.as_mut().unwrap().sha = pushed;
        let git = GitCli::in_dir(root);
        prune_local(&git, &testing::term(), &found, Some("origin"));
        assert_eq!(git.current_branch().unwrap().as_deref(), Some("topic"), "not switched");
        assert_eq!(git.ref_id("refs/heads/topic").unwrap(), Some(mine.clone()), "kept");

        found.pr.head.as_mut().unwrap().sha = mine;
        prune_local(&git, &testing::term(), &found, Some("origin"));
        assert_eq!(git.current_branch().unwrap().as_deref(), Some("main"));
        assert_eq!(git.ref_id("refs/heads/topic").unwrap(), None, "everything on it is the head's");
    }

    /// Bug this prevents: a head commit this clone never fetched read as "the branch has unpushed
    /// commits". It is fetched as the pull ref first; when it still cannot be had, the branch is
    /// kept without deleting anything, and the warning says the check could not be made.
    #[test]
    fn a_head_commit_missing_locally_is_fetched_before_judging() {
        let git = gitea_core::context::git::FakeGit::repo()
            .with_rev("refs/heads/topic")
            .with_ancestor("refs/heads/topic", HEAD_SHA);
        prune_local(&git, &testing::term(), &merged_pr(), Some("origin"));
        assert!(
            git.action_starting_with(&["fetch"])
                .is_some_and(|a| a.line().contains("refs/pull/7/head")),
            "{:?}",
            git.command_lines()
        );
        assert!(!deleted(&git), "not verified, so kept: {:?}", git.command_lines());

        assert!(
            !head_commit_available(&git, &merged_pr().pr, None).unwrap(),
            "no remote to fetch from"
        );
    }

    /// Bug this prevents: `pr merge -d` on a fork's pull request force-deleting the local branch
    /// that merely shares the head's name — `main`, typically — which is not the head at all.
    #[test]
    fn a_forks_head_never_touches_a_local_branch_of_the_same_name() {
        let git = gitea_core::context::git::FakeGit::repo()
            .with_rev("refs/heads/topic")
            .with_rev(&format!("{HEAD_SHA}^{{commit}}"))
            .with_ancestor("refs/heads/topic", HEAD_SHA);
        prune_local(&git, &testing::term(), &merged_from("alice/proj"), Some("origin"));
        assert!(git.actions().is_empty(), "nothing even looked at: {:?}", git.command_lines());
    }

    /// A 500 on a full id is the server failing, not an ambiguous abbreviation.
    #[tokio::test]
    async fn a_500_on_a_full_id_keeps_the_server_error() {
        let route = format!("/api/v1/repos/them/proj/git/commits/{SHA}");
        let t = Arc::new(testing::on(
            testing::transport(),
            "GET",
            &route,
            Canned::json(500, r#"{"message":"internal"}"#),
        ));
        let api = testing::api_at(testing::EXAMPLE, t);
        let a = args(&["gea", "-s", "manually-merged", "--commit", SHA]);
        let slug = RepoSlug::new("them", "proj");
        let err = Strategy::resolve(&a, &GlobalOpts::default())
            .expect("valid")
            .expand(&api, &slug, &PullRequest::default())
            .await
            .expect_err("500");
        assert!(!matches!(err.kind(), ErrorKind::Usage(_)), "{err:?}");
        assert_eq!(err.exit_code(), 7);
    }

    /// Bug this prevents: in a checkout that is not a clone of this repository, `pr merge -d`
    /// warning about a same-named local branch and suggesting `git branch -D` for it. With no
    /// remote and no head commit there is nothing to judge by: it is left, and only said to be
    /// unchecked.
    #[test]
    fn outside_a_clone_of_the_repository_the_branch_is_left_quietly() {
        let git = gitea_core::context::git::FakeGit::repo().with_rev("refs/heads/topic");
        prune_local(&git, &testing::term(), &merged_pr(), None);
        assert!(!deleted(&git), "{:?}", git.command_lines());
        assert!(git.action_starting_with(&["fetch"]).is_none(), "{:?}", git.command_lines());
    }

    // ------------------------------------------------- --admin, --match-head-commit, --disable-auto

    const HEAD: &str = "abc0000000000000000000000000000000000000";

    /// `GET` of #5 in `o/r`, whose head is [`HEAD`], and its merge routes.
    fn serving_pr() -> Arc<FakeTransport> {
        let pr = format!(
            r#"{{"id":50,"number":5,"title":"Add the thing","state":"open","html_url":"https://forge.test/o/r/pulls/5","head":{{"ref":"feature","sha":"{HEAD}"}},"base":{{"ref":"main","sha":"def"}}}}"#
        );
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            Canned::json(200, pr),
        );
        let fake = testing::on(fake, "POST", "/api/v1/repos/o/r/pulls/5/merge", testing::empty());
        Arc::new(testing::on(fake, "DELETE", "/api/v1/repos/o/r/pulls/5/merge", testing::empty()))
    }

    fn merge_calls(fake: &FakeTransport, method: &str) -> Vec<serde_json::Value> {
        testing::calls(fake, method, "/api/v1/repos/o/r/pulls/5/merge")
            .iter()
            .map(|c| serde_json::from_str(&c.body_str()).unwrap_or(serde_json::Value::Null))
            .collect()
    }

    fn run_merge(fake: &Arc<FakeTransport>, flags: &[&str]) -> Result<()> {
        let mut argv = vec!["pr", "merge", "5", "-R", "o/r"];
        argv.extend_from_slice(flags);
        testing::run_argv(&argv, fake.clone(), testing::checkout)
    }

    /// Bug this prevents: `-e` on a draft opening the editor over the draft note, for a message
    /// the server then refuses to merge with. Refused first, with no editor and no merge.
    #[test]
    fn a_draft_with_the_editor_is_refused_before_it_opens() {
        let draft = format!(
            r#"{{"id":50,"number":5,"title":"WIP: thing","state":"open","draft":true,"head":{{"ref":"feature","sha":"{HEAD}"}},"base":{{"ref":"main"}}}}"#
        );
        let fake = Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            Canned::json(200, draft),
        ));
        let err = run_merge(&fake, &["-e"]).unwrap_err();
        assert!(matches!(err.kind(), ErrorKind::StateConflict { .. }), "{err:?}");
        let said = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(said.contains("gea pr ready 5 --host "), "{said}");
        assert!(said.contains(" -R o/r`"), "{said}");
        assert!(merge_calls(&fake, "POST").is_empty());
    }

    #[test]
    fn admin_sends_force_merge() {
        let fake = serving_pr();
        run_merge(&fake, &["--squash", "--admin"]).unwrap();
        let sent = &merge_calls(&fake, "POST")[0];
        assert_eq!(sent["force_merge"], true, "{sent}");
        // And without it, nothing: the server's default is not to force.
        let fake = serving_pr();
        run_merge(&fake, &["--squash"]).unwrap();
        assert!(merge_calls(&fake, "POST")[0].get("force_merge").is_none());
    }

    #[test]
    fn admin_with_a_manual_merge_is_refused() {
        let err = Strategy::resolve(
            &args(&["gea", "-s", "manually-merged", "--commit", SHA, "--admin"]),
            &GlobalOpts::default(),
        )
        .expect_err("nothing to force");
        assert!(matches!(err.kind(), ErrorKind::Usage(m) if m.contains("--admin")), "{err:?}");
    }

    /// The head moved since the commit given was reviewed: refused here, with the new head
    /// named, and no merge request sent.
    #[test]
    fn match_head_commit_mismatch_is_refused_before_the_merge_request() {
        let fake = serving_pr();
        let err = run_merge(&fake, &["--match-head-commit", "1234567"]).expect_err("moved");
        assert!(matches!(err.kind(), ErrorKind::StateConflict { .. }), "{err:?}");
        let said = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(said.contains("abc0000") && said.contains("1234567"), "{said}");
        assert!(merge_calls(&fake, "POST").is_empty(), "nothing merged");
    }

    /// An abbreviation of the head is sent as the full id, which the server checks again.
    #[test]
    fn match_head_commit_is_sent_full() {
        let fake = serving_pr();
        run_merge(&fake, &["--match-head-commit", "abc0000"]).unwrap();
        assert_eq!(merge_calls(&fake, "POST")[0]["head_commit_id"], HEAD);
    }

    #[test]
    fn disable_auto_sends_delete_merge_and_nothing_else() {
        let fake = serving_pr();
        run_merge(&fake, &["--disable-auto"]).unwrap();
        assert_eq!(merge_calls(&fake, "DELETE").len(), 1);
        assert!(merge_calls(&fake, "POST").is_empty(), "cancelling merges nothing");
    }

    #[test]
    fn disable_auto_with_nothing_scheduled_says_so() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            Canned::json(200, r#"{"number":5,"title":"t","state":"open"}"#),
        );
        let fake = Arc::new(testing::on(
            fake,
            "DELETE",
            "/api/v1/repos/o/r/pulls/5/merge",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        ));
        let err = run_merge(&fake, &["--disable-auto"]).expect_err("nothing scheduled");
        assert!(matches!(err.kind(), ErrorKind::StateConflict { .. }), "{err:?}");
        let said = gitea_core::error::render::render(&err, gitea_core::error::render::Color::Never);
        assert!(said.contains("no automatic merge is scheduled for #5"), "{said}");
        assert!(said.contains("--auto"), "{said}");
    }

    #[test]
    fn disable_auto_refuses_merge_flags() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        for flag in [&["--squash"][..], &["--auto"], &["-d"], &["--admin"], &["-b", "x"]] {
            let mut argv = vec!["gea", "--disable-auto"];
            argv.extend_from_slice(flag);
            assert!(<Harness as clap::Parser>::try_parse_from(&argv).is_err(), "{flag:?}");
        }
    }

    /// `-F` reads the merge commit's body from a file (and `-`, through the same `BodyOpts`, from
    /// a pipe).
    #[test]
    fn body_file_is_the_merge_commit_body() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("msg.txt");
        std::fs::write(&file, "the long story\n").unwrap();
        let fake = serving_pr();
        let path = file.to_string_lossy().into_owned();
        run_merge(&fake, &["--squash", "--subject", "Squashed", "-F", &path]).unwrap();
        let sent = &merge_calls(&fake, "POST")[0];
        assert_eq!(sent["merge_message_field"], "the long story\n", "{sent}");
        assert_eq!(sent["merge_title_field"], "Squashed");
    }

    /// `-e`: the editor's first line is the subject, the rest the body; with no editor line, an
    /// explicit `--subject` stands. The editor opens on Gitea's default subject for the style.
    #[test]
    fn editor_first_line_is_the_title() {
        let edited = support::split_editor_text("Merge it\n\nall of it\n");
        let message = message_from(edited, Some(&"ignored".to_owned()));
        assert_eq!(message.subject.as_deref(), Some("Merge it"));
        assert_eq!(message.body.as_deref(), Some("all of it"));
        let given = support::TitleBody { title: None, body: Some("body".to_owned()) };
        assert_eq!(message_from(given, Some(&"s".to_owned())).subject.as_deref(), Some("s"));

        let pr = PullRequest {
            number: gitea_core::types::ids::IssueIndex::new(5),
            title: "Add it".to_owned(),
            head: Some(gitea_model::PrBranchInfo {
                r#ref: "feat".to_owned(),
                ..Default::default()
            }),
            base: Some(gitea_model::PrBranchInfo {
                r#ref: "main".to_owned(),
                ..Default::default()
            }),
            ..PullRequest::default()
        };
        assert_eq!(default_subject(&pr, &MergeStyle::Squash), "Add it (#5)");
        assert_eq!(
            default_subject(&pr, &MergeStyle::Merge),
            "Merge pull request 'Add it' (#5) from feat into main"
        );
        // From a fork, Gitea names the head as `owner/repo:branch`.
        let repo = |full: &str| {
            Some(gitea_model::Repository { full_name: full.to_owned(), ..Default::default() })
        };
        let mut fork = pr.clone();
        fork.head.as_mut().unwrap().repo = repo("alice/r");
        fork.base.as_mut().unwrap().repo = repo("o/r");
        assert_eq!(
            default_subject(&fork, &MergeStyle::Merge),
            "Merge pull request 'Add it' (#5) from alice/r:feat into main"
        );
        // A fork deleted since: the API gives its head no repository and a repo_id of -1, and
        // Gitea's message says `<deleted>:branch`.
        let mut gone = fork.clone();
        let head = gone.head.as_mut().unwrap();
        (head.repo, head.repo_id) = (None, -1);
        assert_eq!(
            default_subject(&gone, &MergeStyle::Merge),
            "Merge pull request 'Add it' (#5) from <deleted>:feat into main"
        );
    }

    /// Bug this prevents: `pr merge -e` with the buffer emptied merging anyway; an empty buffer
    /// is how an editor says "never mind". And a seed left as it was sent as the subject,
    /// overriding a repository's merge message template: left unchanged, no subject is sent and
    /// Gitea's own default applies.
    #[test]
    fn an_emptied_editor_cancels_and_an_untouched_seed_sends_no_subject() {
        let seed = "Merge pull request 'Add it' (#5) from feat into main";
        let empty = support::split_editor_text("");
        let e = edited_message(empty, None, seed).expect_err("cancelled");
        assert!(matches!(e.kind(), ErrorKind::Cancelled), "{e:?}");
        let untouched = support::split_editor_text(&format!("{seed}\n"));
        let m = edited_message(untouched, None, seed).unwrap();
        assert_eq!((m.subject, m.body), (None, None));
        let with_body = support::split_editor_text(&format!("{seed}\n\nwhy\n"));
        let m = edited_message(with_body, None, seed).unwrap();
        assert_eq!((m.subject, m.body.as_deref()), (None, Some("why")));
        // A `--subject` the user typed is theirs: sent as it is.
        let typed = support::split_editor_text("Mine\n");
        let m = edited_message(typed, Some(&"Mine".to_owned()), "Mine").unwrap();
        assert_eq!(m.subject.as_deref(), Some("Mine"));
        let changed = support::split_editor_text("Other\n");
        assert_eq!(edited_message(changed, None, seed).unwrap().subject.as_deref(), Some("Other"));
    }

    /// The head could not be read: `--match-head-commit` is refused saying so, with no
    /// `--match-head-commit unknown` to paste.
    #[test]
    fn an_unreadable_head_refuses_match_head_commit_without_a_retry() {
        let pr = PullRequest {
            number: gitea_core::types::ids::IssueIndex::new(5),
            ..PullRequest::default()
        };
        let typed: AbbrevSha = "abc1234".parse().unwrap();
        let e = still_the_head(&pr, &typed).expect_err("unknown head");
        let said = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(said.contains("could not be read"), "{said}");
        assert!(
            !said.contains("--match-head-commit unknown") && !said.contains("unknown"),
            "{said}"
        );
    }
}
