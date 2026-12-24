//! `gea pr threads`, `reply`, `resolve` and `unresolve` — the inline half of a review.
//!
//! # What a thread is
//!
//! Gitea has no thread object. Its web UI groups the code comments on a pull request into
//! "conversations" by **review, path and line**: two reviews commenting on the same line are two
//! conversations, and a reply joins the review of the comment it answers (measured on 28.1: a reply
//! by the pull request's author lands in the *reviewer's* review). [`group`] rebuilds exactly that
//! grouping from the per-review comment lists, so a thread here is a conversation there.
//!
//! # Resolving is a property of the first comment
//!
//! `POST /pulls/comments/{id}/resolve` accepts *any* code comment, and resolving a reply records a
//! resolver on that reply and nothing else — the conversation stays open, because the UI only reads
//! the first comment's resolver. Measured on 28.1, and it is the bug these commands exist to
//! prevent: `resolve` and `reply --resolve` always map the id they were given to its thread's first
//! comment, so any comment in a thread names the thread.
//!
//! # Why the pull request is needed at all
//!
//! The resolve routes take no pull request, but finding a thread's first comment needs the pull
//! request's comments, and `GET /issues/comments/{id}` answers an empty 204 for a code comment.
//!
//! # Shaped like every other `gea pr` command
//!
//! The positional is the pull request — `[<number> | <url> | <branch>]`, inferred from the branch
//! you are on when left out — because that is `gh`'s rule for every targeted `pr` command, and a
//! command that breaks it is one whose muscle memory does not transfer. The comment is a flag:
//! `--to` on `reply`, a repeatable `--comment` on `resolve` and `unresolve`. A comment URL pasted
//! from the web UI (`…/pulls/42#issuecomment-7`) names both, so it works in either place.

use clap::Args as ClapArgs;
use futures::StreamExt;
use gitea_client::Api;
use gitea_core::config::HostKey;
use gitea_core::error::Resource;
use gitea_core::http::redact;
use gitea_core::types::ids::{CommentId, IssueIndex, ParseIdError, ReviewId};
use gitea_core::types::{OnInstance, RepoSlug, masked_text, unwrapped, written_as_address};
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::{CreatePullReviewCommentReplyOptions, PullReviewComment, ReviewStateType, User};

use super::common;
use crate::args::{PrRef, PrSelector};
use crate::cmd::diff_view::{sanitize, sanitize_line};
use crate::cmd::support::render::Blank;
use crate::cmd::support::{self, BodyOpts, Emit};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::color::{paint, style_by_name};
use crate::output::table::defang_line;
use crate::runtime::Runtime;

// ---------------------------------------------------------------------------------------- threads

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the inline review threads on a pull request.

Each thread is headed by its location and the id of its first comment. Pass that id,
or the id of any comment in the thread, to `gea pr reply` and `gea pr resolve`.

  gea pr threads
  gea pr threads 42 --unresolved
  gea pr threads 42 --review 9
  gea pr threads --json id,path,position,body,resolver")]
pub struct ThreadsArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// Only threads nobody has resolved
    #[arg(long, conflicts_with = "resolved")]
    pub unresolved: bool,

    /// Only resolved threads
    #[arg(long)]
    pub resolved: bool,

    /// Only the threads of this review, from `gea pr review list` (your pending one included)
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<ReviewId>)]
    pub review: Option<ReviewId>,
}

pub async fn run_threads(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ThreadsArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let all = match args.review {
        // One review's comments, in one request; a pending review is readable by its author.
        Some(id) => group(
            api.repo()
                .get_pull_review_comments(
                    &found.slug.owner,
                    &found.slug.name,
                    found.index(),
                    id.get(),
                )
                .await
                .map_err(|e| super::review::read::missing_review(e, &found, id))?,
        ),
        None => load(&api, &found.slug, found.index()).await?,
    };
    let threads: Vec<Thread> = all.into_iter().filter(|t| keep(t, args)).collect();

    // The API's own comment objects, thread by thread: a script groups them by
    // `pull_request_review_id`, `path` and `position` the same way this file does, and
    // invented thread fields would be the one shape `--json` promises never to produce.
    if emit.machine() {
        let flat: Vec<&PullReviewComment> = threads.iter().flat_map(|t| &t.comments).collect();
        return emit.json(&flat);
    }
    if threads.is_empty() {
        support::empty_note(rt.term(), "review threads");
    }
    let drawn = *emit.term();
    emit.text(&render(&threads, &drawn))
}

fn keep(thread: &Thread, args: &ThreadsArgs) -> bool {
    let resolved = thread.resolver().is_some();
    !(args.unresolved && resolved || args.resolved && !resolved)
}

// ------------------------------------------------------------------------------------------ reply

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Reply to an inline review comment.

Name the comment with --to: an id from `gea pr threads`, or a comment URL copied from
the web UI. A comment URL may also be given in place of the pull request, since it names
both. The reply joins that comment's thread. With --resolve, the thread is resolved afterwards.

  gea pr reply --to 123 -b 'fixed in 4f2e1c9'
  gea pr reply 42 --to 123 --resolve -b 'renamed, as suggested'
  gea pr reply https://git.example.org/o/r/pulls/42#issuecomment-123 -F reply.md")]
// No title here: the editor buffer is the body whole, so `-e` says so.
#[command(mut_arg("editor", |a| a.help(support::WHOLE_BUFFER_HELP)))]
pub struct ReplyArgs {
    /// Pull request number, URL, or branch, or a comment URL. Defaults to the branch you are on
    // As typed: a comment URL is read from the text itself, and only the masked form is kept.
    #[arg(value_name = "PR")]
    pub pr: Option<String>,

    /// The comment to reply to: an id from `gea pr threads`, or a comment URL
    #[arg(long, value_name = "COMMENT")]
    pub to: Option<String>,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Resolve the thread after replying
    #[arg(long)]
    pub resolve: bool,
}

/// The one comment `pr reply` answers, and the pull request named with it, read from the flags
/// before the runtime exists.
pub(crate) fn reply_target(args: &ReplyArgs, globals: &GlobalOpts) -> Result<Named> {
    let named = targets(args.pr.as_deref(), args.to.as_slice(), "--to", globals)?;
    if named.refs.len() != 1 {
        return Err(support::usage("a reply answers one comment; pass --to once"));
    }
    Ok(named)
}

/// Reply to the comment [`reply_target`] read from the flags before the runtime existed, once
/// its URLs are checked against the instance `rt` talks to.
pub(crate) async fn run_reply(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &ReplyArgs,
    named: Named,
    emit: &mut Emit,
) -> Result<()> {
    let mut checked = named.on(rt.host(), rt.client().web_base())?;
    let Ok([target]) = <[CommentRef; 1]>::try_from(std::mem::take(&mut checked.refs)) else {
        return Err(support::usage("a reply answers one comment; pass --to once"));
    };
    checked.in_repo(rt, globals)?;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, checked.selector.as_ref()).await?;

    // The whole buffer: a reply has no title for an editor's first line to become.
    let body = match args.body.read(rt, "", support::Ext::Markdown)? {
        Some(b) if !b.trim().is_empty() => b,
        _ if support::can_prompt(rt) => {
            support::interact::ask(support::interact::Needed::Flag("--body"), "Reply", None)?
        }
        _ => return Err(support::missing("-b/--body or -F/--body-file", "a reply body")),
    };
    if body.trim().is_empty() {
        return Err(Error::new(ErrorKind::Cancelled));
    }

    let option = CreatePullReviewCommentReplyOptions { body: Some(body) };
    let reply = api
        .repo()
        .create_pull_review_comment_reply(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            target.id.get(),
            &option,
        )
        .await?;

    if args.resolve {
        let threads = load(&api, &found.slug, found.index()).await?;
        let thread =
            thread_of(&threads, target.id).ok_or_else(|| not_a_thread(target.id, &found))?;
        set_resolved(rt, &api, &found.slug, thread, true).await?;
    }

    if emit.machine() {
        return emit.json(&reply);
    }
    emit.line(&reply.html_url)
}

// ------------------------------------------------------------------------------ resolve/unresolve

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Resolve inline review threads.

Name each thread with --comment: the id of any comment in it, from `gea pr threads`, or
a comment URL. A comment URL may also be given in place of the pull request.

  gea pr resolve --comment 123
  gea pr resolve 42 --comment 123 --comment 130
  gea pr resolve https://git.example.org/o/r/pulls/42#issuecomment-123")]
pub struct ResolveArgs {
    /// Pull request number, URL, or branch, or a comment URL. Defaults to the branch you are on
    // As typed: a comment URL is read from the text itself, and only the masked form is kept.
    #[arg(value_name = "PR")]
    pub pr: Option<String>,

    /// A comment in the thread: an id from `gea pr threads`, or a comment URL. Repeatable
    #[arg(long = "comment", value_name = "COMMENT")]
    pub comments: Vec<String>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Reopen resolved inline review threads.

  gea pr unresolve --comment 123
  gea pr unresolve 42 --comment 123")]
pub struct UnresolveArgs {
    #[command(flatten)]
    pub inner: ResolveArgs,
}

/// Resolve (or, with `resolve` false, reopen) the threads [`targets`] named, which it read from
/// the flags before the runtime existed.
pub(crate) async fn run_resolve(
    rt: &Runtime,
    globals: &GlobalOpts,
    named: Named,
    resolve: bool,
) -> Result<()> {
    let checked = named.on(rt.host(), rt.client().web_base())?;
    checked.in_repo(rt, globals)?;
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, checked.selector.as_ref()).await?;
    let targets = checked.refs;
    let threads = load(&api, &found.slug, found.index()).await?;

    // Every id is checked before anything is written, so a typo in the third id does not leave
    // the first two resolved and the user unsure which were.
    let mut chosen: Vec<&Thread> = Vec::new();
    for target in &targets {
        let thread =
            thread_of(&threads, target.id).ok_or_else(|| not_a_thread(target.id, &found))?;
        if !chosen.iter().any(|t| t.root().id == thread.root().id) {
            chosen.push(thread);
        }
    }
    for thread in chosen {
        set_resolved(rt, &api, &found.slug, thread, resolve).await?;
    }
    Ok(())
}

/// Resolve or reopen `thread` through its first comment, the only one the server's state reads.
async fn set_resolved(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    thread: &Thread,
    resolve: bool,
) -> Result<()> {
    let root = thread.root();
    let place = location(root);
    if thread.resolver().is_some() == resolve {
        let already = if resolve { "already resolved" } else { "not resolved" };
        support::note(rt.term(), &format!("{place} (comment {}) is {already}", root.id));
        return Ok(());
    }
    if resolve {
        api.repo().resolve_pull_review_comment(&slug.owner, &slug.name, root.id).await?;
        support::note(rt.term(), &format!("Resolved {place} (comment {})", root.id));
    } else {
        api.repo().unresolve_pull_review_comment(&slug.owner, &slug.name, root.id).await?;
        support::note(rt.term(), &format!("Reopened {place} (comment {})", root.id));
    }
    Ok(())
}

/// The id is the comment's alone, a name the headline can show as one; the pull request it was
/// looked for on is the hint.
fn not_a_thread(id: CommentId, found: &common::Found) -> Error {
    support::not_found(Resource::ReviewComment, id, &found.slug)
        .with_hint(format!("no review thread on #{} holds comment {id}", found.pr.number))
}

// ---------------------------------------------------------------------------------- the grouping

/// One conversation: comments on one line, in one review, oldest first.
#[derive(Debug)]
pub(crate) struct Thread {
    pub comments: Vec<PullReviewComment>,
}

impl Thread {
    /// The first comment, which carries the thread's resolved state.
    pub fn root(&self) -> &PullReviewComment {
        &self.comments[0]
    }

    pub fn resolver(&self) -> Option<&User> {
        self.root().resolver.as_ref()
    }
}

/// Every inline thread on the pull request, oldest first.
///
/// `PENDING` reviews are skipped: they are the caller's own unsubmitted draft, nobody else can
/// see them, and a thread in one cannot be replied to or resolved. A review with no comments costs
/// no request.
pub(crate) async fn load(api: &Api, slug: &RepoSlug, index: i64) -> Result<Vec<Thread>> {
    let query = gitea_client::query::RepoListPullReviewsQuery::default();
    let mut stream = api.repo().list_pull_reviews(&slug.owner, &slug.name, index, &query);
    let mut comments = Vec::new();
    while let Some(review) = stream.next().await {
        let review = review?;
        if review.state == ReviewStateType::Pending || review.comments_count == 0 {
            continue;
        }
        comments.extend(
            api.repo()
                .get_pull_review_comments(&slug.owner, &slug.name, index, review.id.get())
                .await?,
        );
    }
    Ok(group(comments))
}

/// Group comments the way Gitea's UI does: by review, path and line.
///
/// `position` and `original_position` together are the line: Gitea reports a comment on the new
/// side in the first and one on the old side in the second, so the pair distinguishes line 7 of
/// the new file from line 7 of the old.
pub(crate) fn group(mut comments: Vec<PullReviewComment>) -> Vec<Thread> {
    comments.sort_by_key(|c| c.id);
    let mut threads: Vec<Thread> = Vec::new();
    for comment in comments {
        let same = |t: &&mut Thread| {
            let r = t.root();
            r.pull_request_review_id == comment.pull_request_review_id
                && r.path == comment.path
                && r.position == comment.position
                && r.original_position == comment.original_position
        };
        match threads.iter_mut().find(same) {
            Some(thread) => thread.comments.push(comment),
            None => threads.push(Thread { comments: vec![comment] }),
        }
    }
    threads
}

/// The thread that comment `id` belongs to.
pub(crate) fn thread_of(threads: &[Thread], id: CommentId) -> Option<&Thread> {
    threads.iter().find(|t| t.comments.iter().any(|c| c.id == id.get()))
}

/// `src/lib.rs:12`, or `src/lib.rs:7 (old)` for a comment on a removed line.
pub(crate) fn location(comment: &PullReviewComment) -> String {
    let path = sanitize_line(&comment.path, false);
    match (comment.position, comment.original_position) {
        (0, 0) => path,
        (0, old) => format!("{path}:{old} (old)"),
        (new, _) => format!("{path}:{new}"),
    }
}

// --------------------------------------------------------------------------------- the selectors

/// A comment as the user named it: a bare id, or a URL that also names the pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommentRef {
    pub id: CommentId,
    /// The pull request URL the comment URL was under, without its fragment.
    pub pr_url: Option<PrSelector>,
}

impl CommentRef {
    /// `123`, or `https://host/o/r/pulls/42#issuecomment-123` (or scheme-relative, `//host/…`).
    /// Not `#123`: `#` marks a pull request number, and a comment is named by its id.
    pub fn parse(raw: &str) -> Result<Self> {
        // An address with an `@` after its `://` is refused unquoted: what it hides cannot be
        // told.
        if gitea_core::types::holds_unreadable_url(raw) {
            return Err(support::usage(
                "that value is not a comment: it holds an address with an '@', which may hide a \
                 password; pass the comment's id, or its URL without one",
            ));
        }
        // Read without the punctuation it may be quoted in (`<https://…>`).
        if written_as_address(raw) {
            let url = unwrapped(raw);
            let (pr_url, fragment) = url.split_once('#').unwrap_or((url, ""));
            let id = fragment.strip_prefix("issuecomment-").and_then(|n| n.parse().ok());
            let pr = pr_url.parse::<PrSelector>().ok();
            return match (id, pr.as_ref().map(PrSelector::named)) {
                (Some(id), Some(PrRef::Url { .. })) => Ok(Self { id, pr_url: pr }),
                _ => Err(support::usage(format!(
                    "{:?} is not a review comment URL; expected one ending in \
                     /pulls/<n>#issuecomment-<id>",
                    masked_text(&redact::typed(raw))
                ))),
            };
        }
        raw.parse().map(|id| Self { id, pr_url: None }).map_err(|e: ParseIdError| {
            support::usage(format!("{e}; expected a comment id or a comment URL"))
        })
    }
}

impl crate::args::NamesATarget for CommentRef {
    fn named_host(&self) -> Option<String> {
        self.pr_url.as_ref().and_then(crate::args::NamesATarget::named_host)
    }
}

/// The instance, repository and number a pull request URL names, once its instance is checked
/// against `host`; `None` for a selector that is not a URL.
fn url_of(selector: &PrSelector, host: &HostKey) -> Result<Option<OnInstance<IssueIndex>>> {
    match selector.named() {
        PrRef::Url(url) => url.clone().on(host).map(Some),
        PrRef::Number(_) | PrRef::Branch(_) => Ok(None),
    }
}

/// The pull request and the comments a command was given, read but not yet checked against the
/// instance the command talks to: [`Named::on`] does that.
#[derive(Debug)]
pub(crate) struct Named {
    selector: Option<PrSelector>,
    refs: Vec<CommentRef>,
}

/// The pull request selector and the comments from the positional and the comment flags, as
/// written: [`Named::on`] then checks that they are on this instance and name one pull request.
///
/// A comment URL in the pull request's slot is taken apart into both, because it is what people
/// paste. It is read from `positional` as typed, not from a selector's masked text: masking a
/// `?token=…` in the query takes the `#issuecomment-` anchor after it along with the value. Read
/// before the command connects anywhere, so a malformed comment is a usage error whatever the
/// configuration.
///
/// A refusal names `gea pr threads` for the pull request named, with the `--host` and `-R` typed.
pub(crate) fn targets(
    positional: Option<&str>,
    flagged: &[String],
    flag: &str,
    globals: &GlobalOpts,
) -> Result<Named> {
    let mut refs = flagged.iter().map(|c| CommentRef::parse(c)).collect::<Result<Vec<_>>>()?;
    // A comment URL first, so one that names no pull request gets the comment's own guidance
    // rather than the pull request selector's refusal.
    let selector =
        match positional.filter(|p| written_as_address(p) && p.contains("#issuecomment-")) {
            Some(raw) => {
                let named = CommentRef::parse(raw)?;
                let selector = named.pr_url.clone();
                refs.insert(0, named);
                selector
            }
            None => positional.map(str::parse::<PrSelector>).transpose().map_err(Error::from)?,
        };
    if refs.is_empty() {
        let list = support::Reach::of(globals).typed("pr threads");
        let list = match positional {
            Some(pr) => list.operand(pr),
            None => list,
        };
        return Err(support::usage(format!(
            "name the comment with {flag}, or pass a comment URL; `{list}` lists the ids"
        )));
    }
    Ok(Named { selector, refs })
}

/// The pull request and the comments, checked against the instance: what [`Named::on`] answers.
#[derive(Debug)]
pub(crate) struct Checked {
    /// The pull request selector for `common::find`.
    pub selector: Option<PrSelector>,
    /// The comments, in the order given.
    pub refs: Vec<CommentRef>,
    /// The repository a comment URL names when the pull request was given by number, which
    /// [`Checked::in_repo`] holds against the repository the number is resolved in.
    comment_repo: Option<(RepoSlug, IssueIndex)>,
}

impl Checked {
    /// A usage error unless the comment URLs, when the pull request was given by number, are in
    /// the repository the number is resolved in: the one the command works on (`-R` or the
    /// checkout), which need not be the URL's. The number agrees with the URL's, but the comment
    /// ids would then be looked up, and written to, on a different pull request. Needs no
    /// request, so it is called before the pull request is looked up.
    pub(crate) fn in_repo(&self, rt: &Runtime, globals: &GlobalOpts) -> Result<()> {
        match &self.comment_repo {
            Some(_) => self.in_slug(&rt.repo(globals)?.slug),
            None => Ok(()),
        }
    }

    /// [`Checked::in_repo`], for a number resolved in `here`.
    fn in_slug(&self, here: &RepoSlug) -> Result<()> {
        match &self.comment_repo {
            Some((slug, index)) if !slug.same_repo(here) => Err(support::usage(format!(
                "the comment URL is on {slug}#{index}, but pull request #{index} is looked up \
                 in {here}; pass the comment URL alone, or -R {slug}"
            ))),
            Some(_) | None => Ok(()),
        }
    }
}

impl Named {
    /// The pull request selector for `common::find`, and the comments, once every URL among
    /// them is checked against `host` and they all name one pull request.
    ///
    /// Every URL, the selector's and each comment's, must be on `host`, and none written with
    /// `https://` when `web_base`, where the command reaches it, is plain http: a comment URL on another
    /// instance is refused as a pull request URL there is, rather than its id looked up on this
    /// one. Everything that names the pull request must agree. Two comment URLs on different
    /// pull requests, or a URL against a different number, are refused rather than letting one
    /// silently win. A *branch* next to a comment URL is refused outright: telling whether they
    /// agree would take a lookup, and passing both is never needed.
    ///
    /// A number next to a comment URL is held to the URL's repository too, by
    /// [`Checked::in_repo`] before the number is looked up.
    pub(crate) fn on(self, host: &HostKey, web_base: &str) -> Result<Checked> {
        let Self { selector, refs } = self;
        // Each URL written with `https://` is refused when the command reaches its instance at
        // `web_base` over plain http, as a pull request URL is: the token would go in the clear.
        for url in refs.iter().filter_map(|r| r.pr_url.as_ref()).chain(selector.as_ref()) {
            if matches!(url.named(), PrRef::Url(_)) {
                gitea_core::types::refuse_plain_http(url.as_str(), url.as_str(), web_base)?;
            }
        }
        let mut urls = Vec::new();
        for url in refs.iter().filter_map(|r| r.pr_url.as_ref()) {
            urls.push(url_of(url, host)?);
        }
        let chosen = match selector.as_ref() {
            Some(chosen) => Some((chosen, url_of(chosen, host)?)),
            None => None,
        };

        // One pull request: the same instance, compared as host keys, and the same repository,
        // compared as Gitea compares them (`Them/Proj` is `them/proj`).
        let same =
            |a: &Option<OnInstance<IssueIndex>>, b: &Option<OnInstance<IssueIndex>>| match (a, b) {
                (Some(a), Some(b)) => {
                    a.host == b.host && a.slug.same_repo(&b.slug) && a.page == b.page
                }
                (None, None) => true,
                (Some(_), None) | (None, Some(_)) => false,
            };
        let Some((first, rest)) = urls.split_first() else {
            return Ok(Checked { selector, refs, comment_repo: None });
        };
        if rest.iter().any(|u| !same(u, first)) {
            return Err(support::usage("the comment URLs are on different pull requests"));
        }
        let Some((chosen, checked)) = chosen else {
            let url = refs.iter().find_map(|r| r.pr_url.clone());
            return Ok(Checked { selector: url, refs, comment_repo: None });
        };
        let (agrees, comment_repo) = match chosen.named() {
            PrRef::Url(_) => (same(&checked, first), None),
            PrRef::Number(index) => (
                first.as_ref().is_some_and(|u| u.page == *index),
                first.as_ref().map(|u| (u.slug.clone(), u.page)),
            ),
            PrRef::Branch(_) => (false, None),
        };
        if !agrees {
            return Err(support::usage(format!(
                "{chosen} and the comment URL name different pull requests; pass one of them"
            )));
        }
        Ok(Checked { selector, refs, comment_repo })
    }
}

// ------------------------------------------------------------------------------------- rendering

/// Threads, each headed by its location, its first comment's id and its state.
///
/// Not a `Table`, for the reason `pr view --comments` gives: the bodies are prose, and a table
/// would truncate the text the command is run to read. Bodies and paths are sanitised the way
/// `pr diff` sanitises a diff — both are text somebody else chose.
pub(crate) fn render(threads: &[Thread], term: &Term) -> String {
    let dim = style_by_name("gray").unwrap_or_default();
    let bold = style_by_name("bold").unwrap_or_default();
    let green = style_by_name("green").unwrap_or_default();
    let yellow = style_by_name("yellow").unwrap_or_default();
    let mut out = String::new();
    for (n, thread) in threads.iter().enumerate() {
        if n > 0 {
            out.push('\n');
        }
        let root = thread.root();
        out.push_str(&paint(term, bold, &location(root)));
        out.push_str(&paint(term, dim, &format!(" · comment {} · ", root.id)));
        out.push_str(&match thread.resolver() {
            Some(who) => paint(term, green, &format!("resolved by {}", defang_line(&who.login))),
            None => paint(term, yellow, "unresolved"),
        });
        out.push('\n');
        for line in hunk_tail(&root.diff_hunk) {
            out.push_str(&paint(term, dim, &format!("  │ {}\n", sanitize(line, false))));
        }
        for comment in &thread.comments {
            let who = comment.user.as_ref().map(|u| u.login.as_str()).unwrap_or_default();
            let when = support::render::ago(comment.created_at.as_ref(), Blank::Empty);
            let meta = if when.is_empty() {
                format!(" • comment {}\n", comment.id)
            } else {
                format!(" • {when} • comment {}\n", comment.id)
            };
            out.push_str(&format!("  {}", paint(term, bold, &defang_line(who))));
            out.push_str(&paint(term, dim, &meta));
            for line in sanitize(&comment.body, false).lines() {
                out.push_str(&format!("    {line}\n"));
            }
        }
    }
    out
}

/// The last three lines of a hunk — the line commented on, and two of context above it.
///
/// Gitea's hunk ends at the commented line, so the tail is the part worth showing; the whole hunk
/// can run to dozens of lines.
fn hunk_tail(hunk: &str) -> Vec<&str> {
    let lines: Vec<&str> = hunk.lines().filter(|l| !l.starts_with("@@")).collect();
    lines[lines.len().saturating_sub(3)..].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use gitea_core::http::transport::Canned;

    /// **Security.** Bug this prevents: a path holding a newline or a carriage return forging a
    /// line of its own in a thread's header.
    #[test]
    fn a_location_is_one_line() {
        let c = PullReviewComment {
            path: "a.rs\r\nfake.rs".to_owned(),
            position: 3,
            ..PullReviewComment::default()
        };
        assert_eq!(location(&c), "a.rs^M^Jfake.rs:3");
    }

    /// Bug this prevents: the headline quoting prose as if it were a name, `there is no review
    /// comment "7 on #12"`. The id is the comment's; the pull request is the hint.
    #[test]
    fn a_comment_that_starts_no_thread_is_named_by_its_id() {
        let found = common::Found {
            slug: RepoSlug::new("o", "r"),
            pr: gitea_model::PullRequest { number: IssueIndex::new(12), ..Default::default() },
        };
        let e = not_a_thread(CommentId::new(7), &found);
        let gitea_core::ErrorKind::ResourceNotFound { id, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(id, "7");
        let text = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(!text.contains('"'), "{text}");
        assert!(text.contains("no review thread on #12 holds comment 7"), "{text}");
    }

    fn comment(
        id: i64,
        review: i64,
        path: &str,
        new: u64,
        old: u64,
        who: &str,
    ) -> PullReviewComment {
        PullReviewComment {
            id,
            pull_request_review_id: review,
            path: path.to_owned(),
            position: new,
            original_position: old,
            body: format!("comment {id}"),
            user: Some(User { login: who.to_owned(), ..User::default() }),
            ..PullReviewComment::default()
        }
    }

    fn resolved(mut c: PullReviewComment, by: &str) -> PullReviewComment {
        c.resolver = Some(User { login: by.to_owned(), ..User::default() });
        c
    }

    /// Bug this prevents: a reply by the pull request's author shown as a thread of its own. It
    /// lands in the reviewer's review on the same line, and that is what makes it one conversation.
    #[test]
    fn a_reply_joins_its_thread_and_a_second_review_starts_another() {
        let threads = group(vec![
            comment(6, 1, "f.txt", 2, 0, "bob"),
            comment(2, 1, "f.txt", 2, 0, "bob"),
            comment(4, 1, "f.txt", 2, 0, "alice"),
            comment(8, 2, "f.txt", 2, 0, "carol"),
            comment(9, 1, "f.txt", 3, 0, "bob"),
        ]);
        let ids: Vec<Vec<i64>> =
            threads.iter().map(|t| t.comments.iter().map(|c| c.id).collect()).collect();
        assert_eq!(ids, vec![vec![2, 4, 6], vec![8], vec![9]]);
    }

    /// Line 7 of the old file and line 7 of the new one are different lines.
    #[test]
    fn the_old_and_new_side_of_the_same_number_are_different_threads() {
        let threads =
            group(vec![comment(1, 1, "f.txt", 7, 0, "bob"), comment(2, 1, "f.txt", 0, 7, "bob")]);
        assert_eq!(threads.len(), 2);
        assert_eq!(location(threads[0].root()), "f.txt:7");
        assert_eq!(location(threads[1].root()), "f.txt:7 (old)");
    }

    /// Bug this prevents — measured on Gitea 28.1: resolving a reply sets a resolver on the reply
    /// and leaves the conversation open, because the UI reads the first comment only. Any id in a
    /// thread must find the thread, and the thread's state must be its first comment's.
    #[test]
    fn any_comment_names_the_thread_and_only_the_first_carries_its_state() {
        let threads = group(vec![
            comment(2, 1, "f.txt", 2, 0, "bob"),
            resolved(comment(4, 1, "f.txt", 2, 0, "alice"), "alice"),
        ]);
        let thread = thread_of(&threads, CommentId::new(4)).expect("the reply's thread");
        assert_eq!(thread.root().id, 2);
        assert!(thread.resolver().is_none(), "a resolved reply does not resolve the thread");
        assert!(thread_of(&threads, CommentId::new(99)).is_none());
    }

    #[test]
    fn a_comment_is_named_by_id_or_by_the_url_the_web_ui_gives_it() {
        assert_eq!(
            CommentRef::parse("123").unwrap(),
            CommentRef { id: CommentId::new(123), pr_url: None }
        );
        let e = CommentRef::parse("#123").unwrap_err();
        assert!(e.to_string().contains("pull request number"), "{e}");
        let url = CommentRef::parse("https://git.example.org/o/r/pulls/42#issuecomment-7").unwrap();
        assert_eq!(url.id, CommentId::new(7));
        assert_eq!(
            url.pr_url.as_ref().map(PrSelector::as_str),
            Some("https://git.example.org/o/r/pulls/42")
        );
        for bad in ["abc", "https://git.example.org/o/r/pulls/42", "https://x/o/r#issuecomment-1"] {
            assert_eq!(CommentRef::parse(bad).unwrap_err().exit_code(), 2, "{bad}");
        }
    }

    /// Bug this prevents: a comment URL in the pull request's slot that names no pull request
    /// (an issue's comment) refused by the pull request selector, with none of the comment's
    /// own guidance about the URL it wants.
    #[test]
    fn a_comment_url_positional_gets_the_comment_guidance() {
        let globals = GlobalOpts::default();
        let e = targets(
            Some("https://git.example.org/o/r/issues/42#issuecomment-7"),
            &[],
            "--comment",
            &globals,
        )
        .unwrap_err();
        assert!(e.to_string().contains("review comment URL"), "{e}");
    }

    /// A scheme-relative comment URL is a comment URL, as it is a pull request URL everywhere
    /// else, in either slot.
    #[test]
    fn a_scheme_relative_comment_url_is_a_comment_url() {
        let url = "//h/o/r/pulls/42#issuecomment-7";
        let parsed = CommentRef::parse(url).unwrap();
        assert_eq!(parsed.id, CommentId::new(7));
        assert_eq!(parsed.pr_url.as_ref().map(PrSelector::as_str), Some("//h/o/r/pulls/42"));
        let (pr, refs) = on(Some(url), &[], "--to").unwrap();
        assert_eq!((typed(pr.as_ref()), ids(&refs)), (Some("//h/o/r/pulls/42"), vec![7]));
    }

    /// Bug this prevents: a comment URL whose query carries a secret (`?token=…`) not read as a
    /// comment URL in the pull request's slot. The slot was read from the masked text, where
    /// masking the query's value had swallowed the `#issuecomment-` anchor after it.
    #[test]
    fn a_comment_url_with_a_secret_query_is_read_from_what_was_typed() {
        use std::sync::Arc;

        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let pr = r#"{"number":1,"html_url":"https://forge.test/o/r/pulls/1"}"#;
        let fake = Arc::new(testing::on(
            testing::on(
                FakeTransport::new().fallback(Canned::json(200, "[]")),
                "GET",
                "/api/v1/repos/o/r/pulls/1",
                Canned::json(200, pr),
            ),
            "POST",
            "/api/v1/repos/o/r/pulls/1/comments/2/replies",
            Canned::json(200, r#"{"id":3,"html_url":"https://forge.test/o/r/pulls/1"}"#),
        ));
        let url = "https://forge.test/o/r/pulls/1?token=abc#issuecomment-2";
        testing::run_argv(&["pr", "reply", url, "-b", "hi"], fake.clone(), testing::checkout)
            .expect("a reply to comment 2");
        let posted = testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/1/comments/2/replies");
        assert_eq!(posted.len(), 1, "{:?}", fake.calls());
    }

    /// Bug this prevents: a refused comment echoing the password of the URL it was typed as.
    #[test]
    fn a_refused_comment_is_quoted_masked() {
        for bad in [
            "https://user:pass@h/o/r/pulls/42",
            "https://user:pass@h/o/r/issues/1#issuecomment-2",
            "user:pass@h/o/r/pulls/1#issuecomment-2",
            " //user:pass@h/o/r/pulls/1#issuecomment-x",
            "<https://user:pass@h/o/r/issues/1#issuecomment-2>",
        ] {
            let e = CommentRef::parse(bad).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{bad}: {e}");
            assert!(!e.to_string().contains(":pass"), "{bad}: {e}");
            // A URL with an `@` after its `://` is not quoted at all; one without a scheme,
            // masked.
            let said = e.to_string();
            let unquoted = said.contains("holds an address with an '@'") && !said.contains("h/o/r");
            assert!(unquoted || said.contains("<redacted>@h/o/r"), "{bad}: {e}");
        }
    }

    /// A comment URL quoted in the punctuation it was pasted with (`<https://…>`) is the comment
    /// URL inside it, in either slot, rather than an id that fails to parse.
    #[test]
    fn a_wrapped_comment_url_is_the_url_inside() {
        let url = "<https://h/o/r/pulls/42#issuecomment-7>";
        let parsed = CommentRef::parse(url).unwrap();
        assert_eq!(parsed.id, CommentId::new(7));
        assert_eq!(parsed.pr_url.as_ref().map(PrSelector::as_str), Some("https://h/o/r/pulls/42"));
        let (pr, refs) = on(Some(url), &[], "--to").unwrap();
        assert_eq!((typed(pr.as_ref()), ids(&refs)), (Some("https://h/o/r/pulls/42"), vec![7]));
    }

    fn ids(refs: &[CommentRef]) -> Vec<i64> {
        refs.iter().map(|r| r.id.get()).collect()
    }

    fn typed(pr: Option<&PrSelector>) -> Option<&str> {
        pr.map(PrSelector::as_str)
    }

    /// [`targets`], checked against `h`, the instance the tests' URLs are on.
    fn on(
        positional: Option<&str>,
        flagged: &[String],
        flag: &str,
    ) -> Result<(Option<PrSelector>, Vec<CommentRef>)> {
        let checked = targets(positional, flagged, flag, &GlobalOpts::default())?
            .on(&HostKey::parse("h").expect("a host"), "https://h")?;
        Ok((checked.selector, checked.refs))
    }

    /// Bug this prevents: a comment URL written with `https://` taken by a command that reaches
    /// its instance over plain http, so the token went in the clear to someone who asked for
    /// TLS. Every URL among them is refused so, the comments' as the pull request's.
    #[test]
    fn a_comment_url_over_https_is_refused_on_plain_http() {
        let h = HostKey::parse("h").expect("a host");
        for (positional, flagged) in [
            (None, vec!["https://h/o/r/pulls/1#issuecomment-5".to_owned()]),
            (Some("1"), vec!["https://h/o/r/pulls/1#issuecomment-5".to_owned()]),
            (Some("https://h/o/r/pulls/1#issuecomment-5"), vec![]),
        ] {
            let named = targets(positional, &flagged, "--to", &GlobalOpts::default()).unwrap();
            let e = named.on(&h, "http://h").unwrap_err();
            assert!(e.to_string().contains("over plain http"), "{positional:?} {flagged:?}: {e}");
            let named = targets(positional, &flagged, "--to", &GlobalOpts::default()).unwrap();
            named.on(&h, "https://h").unwrap();
        }
    }

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    /// `gh`'s shape: the pull request is the positional, inferred when absent, and the comment is
    /// a flag.
    #[test]
    fn the_pull_request_is_the_positional_and_the_comment_a_flag() {
        let (pr, refs) = on(Some("42"), &strings(&["123", "130"]), "--comment").unwrap();
        assert_eq!((typed(pr.as_ref()), ids(&refs)), (Some("42"), vec![123, 130]));
        let (pr, refs) = on(None, &strings(&["123"]), "--to").unwrap();
        assert_eq!((pr, ids(&refs)), (None, vec![123]));
        let e = on(Some("42"), &[], "--to").unwrap_err();
        assert!(e.to_string().contains("--to"), "{e}");
    }

    /// A pasted comment URL is both arguments at once, in either slot.
    #[test]
    fn a_comment_url_names_the_pull_request_and_the_comment() {
        let url = "https://h/o/r/pulls/1#issuecomment-2";
        let (pr, refs) = on(Some(url), &[], "--to").unwrap();
        assert_eq!((typed(pr.as_ref()), ids(&refs)), (Some("https://h/o/r/pulls/1"), vec![2]));
        let (pr, refs) = on(None, &strings(&[url, "5"]), "--comment").unwrap();
        assert_eq!((typed(pr.as_ref()), ids(&refs)), (Some("https://h/o/r/pulls/1"), vec![2, 5]));
        let (pr, _) = on(Some("1"), &strings(&[url]), "--comment").unwrap();
        assert_eq!(typed(pr.as_ref()), Some("1"), "a number that agrees with the URL stands");
    }

    /// Two names for the pull request that disagree must not quietly pick one.
    #[test]
    fn disagreeing_names_for_the_pull_request_are_refused() {
        let one = "https://h/o/r/pulls/1#issuecomment-2";
        let three = "https://h/o/r/pulls/3#issuecomment-4";
        assert!(on(None, &strings(&[one, three]), "--comment").is_err());
        assert!(on(Some("9"), &strings(&[one]), "--comment").is_err());
        assert!(on(Some(one), &strings(&[three]), "--comment").is_err());
        assert!(on(Some("my-branch"), &strings(&[one]), "--comment").is_err());
    }

    /// Bug this prevents: one pull request refused as two because its URLs spelled the owner or
    /// the repository in different case, which Gitea ignores.
    #[test]
    fn urls_naming_one_pull_request_in_different_case_agree() {
        let lower = "https://h/them/proj/pulls/1#issuecomment-2";
        let upper = "https://h/Them/PROJ/pulls/1#issuecomment-3";
        let (_, refs) = on(None, &strings(&[lower, upper]), "--comment").unwrap();
        assert_eq!(ids(&refs), vec![2, 3]);
        let (pr, _) = on(Some("https://h/THEM/proj/pulls/1"), &strings(&[lower]), "--to").unwrap();
        assert_eq!(typed(pr.as_ref()), Some("https://h/THEM/proj/pulls/1"));
    }

    /// Bug this prevents: a comment URL on another instance taken for a comment on this one. The
    /// selector's instance was checked and the comments' were not, so a comment id from
    /// `other.example` was resolved, or replied to, on this instance's same-named pull request.
    #[test]
    fn a_comment_url_on_another_instance_is_refused_wherever_it_is() {
        let here = "https://h/o/r/pulls/1#issuecomment-2";
        for other in [
            "https://other.example/o/r/pulls/1#issuecomment-3",
            "https://h:3000/o/r/pulls/1#issuecomment-3",
            "https://h/sub/o/r/pulls/1#issuecomment-3",
        ] {
            for (pr, flagged) in [
                (None, vec![other]),
                (Some("1"), vec![other]),
                (None, vec![here, other]),
                (Some(here), vec![other]),
                (Some(other), vec![]),
                (Some(other), vec!["5"]),
            ] {
                let e = on(pr, &strings(&flagged), "--comment").unwrap_err();
                assert_eq!(e.exit_code(), 2, "{other}: {e}");
                assert!(e.to_string().contains("add --host"), "{other} {flagged:?}: {e}");
            }
        }
        // The same instance, spelled with its default port and another letter case, is this one.
        let same = "https://H:443/o/r/pulls/1#issuecomment-3";
        let (_, refs) = on(None, &strings(&[here, same]), "--comment").unwrap();
        assert_eq!(ids(&refs), vec![2, 3]);
    }

    /// Bug this prevents: `pr resolve 1 --comment <URL>` with the URL on `them/proj` and the
    /// checkout (or `-R`) on `o/r`. The numbers agree, so the pair passed, and the comment id was
    /// looked up, and resolved, on `o/r`'s pull request 1. It is refused before any write.
    #[test]
    fn a_number_next_to_a_comment_url_must_resolve_in_the_urls_repository() {
        use std::sync::Arc;

        use gitea_core::http::FakeTransport;
        use gitea_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let url = "https://h/them/proj/pulls/1#issuecomment-2";
        let checked = targets(Some("1"), &strings(&[url]), "--comment", &GlobalOpts::default())
            .and_then(|n| n.on(&HostKey::parse("h").expect("a host"), "https://h"))
            .expect("the numbers agree");
        let e = checked.in_slug(&RepoSlug::new("o", "r")).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("-R them/proj"), "{e}");
        checked
            .in_slug(&RepoSlug::new("Them", "PROJ"))
            .expect("the same repository, as Gitea compares");

        let pr = r#"{"number":1,"html_url":"https://forge.test/o/r/pulls/1"}"#;
        for argv in [
            &[
                "pr",
                "resolve",
                "1",
                "--comment",
                "https://forge.test/them/proj/pulls/1#issuecomment-2",
            ][..],
            &[
                "pr",
                "reply",
                "1",
                "--to",
                "https://forge.test/them/proj/pulls/1#issuecomment-2",
                "-b",
                "hi",
            ][..],
        ] {
            let fake = Arc::new(testing::on(
                FakeTransport::new().fallback(Canned::json(200, "[]")),
                "GET",
                "/api/v1/repos/o/r/pulls/1",
                Canned::json(200, pr),
            ));
            let e = testing::run_argv(argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            assert!(e.to_string().contains("-R them/proj"), "{argv:?}: {e}");
            // The repository a number resolves in is known without asking the server, so the
            // refusal costs no request at all.
            assert_eq!(fake.call_count(), 0, "{argv:?} sent {:?}", fake.calls());
        }
    }

    #[test]
    fn the_filters_read_the_threads_state() {
        let open = Thread { comments: vec![comment(1, 1, "f", 1, 0, "bob")] };
        let done = Thread { comments: vec![resolved(comment(2, 1, "f", 2, 0, "bob"), "al")] };
        let args =
            |unresolved, resolved| ThreadsArgs { pr: None, unresolved, resolved, review: None };
        assert!(keep(&open, &args(false, false)) && keep(&done, &args(false, false)));
        assert!(keep(&open, &args(true, false)) && !keep(&done, &args(true, false)));
        assert!(!keep(&open, &args(false, true)) && keep(&done, &args(false, true)));
    }

    /// Skips the draft and the comment-less reviews without a request, and asks for the rest.
    #[tokio::test]
    async fn only_submitted_reviews_with_comments_are_fetched() {
        let reviews = r#"[
            {"id":1,"state":"COMMENT","comments_count":2},
            {"id":2,"state":"PENDING","comments_count":1},
            {"id":3,"state":"APPROVED","comments_count":0}]"#;
        let comments = r#"[
            {"id":11,"pull_request_review_id":1,"path":"a.rs","position":3,"body":"why"},
            {"id":12,"pull_request_review_id":1,"path":"a.rs","position":3,"body":"because"}]"#;
        let fake = testing::on(
            testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls/42/reviews",
                testing::one_page(reviews),
            ),
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/1/comments",
            Canned::json(200, comments),
        );
        let fake = std::sync::Arc::new(fake);
        let threads =
            load(&testing::api(fake.clone()), &RepoSlug::new("o", "r"), 42).await.unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].comments.len(), 2);
        let asked: Vec<String> =
            fake.calls().into_iter().map(|c| c.path).filter(|p| p.contains("/reviews")).collect();
        assert_eq!(
            asked,
            ["/api/v1/repos/o/r/pulls/42/reviews", "/api/v1/repos/o/r/pulls/42/reviews/1/comments"]
        );
    }

    #[test]
    fn threads_snapshot_for_a_terminal() {
        let mut root = comment(2, 1, "src/lib.rs", 12, 0, "bob");
        root.body = "this unwrap panics on an empty input".to_owned();
        root.diff_hunk =
            "@@ -10,2 +10,3 @@\n fn parse(s: &str) {\n     let x = 1;\n+    s.parse().unwrap()\n"
                .to_owned();
        let mut reply = comment(4, 1, "src/lib.rs", 12, 0, "alice");
        reply.body = "fixed in 4f2e1c9".to_owned();
        let mut old = resolved(comment(8, 2, "README.md", 0, 3, "carol"), "alice");
        old.body = "why remove this?".to_owned();
        let threads = group(vec![root, reply, old]);
        insta::assert_snapshot!(render(&threads, &Term::tty(80)));
    }

    /// Review text is somebody else's, and this prints it to a terminal.
    #[test]
    fn bodies_and_paths_are_sanitised() {
        let mut hostile = comment(1, 1, "a\x1b]0;x\x07.rs", 1, 0, "eve");
        hostile.body = "\x1b[2Jgotcha".to_owned();
        let out = render(&group(vec![hostile]), &Term::tty(80));
        assert!(!out.contains('\x1b'), "{out:?}");
    }

    /// `--review ID` reads that review's comments alone (one request, pending ones included),
    /// rather than every submitted review's.
    #[test]
    fn threads_review_filter_keeps_one_reviews_comments() {
        let pr = r#"{"number":5,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
        let mine = r#"[{"id":31,"pull_request_review_id":12,"path":"a.rs","position":2,"original_position":0,"body":"mine","user":{"login":"me"}}]"#;
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            Canned::json(200, pr),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/5/reviews/12/comments",
            Canned::json(200, mine),
        );
        let f = std::sync::Arc::new(f);
        let (result, out) = testing::run_captured(
            &["pr", "threads", "5", "-R", "o/r", "--review", "12", "--json", "id,body"],
            f.clone(),
            testing::checkout,
        );
        result.unwrap();
        assert!(out.contains("\"mine\"") && out.contains("31"), "{out}");
        assert!(testing::calls(&f, "GET", "/api/v1/repos/o/r/pulls/5/reviews").is_empty());
    }
}
