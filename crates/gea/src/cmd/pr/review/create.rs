//! `gea pr review [PR]` — approve, comment, request changes, or start a pending review.
//!
//! Gitea takes the verdict as one `event` value (`APPROVED`, `COMMENT`, `REQUEST_CHANGES`,
//! `PENDING`), so the `gh`-shaped flags are aliases for it and are mutually exclusive by
//! declaration rather than by a runtime check.
//!
//! One rule the API enforces and nothing in the flags suggests: **`REQUEST_CHANGES` and `COMMENT`
//! require a body.** An empty one is a 422 whose message is not obvious, so it is caught here with
//! a prompt on a terminal and an error naming the flag without one. Inline comments count as the
//! words: Gitea's rule is "a body or a comment", so `--line` alone is a complete review. A
//! **pending** review — a draft only its author sees, finished later with `gea pr review submit`
//! — is held to the same rule (measured on 28.4).
//!
//! **A verdict never publishes a draft.** Gitea folds any review that is not pending into the
//! author's pending review, if there is one, and publishes it with that verdict and the new body
//! (`SubmitReview`, 28.4). A draft started in the browser or with `--pending` would go out
//! unfinished, so a verdict is refused while one exists, naming it and `gea pr review submit`.
//! A `--pending` review is added to the draft, keeping its body unless a new one is given: Gitea
//! replaces the body with the one sent. The draft keeps its commit too, and new comments on a head
//! that has moved since are confirmed first (`--yes`); a `--pending` that adds nothing is refused.
//!
//! # Inline comments
//!
//! Four sources, one shape ([`LineComment`]):
//!
//! * `--line PATH:LINE=TEXT` (and `--old-line` for a removed line);
//! * `--comments-file FILE`, a JSON array ([`super::comments_file`]);
//! * `--in-editor`: the diff opens in your editor and you write comments under its lines
//!   ([`super::diff_review`]).
//!
//! They travel in the review's own `comments` array — Gitea has no route that adds one to an
//! existing review. With no verdict flag they make a `COMMENT` review, the one verdict that cannot
//! be a mistake.
//!
//! **A review is of the code it was written on.** It is sent against `--commit`, or the head read
//! before any editor opened, never left for Gitea to fill in with the head on arrival: a push
//! while the review was being written makes it stale rather than an approval of unseen code.
//!
//! Each path is checked against the files the pull request changes before anything is sent.
//! Gitea answers 200 to a comment on a path the diff does not contain, and files it where no view
//! will ever show it (measured on 28.1), so without the check a typo is a comment that silently
//! never existed.

use crate::output::table::{Cell, defang_line};
use std::path::PathBuf;

use clap::Args as ClapArgs;
use futures::StreamExt;
use gitea_client::Api;
use gitea_core::config::HostKey;
use gitea_core::types::ids::ReviewId;
use gitea_core::types::{AbbrevSha, RepoSlug};
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::{CreatePullReviewComment, CreatePullReviewOptions, PullReview, ReviewStateType};

use super::super::{common, threads};
use super::{Verdict, comments_file, diff_review, needs_body};
use crate::args::{PrSelector, Refusal, YesArg};
use crate::cmd::support::interact::{self, Needed};
use crate::cmd::support::value_file::{self, FileArg, Shape};
use crate::cmd::support::{self, BodyOpts, Emit, Ext, Interact, resolve, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

// No doc comment on the struct on purpose: `pr review` flattens it, and clap would make it the
// group's `about`. Its implicit argument group is skipped: it would share the name `Args` with
// the group's own.
#[derive(Debug, ClapArgs)]
#[group(skip)]
// No title here: the editor buffer is the body whole, so `-e` says so.
#[command(mut_arg("editor", |a| a.help(support::WHOLE_BUFFER_HELP)))]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub verdict: Verdict,

    /// Start a pending review, finished later with `gea pr review submit`
    #[arg(long, conflicts_with_all = ["approve", "comment", "request_changes"])]
    pub pending: bool,

    /// Comment on a line of the new version: PATH:LINE=TEXT. Repeatable
    #[arg(long = "line", value_name = "PATH:LINE=TEXT", value_parser = parse_new_line)]
    pub lines: Vec<LineComment>,

    /// Comment on a line of the old version, for a removed line: PATH:LINE=TEXT. Repeatable
    #[arg(long = "old-line", value_name = "PATH:LINE=TEXT", value_parser = parse_old_line)]
    pub old_lines: Vec<LineComment>,

    /// Inline comments from a JSON file (or - for stdin):
    /// [{"path","body","new_position"|"old_position"}]
    #[arg(long, value_name = "FILE")]
    pub comments_file: Option<FileArg>,

    /// Write inline comments in your editor, on the diff itself (the head's, so not with --commit)
    #[arg(long, conflicts_with_all = ["editor", "lines", "old_lines", "comments_file", "commit"])]
    pub in_editor: bool,

    /// Review this commit instead of the head
    #[arg(long, value_name = "SHA", value_parser = crate::args::refusing::<AbbrevSha>)]
    pub commit: Option<AbbrevSha>,

    #[command(flatten)]
    pub body: BodyOpts,

    #[command(flatten)]
    pub yes: YesArg,
}

/// Which version of the file a comment is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The new version: an added or unchanged line, numbered as the pull request leaves it.
    New,
    /// The old version: a removed line, numbered as the base had it.
    Old,
}

/// One inline comment, however it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineComment {
    pub path: String,
    pub line: i64,
    pub body: String,
    pub side: Side,
}

fn parse_new_line(raw: &str) -> std::result::Result<LineComment, Refusal> {
    parse_line_comment(raw, Side::New)
}

fn parse_old_line(raw: &str) -> std::result::Result<LineComment, Refusal> {
    parse_line_comment(raw, Side::Old)
}

/// `PATH:LINE=TEXT`, split at the first `=` and then at the last `:` before it.
///
/// That order is what lets the text contain both characters freely, which review prose does; the
/// cost is a path containing `=`, which nobody has.
fn parse_line_comment(raw: &str, side: Side) -> std::result::Result<LineComment, Refusal> {
    let shape = || Refusal::new(format!("{raw:?} is not PATH:LINE=TEXT"));
    let (spec, body) = raw.split_once('=').ok_or_else(shape)?;
    let (path, line) = spec.rsplit_once(':').ok_or_else(shape)?;
    let line: i64 = line.trim().parse().map_err(|_| shape())?;
    if path.is_empty() || line < 1 {
        return Err(Refusal::new(format!(
            "{raw:?}: the path must be non-empty and the line at least 1"
        )));
    }
    if body.trim().is_empty() {
        return Err(Refusal::new(format!(
            "{raw:?}: an inline comment needs some text after the ="
        )));
    }
    Ok(LineComment { path: path.to_owned(), line, body: body.to_owned(), side })
}

/// What the command line alone decides, before the runtime exists: the verdict (unless the
/// editor session will ask for it) and the inline comments from flags and the JSON file.
#[derive(Debug)]
pub struct Checked {
    event: Option<ReviewStateType>,
    comments: Vec<LineComment>,
    /// The head an editor review's lines are on (`--commit` cannot be given with it).
    pinned: Option<String>,
    /// What stood in for an editor review's pull ref ([`Edited::ref_state`]).
    ref_state: RefState,
}

impl Checked {
    pub fn of(args: &Args) -> Result<Self> {
        let body_file = args.body.body_file.as_deref().and_then(|p| p.parse::<FileArg>().ok());
        value_file::one_stdin(&[
            ("-F/--body-file", body_file.as_ref()),
            ("--comments-file", args.comments_file.as_ref()),
        ])?;
        let mut comments: Vec<LineComment> =
            args.lines.iter().chain(&args.old_lines).cloned().collect();
        if let Some(file) = &args.comments_file {
            let text = value_file::read_value("--comments-file", file, Shape::Verbatim)?;
            comments.extend(comments_file::parse(&text)?);
        }
        let event = event_of(args, !comments.is_empty())?;
        Ok(Self { event, comments, pinned: None, ref_state: RefState::Read })
    }
}

/// Which verdict was asked for: `--pending`, a verdict flag, or (inline comments and nothing
/// else) a comment. `None` only under `--in-editor`, which asks once the comments are written.
fn event_of(args: &Args, inline: bool) -> Result<Option<ReviewStateType>> {
    if args.pending {
        return Ok(Some(ReviewStateType::Pending));
    }
    match args.verdict.chosen() {
        Some(event) => Ok(Some(event)),
        None if inline => Ok(Some(ReviewStateType::Comment)),
        None if args.in_editor => Ok(None),
        None => args.verdict.required().map(Some),
    }
}

pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    checked: Checked,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    // Read once, so its notice (when it cannot be read) is said once.
    let login = super::lifecycle::whoami(&api).await?;
    let me = &login;
    let unchecked = Unchecked::default();
    if !args.in_editor {
        return send(rt, globals, args, (&api, &found, me, &unchecked), checked, emit).await;
    }
    let event = checked.event;
    // A verdict given with the flags is refused over a pending draft, and `--pending` over two
    // of mine, before the editor opens, so nobody writes comments only to have them refused.
    // (Asked for later, the verdict is checked once made.)
    // Without a login, a draft in view and no body given, the review is refused once the
    // comments are written (its body cannot be kept): refused before, then. Listed once.
    let unbodied = login.me().is_none() && !args.body.given();
    let in_view = match &event {
        Some(event) => drafted(&api, &found, rt.host(), event, me, (args, 0)).await?,
        None if unbodied => super::lifecycle::my_drafts(&api, &found, &login).await?,
        None => Vec::new(),
    };
    if let Some(draft) = in_view.first().filter(|_| unbodied) {
        return Err(no_body_without_login(draft.id, found.pr.number, true));
    }
    let edited = edit_on_diff(rt, &api, &found, &unchecked).await?;
    if nothing_to_send(edited.comments.is_empty(), event.is_none(), args.body.given()) {
        support::note(rt.term(), "no comments were written and no verdict given; nothing to send");
        return Ok(());
    }
    // Whatever fails from here on (the verdict prompt, a path outside the diff, a refused body,
    // the server), the comments just written are kept and named in the error.
    let sent = async {
        let event = match event {
            Some(event) => event,
            None => ask_verdict()?,
        };
        let (pinned, ref_state) = (edited.commit, edited.ref_state);
        let checked = Checked { event: Some(event), comments: edited.comments, pinned, ref_state };
        send(rt, globals, args, (&api, &found, me, &unchecked), checked, emit).await
    };
    sent.await.map_err(|e| {
        keep_draft_on(e, ("your review comments", true), || {
            save_draft(rt, &found, &edited.text, "diff")
        })
    })
}

/// Whether an editor review has nothing to send: no comment written, no verdict, and no body
/// given with `-b`/`-F` (a body is something to send, so its verdict is asked for instead).
fn nothing_to_send(no_comments: bool, no_verdict: bool, body_given: bool) -> bool {
    no_comments && no_verdict && !body_given
}

/// `err`, naming where `what` (text typed in an editor or a prompt) was saved. A dry run's
/// withheld write lost nothing, and is returned as it is.
pub(super) fn keep_draft_on(
    mut err: Error,
    (what, plural): (&str, bool),
    keep: impl FnOnce() -> Option<PathBuf>,
) -> Error {
    if gitea_core::dry_run::withheld(&err) {
        return err;
    }
    let Some(path) = keep() else { return err };
    let verb = if plural { "are" } else { "is" };
    let saved = format!("{what} {verb} saved in {}", path.display());
    let hint = match err.ctx.hint.take() {
        Some(hint) => format!("{hint}; {saved}"),
        None => saved,
    };
    err.with_hint(hint)
}

/// Resolve the verdict, the commit (`--commit`, or the head an editor review was written on)
/// and the body, and send the review. `login` is who I am, read once a run.
async fn send(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    (api, found, login, unchecked): (&Api, &common::Found, &super::lifecycle::Login, &Unchecked),
    Checked { event, comments, pinned, ref_state }: Checked,
    emit: &mut Emit,
) -> Result<()> {
    let event = event.map_or_else(|| Verdict::default().required(), Ok)?;
    // With no commit named, the head read before any editor opened: Gitea files a review sent
    // without one against the head as it is on arrival, so a push while the review was being
    // written would have it approve code nobody saw. Pinned, Gitea marks it stale instead.
    let named = match &args.commit {
        Some(short) => Some(expand(rt, globals, api, &found.slug, short).await?.to_string()),
        None => None,
    };
    let from_editor = pinned.clone();
    // Without a readable pull ref, no commit is sent (Gitea takes its own ref), and an editor
    // review's ref was read already (`ref_state`).
    // A ref not there is treated as one that may not be read.
    let (head, ref_state, missing) = match (pinned, ref_state) {
        (pinned, state) if state != RefState::Read => (pinned, state, false),
        (Some(pinned), _) => (Some(pinned), RefState::Read, false),
        (None, _) => match pull_ref(api, found).await? {
            PullRef::At(sha) => (Some(sha), RefState::Read, false),
            PullRef::Missing => (None, RefState::refused(found), true),
            PullRef::Refused => (None, RefState::refused(found), false),
        },
    };
    let reported = found.pr.head.as_ref().map(|h| h.sha.clone()).unwrap_or_default();
    let comments = check_paths(api, found, rt.host(), &comments).await?;
    // Looked for before the body's editor opens, so nobody writes a body only to have it refused,
    // and again before sending: a draft started in the browser meanwhile is folded in as well.
    // A pending review is added to the draft, if there is one: Gitea's `GetCurrentReview` again.
    let drafts = drafted(api, found, rt.host(), &event, login, (args, comments.len())).await?;
    let me = login.me();
    // A draft is reused (its body, its commit) only when it is known to be mine.
    let draft = me.and(drafts.first().cloned());
    let unknown = me.is_none() && !drafts.is_empty();
    if unknown && !args.body.given() {
        return Err(no_body_without_login(drafts[0].id, found.pr.number, args.in_editor));
    }
    let keep = Keep::of(draft.as_ref(), unknown);
    let (body, typed) = body(rt, args, &event, comments.is_empty(), &keep)?;
    // The draft's own body, untouched, is not lost by a refusal: nothing to keep.
    let typed = typed && draft.as_ref().is_none_or(|d| d.body.trim_end() != body.trim_end());
    let kept_text = body.clone();
    let finish = async {
        // Added to a draft, the draft keeps its commit: Gitea moves the whole draft to the
        // commit sent, which would hide from `submit` that it was written on an older head.
        let kept = draft.as_ref().map(|d| d.commit_id.clone()).filter(|c| !c.is_empty());
        let unpinned = named.is_none() && kept.is_none() && from_editor.is_none();
        // Pinned (--commit, a draft's commit, an editor review's head), a review is filed
        // against that: no move to check, nothing to note.
        if ref_state == RefState::Unchecked && unpinned {
            note_unchecked(found, unchecked, missing, false);
        }
        // What a commit is compared with: the head as it is now, after any editor or prompt:
        // the ref read again; without a readable ref, `head.sha` where it follows the ref, read
        // again too, or nothing. Read only when something is compared with it.
        // A pending review sending no commit: Gitea fills in its head, which a draft may move to.
        let sends_nothing =
            event == ReviewStateType::Pending && named.is_none() && from_editor.is_none();
        let compares = !comments.is_empty()
            || (unknown && sends_nothing)
            || (ref_state == RefState::Follows && unpinned);
        let (fresh, head_unknown) = match (compares, ref_state) {
            (false, _) | (_, RefState::Unchecked) => (String::new(), false),
            (true, state) => match head_now((api, found), state).await? {
                Some(now) => (now, false),
                None => (String::new(), true),
            },
        };
        // Whatever is to be asked, asked once, together. A head that could not be read again
        // is asked about: what it is compared with is unknown (why, `head_now` said aside).
        let mut asks: Vec<String> = Vec::new();
        if head_unknown {
            asks.push(format!(
                "Whether #{}'s head moved while this review was written is not known.",
                found.pr.number
            ));
        }
        if let Some(draft) = &draft {
            // Untouched, as a saved editor or a file gives it back: trailing space aside.
            let same_body = body.trim_end() == draft.body.trim_end();
            let moves = named.as_deref().is_some_and(|named| named != draft.commit_id);
            if comments.is_empty() && same_body && !moves {
                return Err(usage(format!(
                    "nothing to add to pending review {} on #{}: no inline comment, and the body \
                     is the draft's own; nothing was sent",
                    draft.id, found.pr.number
                )));
            }
            // The commit actually sent: --commit's, the draft's own, or the head read at the
            // start (or an editor review's).
            let pinned =
                named.as_deref().or(kept.as_deref()).or(head.as_deref()).unwrap_or_default();
            if let Some(named) = &named {
                asks.extend(moved_commit_question(draft, named, found));
            }
            if !comments.is_empty() {
                asks.extend(on_head_question((Some(draft.id), pinned), (&fresh, ref_state), found));
            }
        } else if unknown {
            // Without a login, one of the drafts in view may be the caller's own, which Gitea
            // moves to the commit sent: `--commit`'s, an editor review's, or, with none sent,
            // its pull ref's head, which it fills in. Asked, unless every one in view is on it
            // already (as far as can be told: with the ref unreadable, always).
            let sends = named
                .as_deref()
                .or(from_editor.as_deref().filter(|_| event == ReviewStateType::Pending));
            let target = match sends {
                Some(sends) => {
                    Some((sends.chars().take(7).collect::<String>(), Some(sends.to_owned())))
                }
                // The head as it is now, after any editor or prompt: what Gitea fills in, as far
                // as can be told (with the ref unreadable, nothing can).
                None if event == ReviewStateType::Pending => {
                    let readable = matches!(ref_state, RefState::Read | RefState::Follows);
                    let now = readable.then(|| fresh.clone());
                    Some(("the current head".to_owned(), now.filter(|h| !h.is_empty())))
                }
                None => None,
            };
            if let Some((named_as, at)) = target
                && at.as_deref().is_none_or(|x| drafts.iter().any(|d| d.commit_id != x))
            {
                asks.push(format!(
                    "A pending review in view on #{} may be yours, and Gitea would move it to \
                     {named_as}.",
                    found.pr.number
                ));
            }
            // Only the commit actually sent pins it: nothing of a draft is reused, and with none
            // asked for the head read at the start is not sent either.
            if let Some(pinned) = sends.filter(|_| !comments.is_empty()) {
                asks.extend(on_head_question((None, pinned), (&fresh, ref_state), found));
            }
        } else if let Some(pinned) =
            named.as_deref().or(head.as_deref()).filter(|_| !comments.is_empty())
        {
            // No draft, but a review pinned to a commit other than the head (`--commit`'s, or the
            // head read at the start or an editor review was written on) still has its comments
            // placed on the head's lines.
            asks.extend(on_head_question((None, pinned), (&fresh, ref_state), found));
        }
        // Unpinned (the ref unreadable), the review goes to whatever the head is when it arrives:
        // where `head.sha` follows the ref, a move since it was first read is asked about.
        if ref_state == RefState::Follows
            && unpinned
            && !fresh.is_empty()
            && !reported.is_empty()
            && fresh != reported
        {
            let short = |sha: &str| sha.chars().take(7).collect::<String>();
            asks.push(format!(
                "#{}'s head moved from {} to {} while this review was being written, and Gitea \
                 would file it against {}.",
                found.pr.number,
                short(&reported),
                short(&fresh),
                short(&fresh)
            ));
        }
        if !asks.is_empty() {
            let question = format!("{} Send it anyway?", asks.join(" "));
            interact::confirm(args.yes, support::Action::Question(&defang_line(&question)))?;
        }
        // Read again once every question is answered (an editor, a prompt, a confirmation): a
        // draft changed meanwhile, in the browser or by another run, would be overwritten with
        // what was read before.
        let now = drafted(api, found, rt.host(), &event, login, (args, comments.len())).await?;
        // Compared by id, whatever order they are listed in. With my login, my draft whole.
        // Without one, the drafts in view, each one's commit and body (any may be mine), and the
        // comments of the one it would be folded into, when it is the only one in view.
        let shape =
            |d: &[PullReview]| -> std::collections::BTreeMap<ReviewId, (String, i64, String)> {
                let whole = me.is_some() || d.len() == 1;
                d.iter()
                    .map(|d| {
                        let count = if whole { d.comments_count } else { 0 };
                        (d.id, (d.body.clone(), count, d.commit_id.clone()))
                    })
                    .collect()
            };
        if shape(&now) != shape(&drafts) {
            let which =
                if me.is_some() { "your pending review" } else { "a pending review in view" };
            return Err(usage(format!(
                "{which} on #{} changed while this review was being written; nothing was sent, so \
                 run it again",
                found.pr.number
            )));
        }
        // The head too, once asked about: what was answered (or, under --yes, accepted) is the
        // head as read before the question, and a push since would have the review land on code
        // the answer never saw.
        if !asks.is_empty() && !fresh.is_empty() {
            let during = match interact::answered_without_asking(args.yes) {
                true => "while this review was being sent",
                false => "while the question was open",
            };
            let n = found.pr.number;
            // Unreadable, `head_now` has said why aside: only what it leaves unknown is said.
            let moved = match head_now((api, found), ref_state).await? {
                Some(again) if again == fresh => None,
                Some(again) => Some(format!(
                    "#{n}'s head moved to {} {during}",
                    again.chars().take(7).collect::<String>()
                )),
                None => Some(format!("whether #{n}'s head moved {during} is not known")),
            };
            if let Some(moved) = moved {
                return Err(Error::new(ErrorKind::StateConflict {
                    resource: Some(format!("pull request #{n}")),
                    state: Some("moved".to_owned()),
                    server_message: format!("{moved}; nothing was sent, so run it again"),
                }));
            }
        }
        // Without a login, nothing of a draft in view is reused, its commit neither: only a commit
        // asked for (or an editor review's) is sent. With none, Gitea fills in its pull ref's
        // head, which moves the caller's own draft there too: asked about above.
        let head = if unknown && event == ReviewStateType::Pending { from_editor } else { head };
        let options = CreatePullReviewOptions {
            body: Some(body),
            event: Some(event.clone()),
            comments: (!comments.is_empty()).then_some(comments),
            commit_id: named.or(kept).or(head),
        };
        api.repo()
            .create_pull_review(&found.slug.owner, &found.slug.name, found.index(), &options)
            .await
    };
    // Whatever refuses it from here on, a body typed in an editor or a prompt is kept.
    let review = finish.await.map_err(|e| match typed {
        true => keep_draft_on(e, ("your review body", false), || {
            save_draft(rt, found, &kept_text, "md")
        }),
        false => e,
    })?;

    if event == ReviewStateType::Approved && review.stale {
        stale_note(api, found, &review).await;
    }
    if emit.machine() {
        return emit.json(&review);
    }
    let note = match event {
        // raw on purpose: numbers and a printed command, which `command` defangs
        ReviewStateType::Pending => {
            let added = drafts.iter().any(|d| d.id == review.id);
            pending_note(found, rt.host(), review.id, added)
        }
        _ => format!("{} review submitted on #{}", event.as_str(), found.pr.number),
    };
    support::note(rt.term(), &note);
    Ok(())
}

/// Say what being stale does to whether `review`, an approval Gitea filed as stale (pinned with
/// `--commit` to a commit older than the head), counts toward the required approvals. Gitea 28.4
/// counts an approval that is official (its author on the approvals whitelist, which `official`
/// already reflects), not dismissed, and, only when the base branch's protection sets
/// `ignore_stale_approvals`, not stale (`GetGrantedApprovalsCount`). Read from the branch's
/// effective protection when it can be; said either way.
async fn stale_note(api: &Api, found: &common::Found, review: &PullReview) {
    let n = found.pr.number;
    let base = found.pr.base.as_ref().map(|b| b.r#ref.clone()).unwrap_or_default();
    let (o, r) = (&found.slug.owner, &found.slug.name);
    let lead = format!(
        "review {} is a stale approval: it is on {}, not #{n}'s head",
        review.id,
        review.commit_id.chars().take(7).collect::<String>()
    );
    let counts = match api.repo().get_branch(o, r, &base).await {
        Ok(branch) if !branch.protected => {
            format!("{base} is not protected, so no approvals are required of it")
        }
        // Only official approvals count (the author on the approvals whitelist, or with write
        // access when there is none), stale or not.
        Ok(_) if !review.official => "it is not an official approval (its author is not one \
                                      whose approvals the branch counts), so it does not count \
                                      toward the required approvals anyway"
            .to_owned(),
        Ok(branch) => {
            let rule = branch.effective_branch_protection_name;
            match api.repo().get_branch_protection(o, r, &rule).await {
                Ok(p) if p.ignore_stale_approvals => format!(
                    "{base}'s protection ({rule}) sets ignore_stale_approvals, so it does not \
                     count toward the required approvals"
                ),
                // Whether it counts is more than that (the approvals whitelist, how many are
                // required): only what being stale does is said.
                Ok(_) => format!(
                    "{base}'s protection ({rule}) leaves ignore_stale_approvals off, so being \
                     stale alone does not keep it from counting toward the required approvals"
                ),
                Err(_) => unreadable(&base),
            }
        }
        Err(_) => unreadable(&base),
    };
    support::aside(&defang_line(&format!("{lead}; {counts}")));
}

/// [`stale_note`]'s ending when the protection cannot be read.
fn unreadable(base: &str) -> String {
    format!(
        "whether it counts toward the required approvals is {base}'s protection's \
         ignore_stale_approvals, which could not be read"
    )
}

/// The refusal of a review with no body given while, without a login, pending review `id` is
/// in view on #`n`: it may not be the caller's, so its body is not kept, while Gitea would
/// replace the caller's own with the one sent.
/// `in_editor`: the review is written on the diff, where `-e` cannot be given.
fn no_body_without_login(id: ReviewId, n: impl std::fmt::Display, in_editor: bool) -> Error {
    let give = if in_editor {
        "-b/--body or -F/--body-file"
    } else {
        "-b/--body, -F/--body-file or -e/--editor"
    };
    usage(format!(
        "who you are could not be read (GET /user needs a token with read:user), so pending \
         review {id} on #{n} may not be yours and its body is not kept, while Gitea would \
         replace yours with the one sent; pass {give}, or use a token with read:user"
    ))
}

/// What a draft lends this review's body.
#[derive(Default)]
struct Keep<'a> {
    /// The body sent when none is given, and the editor's seed: the draft's own.
    body: &'a str,
    /// The draft has the words Gitea asks for already (a body or an inline comment).
    has_words: bool,
    /// An empty body would wipe a draft's: refused from a flag, cancelled from an editor.
    guard: bool,
}

impl<'a> Keep<'a> {
    /// What `draft` (mine) lends; with none, but drafts in view that may be mine (`unknown`),
    /// nothing, and an empty body is guarded against.
    fn of(draft: Option<&'a PullReview>, unknown: bool) -> Self {
        match draft {
            Some(d) => Self {
                body: &d.body,
                has_words: d.comments_count > 0 || !d.body.trim().is_empty(),
                guard: !d.body.trim().is_empty(),
            },
            None => Self { guard: unknown, ..Self::default() },
        }
    }
}

/// What to ask before `--commit` moves a draft written on another commit: Gitea moves the
/// whole draft to the commit sent, so `submit` would no longer see what it was written on.
fn moved_commit_question(draft: &PullReview, named: &str, found: &common::Found) -> Option<String> {
    let was = draft.commit_id.as_str();
    if was.is_empty() || was == named {
        return None;
    }
    let short = |sha: &str| sha.chars().take(7).collect::<String>();
    Some(format!(
        "Pending review {} on #{} was written on {}; --commit moves the whole draft to {}.",
        draft.id,
        found.pr.number,
        short(was),
        short(named)
    ))
}

/// What stands in for `refs/pull/N/head` when a review is written: the ref itself (or nothing
/// to read, the ref not being there); or, when it may not be read, the pull request's own
/// `head.sha` where that follows it ([`follows_branch`]), or nothing at all. Without the ref, no
/// commit is ever sent: Gitea takes its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum RefState {
    #[default]
    Read,
    /// Refused; `head.sha`, read before and after, is checked for a move.
    Follows,
    /// Refused; nothing to check a move against ([`note_unchecked`] says why).
    Unchecked,
}

impl RefState {
    /// The state for a pull ref that was `refused`.
    fn refused(found: &common::Found) -> Self {
        if follows_branch(found) { Self::Follows } else { Self::Unchecked }
    }
}

/// Whether this run has said that a moved head is not checked ([`note_unchecked`]): made once a
/// run, so the note is said once a run.
#[derive(Debug, Default)]
pub(crate) struct Unchecked(std::cell::Cell<bool>);

/// What the base repository's `refs/pull/N/head` says: the commit Gitea files a review against
/// and judges it stale by (`GetGitHeadRefName` in 28.4's `SubmitReview`).
enum PullRef {
    At(String),
    /// The ref is not there.
    Missing,
    /// The token may not read it: a reviewer with access to pull requests but not to code.
    Refused,
}

/// [`PullRef`] for `found`.
async fn pull_ref(api: &Api, found: &common::Found) -> Result<PullRef> {
    match crate::cmd::pr::cleanup::frozen_head(api, &found.slug, found.pr.number).await {
        Ok(Some(sha)) if !sha.is_empty() => Ok(PullRef::At(sha)),
        Ok(_) => Ok(PullRef::Missing),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::Forbidden { .. } | ErrorKind::InsufficientScope { .. }
            ) =>
        {
            Ok(PullRef::Refused)
        }
        Err(e) => Err(e),
    }
}

/// Say, once a run, that whether #N's head moved is not checked: its pull ref could not be read
/// (or, `missing`, is not there), and the head the pull request reports is no stand-in for it,
/// by cause: a fork's branch, a head repository that is gone, or a closed or merged pull
/// request's, whose ref stays put. `diff`: an `--in-editor` review, whose diff was Gitea's own,
/// of that ref.
fn note_unchecked(found: &common::Found, unchecked: &Unchecked, missing: bool, diff: bool) {
    if unchecked.0.replace(true) {
        return;
    }
    let n = found.pr.number;
    let open = found.pr.state == gitea_model::StateType::Open && !found.pr.merged;
    let gone = found.pr.head.as_ref().is_none_or(|h| h.repo.is_none());
    let cause = match (open, found.pr.merged) {
        (true, _) if gone => "its head repository is gone, so its head.sha follows nothing",
        (true, _) => "its head is a fork's branch, which the ref need not follow",
        (false, true) => "it is merged, and its ref stays where it was merged",
        (false, false) => "it is closed, and its ref stays where it was closed",
    };
    let unread = if missing {
        format!("refs/pull/{n}/head is not there")
    } else {
        format!(
            "refs/pull/{n}/head could not be read (no access to the repository's code, or a \
             token without read:repository)"
        )
    };
    let diff = match (diff, missing) {
        (false, _) => "",
        (true, true) => "; the diff shown was Gitea's own, and the review is sent unpinned",
        (true, false) => {
            "; the diff shown was Gitea's own, of that ref, and the review is sent unpinned"
        }
    };
    support::aside(&format!(
        "{unread}, and {cause}, so whether #{n}'s head moved is not checked{diff}"
    ));
}

/// Whether the pull request's `head.sha` stands in for a `refs/pull/N/head` that may not be
/// read: a branch of the base repository itself, which the ref follows; or an AGit push, whose
/// `head.sha` Gitea reads from that very ref (28.4: services/convert/pull.go `ToAPIPullRequest`,
/// `PullRequestFlowAGit` takes `GetRefCommitID(pr.GetGitHeadRefName())`, a ref services/agit
/// moves on each push with `UpdateRefForAgit`). A fork's branch does not.
///
/// Only while the pull request is open: once closed or merged, the ref stays where it was left
/// while a branch may move on.
fn follows_branch(found: &common::Found) -> bool {
    let open = found.pr.state == gitea_model::StateType::Open && !found.pr.merged;
    open && (common::is_agit(&found.pr) || common::head_is_base(&found.slug, &found.pr))
}

/// The head to compare a commit with, read afresh: the pull ref; with none, the pull request
/// read again rather than taken from `found`, which was read before whatever has happened since;
/// `None` (no comparison, said once a run) when the ref cannot be read and the pull request's
/// head is a fork's branch, no stand-in for it ([`follows_branch`]).
pub(crate) async fn base_head_now(
    api: &Api,
    found: &common::Found,
    unchecked: &Unchecked,
) -> Result<Option<String>> {
    match pull_ref(api, found).await? {
        PullRef::At(sha) => return Ok(Some(sha)),
        // A ref not there is treated as one that may not be read.
        state if !follows_branch(found) => {
            note_unchecked(found, unchecked, matches!(state, PullRef::Missing), false);
            return Ok(None);
        }
        PullRef::Refused | PullRef::Missing => {}
    }
    reported_head_now(api, found).await
}

/// The head the pull request reports, read again.
async fn reported_head_now(api: &Api, found: &common::Found) -> Result<Option<String>> {
    let (o, n) = (&found.slug.owner, &found.slug.name);
    let pr = api.repo().get_pull_request(o, n, found.index()).await?;
    Ok(pr.head.map(|h| h.sha).filter(|sha| !sha.is_empty()))
}

/// The head to compare a commit with, as it is now: with the ref readable (`RefState::Read`),
/// the ref read again; without, `head.sha` where it follows the ref, read again. `None` when it
/// cannot be read again (the read failed, or the ref is gone): whether it moved is then unknown,
/// which is said, never taken for "nothing moved".
async fn head_now((api, found): (&Api, &common::Found), state: RefState) -> Result<Option<String>> {
    let read = match state {
        // The ref itself, not `pull_ref`: a refusal now is an error (read before, it was not
        // refused), and only a ref not there is gone.
        RefState::Read => crate::cmd::pr::cleanup::frozen_head(api, &found.slug, found.pr.number)
            .await
            .map(|sha| sha.filter(|s| !s.is_empty())),
        RefState::Follows => reported_head_now(api, found).await,
        RefState::Unchecked => return Ok(None),
    };
    // Only a read that may succeed another time, or a ref gone meanwhile, leaves the head
    // unknown; any other failure (authentication, a refusal) is the error it is.
    let why = match read {
        Ok(Some(now)) => return Ok(Some(now)),
        Err(e) if e.kind().is_transient() || e.answered_not_found() => e.to_string(),
        Err(e) => return Err(e),
        Ok(None) => "it is no longer there".to_owned(),
    };
    support::aside(&defang_line(&format!(
        "#{}'s head could not be read again ({why}), so whether it moved is not known",
        found.pr.number
    )));
    Ok(None)
}

/// [`moved_draft_question`] for inline comments on `pinned`, compared with `seen`; with nothing
/// to compare it with (`RefState::Unchecked`), asked all the same, as the comments land on the
/// head's lines, whatever they are.
fn on_head_question(
    (id, pinned): (Option<ReviewId>, &str),
    (seen, state): (&str, RefState),
    found: &common::Found,
) -> Option<String> {
    if state != RefState::Unchecked {
        return moved_draft_question((id, pinned), seen, found);
    }
    // Nothing pinned: nothing to compare with, as `moved_draft_question` has it.
    if pinned.is_empty() {
        return None;
    }
    let short: String = pinned.chars().take(7).collect();
    Some(format!(
        "#{}'s pull ref could not be read to compare with {short}, and Gitea places the inline \
         comments on its head's lines, which may not be {short}'s.",
        found.pr.number
    ))
}

/// What to ask before new inline comments go on a review pinned to `pinned` (pending review
/// `id`, when they are added to one, which stays on or moves to it), when that is another commit
/// than `head`: Gitea places them on `head`'s lines (28.4's `createCodeComment` diffs against the
/// pull ref), while the review, and so `submit`'s check of a draft, is on `pinned`.
fn moved_draft_question(
    (id, pinned): (Option<ReviewId>, &str),
    head: &str,
    found: &common::Found,
) -> Option<String> {
    if pinned.is_empty() || head.is_empty() || pinned == head {
        return None;
    }
    let short = |sha: &str| sha.chars().take(7).collect::<String>();
    let (pinned, head) = (short(pinned), short(head));
    let n = found.pr.number;
    Some(match id {
        Some(id) => format!(
            "Pending review {id} is on {pinned}, but #{n}'s head is now {head}: the new comments \
             are placed on {head}'s lines, and the draft stays on {pinned}."
        ),
        None => format!(
            "This review is pinned to {pinned}, but #{n}'s head is now {head}: its inline \
             comments are placed on {head}'s lines."
        ),
    })
}

/// What a pending review sent as `id` says: started, or added to the draft that was there.
fn pending_note(found: &common::Found, host: &HostKey, id: ReviewId, added: bool) -> String {
    // raw on purpose: numbers and a printed command, which `command` defangs
    let n = found.pr.number;
    let submit = found.command(host, &format!("pr review submit {n}"));
    if added {
        format!("Added to pending review {id} on #{n}; finish it with `{submit}`")
    } else {
        format!("Started pending review {id} on #{n}; finish it with `{submit}`")
    }
}

/// The pending reviews on the pull request this review would be folded into by Gitea's
/// `SubmitReview` (28.4): mine, or, with no login (`me`), every one in view.
///
/// A review that is not pending is refused while there is one: Gitea would publish the draft
/// with the new verdict, its body replaced by the new one, so a draft started in the browser or
/// with `--pending` would go out unfinished under an approval that never saw it. A pending one
/// is added to it; with several, which one is Gitea's guess, and they are listed instead.
async fn drafted(
    api: &Api,
    found: &common::Found,
    host: &HostKey,
    event: &ReviewStateType,
    login: &super::lifecycle::Login,
    (args, comments): (&Args, usize),
) -> Result<Vec<PullReview>> {
    let drafts = super::lifecycle::my_drafts(api, found, login).await?;
    let me = login.me();
    if *event != ReviewStateType::Pending {
        refuse_over(found, host, event, (&drafts, me.is_some()), args, comments)?;
        return Ok(drafts);
    }
    if me.is_some() && drafts.len() > 1 {
        let ids: Vec<String> = drafts.iter().map(|r| r.id.to_string()).collect();
        return Err(usage(format!(
            "you have {} pending reviews on #{} ({}), and Gitea would add to one of them; submit \
             or delete all but one first",
            drafts.len(),
            found.pr.number,
            ids.join(", ")
        )));
    }
    Ok(drafts)
}

/// Refuse a review that is not pending while `drafts`, the pending reviews that may be mine, are
/// not empty. `known` is whether they are known to be mine (my login could be read); if not,
/// each is named with its author, and no delete is offered.
///
/// The refusal says that this run's own words (`comments` inline comments, and the body given
/// with `args`) were not sent either, how to add the comments to the draft first, and carries the
/// body into the `submit` it suggests.
fn refuse_over(
    found: &common::Found,
    host: &HostKey,
    event: &ReviewStateType,
    (drafts, known): (&[PullReview], bool),
    args: &Args,
    comments: usize,
) -> Result<()> {
    let Some(first) = drafts.first() else { return Ok(()) };
    let n = found.pr.number;
    let plural = |k: i64| if k == 1 { "" } else { "s" };
    let named: Vec<String> = drafts
        .iter()
        .map(|d| {
            let k = d.comments_count;
            let by = d.user.as_ref().map_or("someone".into(), |u| defang_line(&u.login));
            format!("pending review {} by {by} ({k} inline comment{})", d.id, plural(k))
        })
        .collect();
    let flag = match event {
        ReviewStateType::Approved => "--approve",
        ReviewStateType::RequestChanges => "--request-changes",
        _ => "--comment",
    };
    let mut own = Vec::new();
    if comments > 0 {
        let k = i64::try_from(comments).unwrap_or(i64::MAX);
        own.push(format!("{comments} inline comment{}", plural(k)));
    }
    if args.body.given() {
        // "this review's body"; "this review's 1 inline comment and its body".
        own.push(if own.is_empty() { "body" } else { "its body" }.to_owned());
    }
    let words = if known {
        format!("pr review submit {n} --review {} {flag}", first.id)
    } else {
        // Without a login, `--review` is refused: Gitea finds the caller's own draft itself.
        format!("pr review submit {n} {flag}")
    };
    let mut submit = found.command(host, &words);
    match (&args.body.body, &args.body.body_file) {
        (Some(text), _) => submit = submit.flag_value("-b", text),
        (None, Some(file)) if file != "-" => submit = submit.flag_value("-F", file),
        _ if args.body.editor => submit = submit.flag("-e"),
        // Piped on stdin, it cannot be read again; without a login, a body is required (nothing
        // of a draft is reused): a placeholder either way.
        (None, Some(_)) => submit = submit.flag_value("-b", "BODY"),
        _ if !known => submit = submit.flag_value("-b", "BODY"),
        _ => {}
    }
    let mut said = if known {
        format!(
            "you have {} on #{n}, and Gitea would publish it as this {} review, its body \
             replaced; nothing was sent",
            named.join(" and "),
            event.as_str()
        )
    } else {
        format!(
            "{} {} pending on #{n}, and who you are could not be read (GET /user needs a token \
             with read:user), so any of them may be yours, which Gitea would publish as this {} \
             review, its body replaced; nothing was sent",
            named.join(" and "),
            if drafts.len() == 1 { "is" } else { "are" },
            event.as_str()
        )
    };
    if !own.is_empty() {
        // One comment, or the body alone, was; more than one thing, or comments, were.
        let one = own.len() == 1 && comments <= 1;
        let verb = if one { "was" } else { "were" };
        said.push_str(&format!(": this review's {} {verb} not sent", own.join(" and ")));
    }
    let keep = match (comments > 0, args.verdict.chosen().is_some()) {
        (false, _) => String::new(),
        // Written on the diff: rerunning the same way opens it again. Where they were saved, if
        // they were, is said by what saved them (`keep_draft_on`).
        (true, chosen) if args.in_editor => {
            let mut rerun = found.command(host, &format!("pr review {n} --in-editor --pending"));
            match (&args.body.body, &args.body.body_file) {
                (Some(text), _) => rerun = rerun.flag_value("-b", text),
                (None, Some(file)) if file != "-" => rerun = rerun.flag_value("-F", file),
                (None, Some(_)) => rerun = rerun.flag_value("-b", "BODY"),
                _ if !known => rerun = rerun.flag_value("-b", "BODY"),
                _ => {}
            }
            let instead = if chosen { format!(" (in place of {flag})") } else { String::new() };
            format!(
                "run it again as `{rerun}`{instead}, writing this review's inline comments in \
                 again; then "
            )
        }
        (true, true) => format!(
            "add this review's inline comments to the draft first by running it again with \
             --pending in place of {flag}; then "
        ),
        // The verdict came from the inline comments alone: there is no flag to replace.
        (true, false) => "add --pending and run it again, to add this review's inline comments \
                          to the draft first; then "
            .to_owned(),
    };
    let hint = if known {
        let delete = found.command(host, &format!("pr review delete {n} --review {}", first.id));
        format!("{keep}finish the draft with `{submit}`, or discard it with `{delete}`")
    } else if drafts.len() > 1 {
        // `submit` would be refused too: without a login, several drafts cannot be told apart.
        format!("{keep}use a token with read:user, to tell whose each draft is")
    } else {
        format!(
            "{keep}finish your draft with `{submit}`, or use a token with read:user to tell whose \
             each draft is"
        )
    };
    Err(usage(said).with_hint(hint))
}

/// The review's body: given, asked for, or empty where Gitea allows that; and whether it was
/// typed here (in an editor or at a prompt), to be kept if the review is refused after.
///
/// What a draft lends is in `keep`: added to a draft, the body is the draft's unless a new one is
/// given (`-e` opens on it), since Gitea replaces the draft's body with the one sent. An empty
/// one never wipes it: `-b ''` is refused, and an emptied editor cancels.
fn body(
    rt: &Runtime,
    args: &Args,
    event: &ReviewStateType,
    no_comments: bool,
    keep: &Keep<'_>,
) -> Result<(String, bool)> {
    let needs_body = needs_body(event) && no_comments && !keep.has_words;
    let flagged = super::flagged(&args.body);
    // The whole buffer: a review has no title for an editor's first line to become.
    let read = args.body.read(rt, keep.body, Ext::Markdown)?;
    let blank = |text: &str| text.trim().is_empty();
    let (body, typed) = match read {
        Some(text) if blank(&text) && keep.guard && flagged => {
            return Err(usage(if keep.body.is_empty() {
                // No draft known to be mine: none whose body leaving -b out would keep.
                "the review body is empty, and it would replace the body of your pending review, \
                 if one in view is yours; give one with words"
            } else {
                "the review body is empty, and it would replace your pending review's; give one \
                 with words, or leave -b/-F out to keep the draft's"
            }));
        }
        Some(text) if blank(&text) && flagged && needs_body => {
            return Err(usage(
                "the review body is empty; give it with -b/--body, -F/--body-file or -e/--editor",
            ));
        }
        // An emptied editor is "never mind", as an emptied prompt is.
        Some(text) if blank(&text) && (keep.guard || needs_body) => {
            return Err(Error::new(ErrorKind::Cancelled));
        }
        Some(text) => (text, super::typed(&args.body)),
        None if !needs_body => (keep.body.to_owned(), false),
        None if support::can_prompt(rt) => {
            (interact::ask(Needed::Flag("--body"), "Review body", None)?, true)
        }
        None => {
            return Err(usage(format!(
                "Gitea requires a body for a {} review; pass -b/--body, -F/--body-file, or \
                 -e/--editor",
                event.as_str()
            )));
        }
    };
    if (needs_body || keep.guard) && blank(&body) {
        return Err(Error::new(ErrorKind::Cancelled));
    }
    Ok((body, typed))
}

/// `--commit`, expanded: by the checkout's git when the pull request is the checkout's
/// repository, by the server otherwise.
async fn expand(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    slug: &RepoSlug,
    short: &AbbrevSha,
) -> Result<gitea_core::types::CommitSha> {
    // The checkout's git, when this is a checkout of the pull request's repository however
    // it was named ([`resolve::checkout_is_of`]).
    let local = match rt.repo(globals).ok().filter(|ctx| ctx.slug == *slug) {
        Some(ctx) => resolve::git_for_a_revision(rt, ctx, short.as_str()).await?,
        None => None,
    };
    resolve::expand_sha(local, api, slug, short).await
}

/// The verdict for an editor review given none on the command line, asked for on a terminal.
fn ask_verdict() -> Result<ReviewStateType> {
    let options = ["Approve", "Comment", "Request changes", "Save as pending"].map(Cell::prose);
    let chosen = interact::select(
        Needed::Flag("--approve, --comment, --request-changes or --pending"),
        "Submit the review as",
        &options,
    )?;
    Ok(match chosen {
        0 => ReviewStateType::Approved,
        1 => ReviewStateType::Comment,
        2 => ReviewStateType::RequestChanges,
        _ => ReviewStateType::Pending,
    })
}

/// `--in-editor`: open the annotated diff, and read back the comments written on it.
///
/// A changed diff line is refused before anything is sent: the comments could no longer be
/// placed with certainty. What was written is kept in a private file the error names, so it
/// is not lost (re-opening the editor in a loop is impossible under `--no-input` and a trap
/// otherwise).
async fn edit_on_diff(
    rt: &Runtime,
    api: &Api,
    found: &common::Found,
    unchecked: &Unchecked,
) -> Result<Edited> {
    let keep = |text: &str| save_draft(rt, found, text, "diff");
    comments_on_diff(api, found, &Interact::of(rt), unchecked, keep).await
}

/// [`edit_on_diff`] with the editor and the draft keeper given, so a test can drive it.
async fn comments_on_diff(
    api: &Api,
    found: &common::Found,
    editor: &Interact,
    unchecked: &Unchecked,
    keep: impl FnOnce(&str) -> Option<PathBuf>,
) -> Result<Edited> {
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    let reported = found.pr.head.as_ref().map(|h| h.sha.clone()).filter(|sha| !sha.is_empty());
    // Pinned to the pull ref; with the ref not there or refused, to nothing (Gitea takes its
    // own). Checked for a move against what it is pinned to, or, without a readable ref, against
    // `head.sha` where that follows the ref; not at all where nothing does, which the note says.
    let (commit, was, at_ref, ref_state) = match pull_ref(api, found).await? {
        PullRef::At(sha) => (Some(sha.clone()), sha, true, RefState::Read),
        // A ref not there is treated as one that may not be read.
        unread => match RefState::refused(found) {
            RefState::Unchecked => {
                note_unchecked(found, unchecked, matches!(unread, PullRef::Missing), true);
                (None, String::new(), false, RefState::Unchecked)
            }
            state => (None, reported.clone().unwrap_or_default(), false, state),
        },
    };
    let query = gitea_client::query::RepoDownloadPullDiffOrPatchQuery::default();
    let diff =
        api.repo().download_pull_diff_or_patch(owner, name, found.index(), "diff", &query).await?;
    // The review is pinned to `commit`, so the diff has to be that commit's: a push between
    // reading the head and the download would show the new head's lines and file the comments
    // on the old one's. Read the head again, and refuse if it moved.
    let now = match (was.is_empty(), at_ref) {
        (true, _) => None,
        (false, true) => base_head_now(api, found, unchecked).await?,
        (false, false) => reported_head_now(api, found).await?,
    };
    let now = now.unwrap_or_default();
    let (now, was) = (now.as_str(), was.as_str());
    if !was.is_empty() && !now.is_empty() && now != was {
        let short = |sha: &str| sha.chars().take(7).collect::<String>();
        return Err(usage(crate::output::table::defang_line(&format!(
            "#{}'s head moved from {} to {} while its diff was being read; run the review again \
             to see the new diff. Nothing was sent",
            found.pr.number,
            short(was),
            short(now)
        ))));
    }
    let existing: Vec<_> = threads::load(api, &found.slug, found.index())
        .await?
        .into_iter()
        .flat_map(|t| t.comments)
        .collect();
    let seed = diff_review::annotate(found.index(), &found.slug, &diff, &existing);
    let edited = editor.edit(&seed, Ext::Diff)?;
    match diff_review::parse(&diff, &seed, &edited) {
        Ok(comments) => Ok(Edited { comments, text: edited, commit, ref_state }),
        Err(refused) => {
            let kept = match keep(&edited) {
                Some(path) => format!("; your comments are saved in {}", path.display()),
                None => String::new(),
            };
            Err(usage(format!("{refused}{kept}. Nothing was sent")))
        }
    }
}

/// An editor session read back: its comments, and its text to keep if sending fails.
#[derive(Debug)]
struct Edited {
    comments: Vec<LineComment>,
    text: String,
    /// The head the diff was downloaded for, which the comments' lines are on: the review is
    /// posted against it, so a push while the editor was open does not move them.
    commit: Option<String>,
    /// What stood in for the pull ref: [`RefState`], carried into sending.
    ref_state: RefState,
}

/// Keep text typed for a review that was then refused (an editor session's comments, a body),
/// so it survives the refusal: in the configuration's `recover` directory, or, when that cannot
/// be written, a private file in the temporary directory.
///
/// Best effort: a failure to save is reported by not naming a path.
pub(super) fn save_draft(
    rt: &Runtime,
    found: &common::Found,
    text: &str,
    ext: &str,
) -> Option<PathBuf> {
    keep_draft_in(&rt.config().dir().join("recover"), found, text, ext).or_else(|| {
        let prefix = draft_prefix(found);
        let target = support::fs::Target::Fresh { prefix: &prefix, ext };
        support::fs::write_private(target, text.as_bytes()).ok()
    })
}

/// The name a kept draft of `found`'s review starts with.
fn draft_prefix(found: &common::Found) -> String {
    let safe: String =
        found.slug.to_string().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    format!("pr-review-{safe}-{}", found.pr.number)
}

/// [`save_draft`] in `dir`: a file of its own for each session, so a second refusal never
/// replaces the comments the first one kept.
fn keep_draft_in(
    dir: &std::path::Path,
    found: &common::Found,
    text: &str,
    ext: &str,
) -> Option<PathBuf> {
    let prefix = draft_prefix(found);
    let target = support::fs::Target::FreshIn { dir, prefix: &prefix, ext };
    support::fs::write_private(target, text.as_bytes()).ok()
}

/// The inline comments in the API's shape, once every path is known to be in the diff.
///
/// Costs a file listing only when there are inline comments to check. A refusal names the command
/// that lists the changed files, on `host`.
pub(crate) async fn check_paths(
    api: &Api,
    found: &common::Found,
    host: &HostKey,
    comments: &[LineComment],
) -> Result<Vec<CreatePullReviewComment>> {
    if comments.is_empty() {
        return Ok(Vec::new());
    }
    let query = gitea_client::query::RepoGetPullRequestFilesQuery::default();
    let mut stream = api.repo().get_pull_request_files(
        &found.slug.owner,
        &found.slug.name,
        found.index(),
        &query,
    );
    // Gitea files a review comment under the file's current name, on either side of the diff;
    // a renamed file's old name is no path a comment can be on.
    let mut changed = Vec::new();
    let mut renamed = Vec::new();
    while let Some(file) = stream.next().await {
        let file = file?;
        if !file.previous_filename.is_empty() {
            renamed.push((file.previous_filename, file.filename.clone()));
        }
        changed.push(file.filename);
    }
    comments
        .iter()
        .map(|c| {
            if let Some((_, new)) =
                renamed.iter().find(|(old, _)| *old == c.path && !changed.contains(&c.path))
            {
                return Err(usage(crate::output::table::defang_line(&format!(
                    "{} was renamed to {new} in #{}, and Gitea files a comment under the current \
                     name, on either side of the diff; use {new}",
                    c.path, found.pr.number
                ))));
            }
            if !changed.contains(&c.path) {
                return Err(usage(format!(
                    "{} is not among the files #{} changes, and Gitea would file a comment on it \
                     where nobody can see it; `{}` lists the ones it does",
                    c.path,
                    found.pr.number,
                    found.command(host, &format!("pr files {}", found.pr.number))
                )));
            }
            // The other side is left out rather than sent as 0, which is what the API reads an
            // absent position as.
            let new = c.side == Side::New;
            Ok(CreatePullReviewComment {
                path: c.path.clone(),
                body: Some(c.body.clone()),
                new_position: new.then_some(c.line),
                old_position: (!new).then_some(c.line),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing;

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

    fn event(words: &[&str]) -> Option<String> {
        Checked::of(&args(words)).unwrap().event.map(|e| e.as_str().to_owned())
    }

    #[test]
    fn two_verdicts_at_once_are_refused() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        for words in [
            &["gea", "-a", "-c"][..],
            &["gea", "-a", "-r"][..],
            &["gea", "-c", "-r"][..],
            &["gea", "--pending", "-a"][..],
            &["gea", "--in-editor", "--line", "a:1=x"][..],
            &["gea", "--in-editor", "-e"][..],
            // The editor shows the head's diff: its line numbers are not the commit's.
            &["gea", "--in-editor", "--commit", "abc1234"][..],
        ] {
            assert!(<Harness as clap::Parser>::try_parse_from(words).is_err(), "{words:?}");
        }
    }

    /// Bug this prevents: defaulting the verdict.
    #[test]
    fn a_review_with_no_verdict_is_a_usage_error() {
        let e = Checked::of(&args(&["gea"])).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--approve"), "{e}");
    }

    #[test]
    fn a_line_comment_splits_at_the_first_equals_and_the_last_colon_before_it() {
        let c = parse_new_line("src/a:b.rs:12=use x == y: it reads better").unwrap();
        assert_eq!(c.path, "src/a:b.rs");
        assert_eq!(c.line, 12);
        assert_eq!(c.body, "use x == y: it reads better");
        assert_eq!(c.side, Side::New);
        assert_eq!(parse_old_line("a.rs:3=x").unwrap().side, Side::Old);
        for bad in ["src/a.rs=no line", "src/a.rs:x=text", "src/a.rs:0=text", ":3=t", "a.rs:3="] {
            assert!(parse_new_line(bad).is_err(), "{bad}");
        }
    }

    /// Inline comments are a comment review on their own, and never turn into an approval; an
    /// explicit verdict still wins. `--in-editor` alone leaves the verdict to after the editor.
    #[test]
    fn inline_comments_imply_a_comment_review_unless_a_verdict_is_given() {
        assert_eq!(event(&["gea", "--line", "a.rs:1=x"]).as_deref(), Some("COMMENT"));
        assert_eq!(
            event(&["gea", "--old-line", "a.rs:1=x", "-r"]).as_deref(),
            Some("REQUEST_CHANGES")
        );
        assert_eq!(event(&["gea", "--line", "a.rs:1=x", "-a"]).as_deref(), Some("APPROVED"));
        assert_eq!(event(&["gea", "--in-editor"]), None);
    }

    #[test]
    fn two_stdin_sources_are_refused() {
        let e = Checked::of(&args(&["gea", "-c", "-F", "-", "--comments-file", "-"])).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--comments-file"), "{e}");
    }

    const PR: &str = r#"{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
    const FILES: &str = r#"[{"filename":"src/new.rs","previous_filename":"src/old.rs","status":"renamed"},
                        {"filename":"README.md","status":"modified"}]"#;
    const REVIEW: &str = r#"{"id":10,"state":"PENDING","body":"","user":{"login":"me"}}"#;

    fn fake() -> Arc<gitea_core::http::FakeTransport> {
        fake_with("[]")
    }

    /// [`fake`], whose pull request has the reviews `reviews`, read by `me`.
    fn fake_with(reviews: &str) -> Arc<gitea_core::http::FakeTransport> {
        fake_as(reviews, Canned::json(200, r#"{"login":"me"}"#))
    }

    /// [`fake_with`], `GET /user` answered with `me`.
    fn fake_as(reviews: &str, me: Canned) -> Arc<gitea_core::http::FakeTransport> {
        fake_full(reviews, me, "abc")
    }

    /// `refs/pull/42/head` in the base repository, at `sha`.
    fn pull_ref(sha: &str) -> Canned {
        Canned::json(200, format!(r#"[{{"ref":"refs/pull/42/head","object":{{"sha":"{sha}"}}}}]"#))
    }

    /// [`fake_as`], the base repository's `refs/pull/42/head` at `head`.
    fn fake_full(reviews: &str, me: Canned, head: &str) -> Arc<gitea_core::http::FakeTransport> {
        fake_listing(reviews, reviews, me, head)
    }

    /// [`fake_as`], `refs/pull/42/head` answered with `pull_ref`.
    fn fake_ref(
        reviews: &str,
        me: Canned,
        pull_ref: Canned,
    ) -> Arc<gitea_core::http::FakeTransport> {
        build_fake(reviews, reviews, me, pull_ref)
    }

    /// [`fake_full`], whose reviews are `first` when first listed and `then` from then on.
    fn fake_listing(
        first: &str,
        then: &str,
        me: Canned,
        head: &str,
    ) -> Arc<gitea_core::http::FakeTransport> {
        build_fake(first, then, me, pull_ref(head))
    }

    /// [`fake_listing`], `refs/pull/42/head` answered with `head`.
    fn build_fake(
        first: &str,
        then: &str,
        me: Canned,
        head: Canned,
    ) -> Arc<gitea_core::http::FakeTransport> {
        build_fake_over(testing::transport(), (first, then), me, head)
    }

    /// [`build_fake`] on top of `base`, whose routes win.
    fn build_fake_over(
        base: gitea_core::http::FakeTransport,
        (first, then): (&str, &str),
        me: Canned,
        head: Canned,
    ) -> Arc<gitea_core::http::FakeTransport> {
        let lists = std::sync::atomic::AtomicUsize::new(0);
        let (first, then) = (first.to_owned(), then.to_owned());
        let fake = testing::on(base, "GET", "/api/v1/repos/o/r/pulls/42", Canned::json(200, PR));
        let fake = testing::on(fake, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head", head);
        let fake = testing::on(fake, "GET", "/api/v1/user", me);
        let fake = testing::on_fn(fake, "GET", "/api/v1/repos/o/r/pulls/42/reviews", move |_| {
            let at_first = lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            testing::one_page(if at_first { &first } else { &then })
        });
        let fake =
            testing::on(fake, "GET", "/api/v1/repos/o/r/pulls/42/files", testing::one_page(FILES));
        let fake = testing::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/pulls/42/reviews",
            Canned::json(200, REVIEW),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/git/commits/abc1234",
            Canned::json(200, r#"{"sha":"abc1234000000000000000000000000000000000"}"#),
        );
        let fake = testing::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/commits/abc1234",
            Canned::json(200, r#"{"sha":"abc1234000000000000000000000000000000000"}"#),
        );
        Arc::new(fake)
    }

    fn sent(fake: &Arc<gitea_core::http::FakeTransport>) -> serde_json::Value {
        testing::body(fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews")
    }

    #[test]
    fn pending_sends_event_pending_without_a_body() {
        let fake = fake();
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--pending", "--line", "README.md:1=later"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        let body = sent(&fake);
        assert_eq!(body["event"], "PENDING");
        assert_eq!(body["body"], "", "an inline comment is enough");
    }

    /// Bug this prevents — measured on Gitea 28.4: a pending review with neither a body nor an
    /// inline comment is a 422 (`review requires a body or a comment`). Asked for here instead.
    #[test]
    fn a_pending_review_with_nothing_in_it_asks_for_a_body() {
        let fake = fake();
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--pending", "--no-input"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--body"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// My draft: pending, written by me (`Me`, as Gitea may spell it), with a body and two
    /// inline comments; and someone else's, which an admin can see.
    const MY_DRAFT: &str = r#"[{"id":7,"state":"PENDING","body":"half-written","comments_count":2,"user":{"login":"Me"}},
                           {"id":8,"state":"PENDING","user":{"login":"someone"}}]"#;

    /// Bug this prevents — read from Gitea 28.4's `SubmitReview`: any review that is not pending
    /// finds the author's pending review (`GetCurrentReview`) and publishes it with this verdict,
    /// replacing its body. So `gea pr review -a` with a draft started in the browser approved,
    /// and published, comments nobody had finished writing. Refused, naming the draft and the
    /// command that finishes it; nothing is sent.
    #[test]
    fn a_verdict_over_my_pending_draft_is_refused_naming_it() {
        for verdict in [
            &["-a"][..],
            &["-c", "-b", "x"][..],
            &["-r", "-b", "x"][..],
            &["--line", "README.md:1=x"][..],
        ] {
            let fake = fake_with(MY_DRAFT);
            let mut argv = vec!["pr", "review", "42", "-R", "o/r"];
            argv.extend_from_slice(verdict);
            let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{verdict:?}: {e}");
            let said = format!("{e} {:?}", e.ctx.hint);
            assert!(said.contains("pending review 7"), "{said}");
            assert!(said.contains("2 inline comments"), "{said}");
            assert!(said.contains("pr review submit 42"), "{said}");
            assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
        }
        // Someone else's draft is theirs: Gitea's lookup is by author, so it is not touched.
        let fake = fake_with(r#"[{"id":8,"state":"PENDING","user":{"login":"someone"}}]"#);
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(sent(&fake)["event"], "APPROVED");
    }

    /// Bug this prevents — read from Gitea 28.4's `SubmitReview`, which replaces a pending
    /// review's body and commit with the ones sent: a second `--pending --line …` with no `-b`
    /// sent `""` and wiped the body the first one wrote. Added to a draft, a pending review
    /// sends the draft's body unless a new one is given, and a draft with words needs no more.
    #[test]
    fn a_second_pending_review_adds_to_the_draft_and_keeps_its_body() {
        let mine = r#"[{"id":7,"state":"PENDING","body":"half-written","comments_count":2,"user":{"login":"me"}}]"#;
        let fake = fake_with(mine);
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--pending", "--line", "README.md:1=more"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(sent(&fake)["body"], "half-written");

        let fake = fake_with(mine);
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--pending", "-b", "rewritten"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(sent(&fake)["body"], "rewritten");
    }

    /// Bug this prevents: adding to a draft sent the head as `commit_id`, and Gitea moves the
    /// whole draft to the commit sent, so `submit`'s check of a draft against an older head was
    /// defeated by any later `--pending`. The draft keeps its own commit; new comments on a head
    /// that moved since (Gitea places them on its lines) are confirmed first.
    #[test]
    fn adding_to_a_draft_keeps_its_commit_and_confirms_comments_on_a_moved_head() {
        let old =
            r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"0ld","user":{"login":"me"}}]"#;
        let line = ["pr", "review", "42", "-R", "o/r", "--pending", "--line", "README.md:1=x"];
        let fake = fake_with(old);
        let mut argv = line.to_vec();
        argv.push("--no-input");
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let said = e.to_string();
        assert!(said.contains("0ld") && said.contains("abc") && said.contains("--yes"), "{said}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());

        argv.push("--yes");
        let fake = fake_with(old);
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(sent(&fake)["commit_id"], "0ld");

        // A new body alone places nothing on a line: no question, and the commit is kept.
        let fake = fake_with(old);
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--pending", "-b", "new", "--no-input"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(sent(&fake)["commit_id"], "0ld");
    }

    /// Bug this prevents: a `--pending` with no comment and no new body sent the draft back as it
    /// was, a write that did nothing but move its commit. Refused as having nothing to add.
    #[test]
    fn a_pending_review_that_adds_nothing_to_the_draft_is_refused() {
        let mine = r#"[{"id":7,"state":"PENDING","body":"half-written","comments_count":2,"user":{"login":"me"}}]"#;
        for extra in [&[][..], &["-b", "half-written"][..]] {
            let fake = fake_with(mine);
            let mut argv = vec!["pr", "review", "42", "-R", "o/r", "--pending", "--no-input"];
            argv.extend_from_slice(extra);
            let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{extra:?}: {e}");
            assert!(e.to_string().contains("nothing to add"), "{e}");
            assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
        }
    }

    /// Bug this prevents: the draft was looked at again only after `-e`, so one that changed
    /// while any other question was open (the body prompt, the confirmation of comments on a
    /// moved head) was overwritten with what this run read before. It is read again right before
    /// sending, and a draft whose id, body or comments changed is refused.
    #[test]
    fn a_draft_that_changed_before_sending_is_refused() {
        let was =
            r#"[{"id":7,"state":"PENDING","body":"a","comments_count":1,"user":{"login":"me"}}]"#;
        for now in [
            r#"[{"id":7,"state":"PENDING","body":"b","comments_count":1,"user":{"login":"me"}}]"#,
            r#"[{"id":7,"state":"PENDING","body":"a","comments_count":2,"user":{"login":"me"}}]"#,
            "[]",
        ] {
            let fake = fake_listing(was, now, Canned::json(200, r#"{"login":"me"}"#), "abc");
            let argv = ["pr", "review", "42", "-R", "o/r", "--pending", "--line", "README.md:1=x"];
            let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{now}: {e}");
            assert!(e.to_string().contains("changed"), "{e}");
            assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
        }
    }

    /// The note says the review was added to the draft, not started, when there was one.
    #[test]
    fn a_pending_review_added_to_a_draft_says_so() {
        let id = ReviewId::new(7);
        let added = pending_note(&found(), &host(), id, true);
        assert!(added.starts_with("Added to pending review 7 on #42"), "{added}");
        let started = pending_note(&found(), &host(), id, false);
        assert!(started.starts_with("Started pending review 7 on #42"), "{started}");
    }

    /// Two drafts of mine: which one Gitea would add to is its guess, so they are listed.
    #[test]
    fn a_pending_review_over_two_drafts_lists_them() {
        let two = r#"[{"id":7,"state":"PENDING","user":{"login":"me"}},{"id":9,"state":"PENDING","user":{"login":"me"}}]"#;
        let fake = fake_with(two);
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--pending", "-b", "x"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("7, 9"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// What a token without `read:user` gets from `GET /user`.
    fn no_read_user() -> Canned {
        Canned::json(
            403,
            r#"{"message":"token does not have at least one of required scope(s): [read:user]"}"#,
        )
    }

    /// Bug this prevents: looking for my drafts through `GET /user`, which needs `read:user`, so
    /// a token with only `write:repository` could not review at all. Gitea lists a pending review
    /// only to its author (and to admins), so with no login every visible draft counts as mine.
    #[test]
    fn a_token_that_cannot_read_the_user_still_reviews() {
        let fake = fake_as("[]", no_read_user());
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(sent(&fake)["event"], "APPROVED");

        let fake = fake_as(r#"[{"id":7,"state":"PENDING","user":{"login":"me"}}]"#, no_read_user());
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("pending review 7"), "{e}");
    }

    /// Bug this prevents: `--commit OLD --line …` with no draft put the comments on the head's
    /// lines (Gitea places them against the pull ref) while the review was pinned to OLD, without
    /// a word. Confirmed first; `--yes` off a terminal.
    #[test]
    fn comments_on_a_named_commit_other_than_the_head_are_confirmed_without_a_draft() {
        let mut argv = vec![
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "-c",
            "-b",
            "x",
            "--commit",
            "abc1234",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let fake = fake_with("[]");
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("--yes"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
        argv.push("--yes");
        let fake = fake_with("[]");
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(sent(&fake)["commit_id"], "abc1234000000000000000000000000000000000");
    }

    /// Bug this prevents: an approval pinned with `--commit` to an older commit went in stale
    /// without a word, though whether a stale approval counts toward the required approvals is
    /// the base branch's protection's `ignore_stale_approvals`. A note says so, read from it.
    #[test]
    fn a_stale_approval_says_whether_it_counts() {
        for (ignore, official, protected, says) in [
            (true, true, true, "does not count"),
            // Bug this prevents: said to count, though whether it does is also the whitelist
            // and how many approvals are required; only staleness is spoken for.
            (false, true, true, "stale alone does not keep it from counting"),
            // Bug this prevents: an approval that is not official (the reviewer is not on the
            // approvals whitelist) said to count; Gitea counts only official approvals.
            (false, false, true, "not an official approval"),
            // Bug this prevents: an unprotected branch, which requires no approvals at all, read
            // as "not official, so it does not count", as if approvals were required.
            (false, false, false, "not protected"),
        ] {
            let fake = testing::on(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls/42",
                Canned::json(200, PR),
            );
            let fake = testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/git/refs/pull/42/head",
                pull_ref("abc"),
            );
            let fake =
                testing::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
            let fake = testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/pulls/42/reviews",
                testing::one_page("[]"),
            );
            let fake = testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/commits/abc1234",
                Canned::json(200, r#"{"sha":"abc1234000000000000000000000000000000000"}"#),
            );
            let fake = testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/git/commits/abc1234",
                Canned::json(200, r#"{"sha":"abc1234000000000000000000000000000000000"}"#),
            );
            let fake = testing::on(
                fake,
                "POST",
                "/api/v1/repos/o/r/pulls/42/reviews",
                Canned::json(
                    200,
                    format!(
                        r#"{{"id":10,"state":"APPROVED","stale":true,"official":{official},"user":{{"login":"me"}}}}"#
                    ),
                ),
            );
            let fake = testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/branches/main",
                Canned::json(
                    200,
                    format!(
                        r#"{{"name":"main","protected":{protected},"effective_branch_protection_name":"main"}}"#
                    ),
                ),
            );
            let fake = Arc::new(testing::on(
                fake,
                "GET",
                "/api/v1/repos/o/r/branch_protections/main",
                Canned::json(
                    200,
                    format!(r#"{{"rule_name":"main","ignore_stale_approvals":{ignore}}}"#),
                ),
            ));
            let said = testing::asides(|| {
                let argv = ["pr", "review", "42", "-R", "o/r", "-a", "--commit", "abc1234"];
                testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
            });
            let note =
                said.iter().find(|s| s.contains("stale")).unwrap_or_else(|| panic!("{said:?}"));
            assert!(note.contains(says), "{note}");
            // Where the protection was read, the note names the setting it read.
            if protected && official {
                assert!(note.contains("ignore_stale_approvals"), "{note}");
            }
        }
    }

    /// Bug this prevents: inline comments sent after a question that was not about the head
    /// (a `--commit` that moves a draft written on another commit), the head read again only for
    /// a question about it, so a push while the question was open put the comments on lines
    /// nobody saw: Gitea places them on the head's. With inline comments, the head is read again
    /// after any question, and a move refuses the review.
    #[test]
    fn inline_comments_refuse_a_head_moved_during_any_question() {
        let draft = r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"old","comments_count":1,"user":{"login":"me"}}]"#;
        let full = "abc1234000000000000000000000000000000000";
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let moving = testing::on_fn(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/git/refs/pull/42/head",
            move |_| {
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                pull_ref(if n < 2 { full } else { "pushed" })
            },
        );
        let me = Canned::json(200, r#"{"login":"me"}"#);
        let fake = build_fake_over(moving, (draft, draft), me, pull_ref(full));
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--commit",
            "abc1234",
            "--line",
            "README.md:1=x",
            "--yes",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("moved"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: a refusal of a review whose verdict came only from `--line` said to run
    /// it again "with --pending in place of --comment", a flag that was never given.
    #[test]
    fn a_verdict_implied_by_lines_says_add_pending() {
        let fake = fake_with(MY_DRAFT);
        let argv = ["pr", "review", "42", "-R", "o/r", "--line", "README.md:1=x"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("add --pending") && !hint.contains("in place of"), "{hint}");
    }

    /// Bug this prevents: `--in-editor --pending` with two drafts of mine opened the editor, and
    /// only refused once the comments were written. Refused before the diff is read.
    #[test]
    fn an_editor_pending_review_over_two_drafts_is_refused_before_the_editor() {
        let two = r#"[{"id":7,"state":"PENDING","user":{"login":"me"}},{"id":9,"state":"PENDING","user":{"login":"me"}}]"#;
        let fake = fake_with(two);
        crate::runtime::testing::configure("editor", "false");
        let argv = ["pr", "review", "42", "-R", "o/r", "--in-editor", "--pending"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("7, 9"), "{e}");
        assert!(testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls/42.diff").is_empty());
    }

    /// Without a login, what is compared before sending is what can change what this review
    /// does: the drafts in view (by id), each one's commit and body (any of them may be the
    /// caller's), and, when only one is in view (the one it would be folded into), its comments.
    /// Listed in another order is no change.
    #[test]
    fn with_no_login_only_changes_that_affect_the_review_refuse_it() {
        let draft = |id: u8, body: &str, commit: &str, who: &str| {
            format!(
                r#"{{"id":{id},"state":"PENDING","body":"{body}","commit_id":"{commit}","user":{{"login":"{who}"}}}}"#
            )
        };
        let list = |d: &[String]| format!("[{}]", d.join(","));
        let two = list(&[draft(7, "a", "c1", "someone"), draft(8, "b", "c2", "other")]);
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--yes",
            "-b",
            "mine",
            "--line",
            "README.md:1=x",
        ];
        let goes = |then: String| {
            let fake = fake_listing(&two, &then, no_read_user(), "abc");
            testing::run_argv(&argv, fake.clone(), testing::checkout).map(|()| sent(&fake))
        };
        // Reordered: no change.
        goes(list(&[draft(8, "b", "c2", "other"), draft(7, "a", "c1", "someone")])).unwrap();
        // Either draft's body edited, with two in view: a change, as either may be the caller's.
        goes(list(&[draft(7, "a", "c1", "someone"), draft(8, "b, edited", "c2", "other")]))
            .unwrap_err();
        goes(list(&[draft(7, "a", "c1", "someone"), draft(8, "b", "c2", "other")])).unwrap();
        // A draft moved to another commit, one gone, or one more: refused.
        for then in [
            list(&[draft(7, "a", "c1", "someone"), draft(8, "b", "c3", "other")]),
            list(&[draft(7, "a", "c1", "someone")]),
            list(&[
                draft(7, "a", "c1", "someone"),
                draft(8, "b", "c2", "other"),
                draft(9, "", "c1", "x"),
            ]),
        ] {
            let e = goes(then.clone()).unwrap_err();
            assert!(e.to_string().contains("changed"), "{then}: {e}");
        }
        // The only draft in view (the one it would be folded into): its body is compared.
        let one = list(&[draft(7, "a", "c1", "someone")]);
        let fake = fake_listing(
            &one,
            &list(&[draft(7, "a, edited", "c1", "someone")]),
            no_read_user(),
            "abc",
        );
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("changed"), "{e}");
    }

    /// The routes of an open #42 from `o/r` itself, its pull ref refused, whose head is `first`
    /// when the pull request is first read and `then` after.
    fn same_repo_refused(
        first: &str,
        then: &str,
        me: Canned,
    ) -> Arc<gitea_core::http::FakeTransport> {
        same_repo_with((first, then), refused_ref(), me, "[]")
    }

    /// An open #42 from `o/r` itself, its head `first` when first read and `then` after, its pull
    /// ref answered with `pull_ref`, its reviews `reviews`.
    fn same_repo_with(
        (first, then): (&str, &str),
        pull_ref: Canned,
        me: Canned,
        reviews: &str,
    ) -> Arc<gitea_core::http::FakeTransport> {
        let pr = |sha: &str| {
            format!(
                r#"{{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42","head":{{"ref":"feature","label":"feature","sha":"{sha}","repo":{{"full_name":"o/r","name":"r","owner":{{"login":"o"}}}}}},"base":{{"ref":"main","label":"main","sha":"def","repo":{{"full_name":"o/r","name":"r","owner":{{"login":"o"}}}}}}}}"#
            )
        };
        editor_fake_moving((&pr(first), &pr(then)), pull_ref, me, (reviews, reviews))
    }

    /// Bug this prevents: with the pull ref refused, a review of a pull request from the
    /// repository itself was pinned to its `head.sha`, a guess at the ref. No commit is sent when
    /// the ref cannot be read; Gitea takes its own.
    #[test]
    fn with_a_refused_pull_ref_no_commit_is_ever_sent() {
        let fake = same_repo_refused("abc", "abc", Canned::json(200, r#"{"login":"me"}"#));
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert!(
            sent(&fake).get("commit_id").is_none_or(serde_json::Value::is_null),
            "{}",
            sent(&fake)
        );
    }

    /// Bug this prevents: unpinned (the ref refused), a review of an open pull request from the
    /// repository itself went to whatever was pushed while it was written. Its `head.sha`, read
    /// before and again after, is compared: a move is asked about, with --yes off a terminal.
    #[test]
    fn with_a_refused_pull_ref_a_moved_same_repository_head_is_asked_about() {
        let fake = same_repo_refused("abc", "m0ved", Canned::json(200, r#"{"login":"me"}"#));
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert!(e.to_string().contains("m0ved") && e.to_string().contains("--yes"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: with the pull ref refused, nothing said why no move was checked for a
    /// fork, or a closed pull request; the note says, by cause.
    #[test]
    fn the_unchecked_note_says_its_cause() {
        let closed = r#"{"number":42,"title":"t","state":"closed","html_url":"https://forge.test/o/r/pulls/42","head":{"ref":"feature","label":"feature","sha":"abc","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"}}},"base":{"ref":"main","label":"main","sha":"def"}}"#;
        let fork = r#"{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42","head":{"ref":"feature","label":"feature","sha":"abc","repo":{"full_name":"them/r","name":"r","owner":{"login":"them"}}},"base":{"ref":"main","label":"main","sha":"def"}}"#;
        // Bug this prevents: an open pull request whose head repository is gone (no `repo`)
        // called a fork's branch.
        for (pr, cause) in [(fork, "fork"), (PR, "gone"), (closed, "closed")] {
            let said = testing::asides(|| {
                let fake = editor_fake(
                    pr,
                    refused_ref(),
                    Canned::json(200, r#"{"login":"me"}"#),
                    ("[]", "[]"),
                );
                let argv = ["pr", "review", "42", "-R", "o/r", "-c", "-b", "x"];
                testing::run_argv(&argv, fake, testing::checkout).unwrap();
            });
            let note = said
                .iter()
                .find(|s| s.contains("not checked"))
                .unwrap_or_else(|| panic!("{said:?}"));
            assert!(note.contains(cause) && note.contains("read:repository"), "{note}");
        }
    }

    /// Bug this prevents: without a login, `--pending` with no commit was sent without a word,
    /// though Gitea fills the empty commit with its pull ref's head and moves the caller's own
    /// draft there, if one in view is theirs. Asked, unless every draft in view is on that head.
    #[test]
    fn with_no_login_a_pending_review_asks_before_gitea_moves_a_draft_to_the_head() {
        let on = |commit: &str| {
            format!(
                r#"[{{"id":7,"state":"PENDING","body":"theirs","commit_id":"{commit}","user":{{"login":"someone"}}}}]"#
            )
        };
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "-b",
            "x",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let fake = fake_as(&on("0ld"), no_read_user());
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("current head") && e.to_string().contains("--yes"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
        let fake = fake_as(&on("abc"), no_read_user());
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
    }

    /// Bug this prevents: without a login and two drafts in view, the hint dropped how to add
    /// this review's comments to a draft, along with the `submit` it no longer offers.
    #[test]
    fn with_no_login_and_two_drafts_the_hint_keeps_how_to_add_the_comments() {
        let fake = fake_as(MY_DRAFT, no_read_user());
        let argv = ["pr", "review", "42", "-R", "o/r", "--line", "README.md:1=x"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("add --pending") && hint.contains("read:user"), "{hint}");
    }

    /// Bug this prevents: the refusal after `--in-editor` pointed at "the file named below" even
    /// when no file was saved; the file is named only where it is, by what keeps it.
    #[test]
    fn a_refusal_names_no_file_it_did_not_save() {
        let a = args(&["gea", "--in-editor", "-c"]);
        let e =
            refuse_over(&found(), &host(), &ReviewStateType::Comment, (&mine_draft(), true), &a, 1)
                .unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("--in-editor --pending") && !hint.contains("file"), "{hint}");
    }

    /// Bug this prevents: the rerun suggested after an `--in-editor` refusal dropped the verdict
    /// flag it was given and the body: it says `--in-editor --pending` in place of the flag, and
    /// carries `-b`.
    #[test]
    fn the_editor_rerun_hint_replaces_the_flag_and_carries_the_body() {
        let a = args(&["gea", "--in-editor", "-c", "-b", "needs work"]);
        let e =
            refuse_over(&found(), &host(), &ReviewStateType::Comment, (&mine_draft(), true), &a, 1)
                .unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("in place of --comment"), "{hint}");
        // Bug this prevents: the command written out by hand, without the pull request or the
        // repository it is on.
        let rerun = hint.split('`').find(|c| c.contains("--in-editor")).expect("a command");
        assert!(
            rerun.contains("pr review 42 --in-editor --pending") && rerun.contains("-R o/r"),
            "{rerun}"
        );
        assert!(rerun.contains("-b 'needs work'"), "{rerun}");
    }

    /// Bug this prevents: without a login and two drafts in view, the refusal of a verdict
    /// suggested `submit`, which is then refused for the same reason. Only read:user is offered.
    #[test]
    fn with_no_login_and_two_drafts_only_read_user_is_suggested() {
        let fake = fake_as(MY_DRAFT, no_read_user());
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("read:user") && !hint.contains("review submit"), "{hint}");
    }

    /// Bug this prevents: a body that was the draft's own, untouched in the editor, written to a
    /// recover file on a refusal, though nothing of it was lost.
    #[test]
    fn an_untouched_draft_body_is_not_kept_in_a_file() {
        let was = r#"[{"id":7,"state":"PENDING","body":"half-written","comments_count":1,"user":{"login":"me"}}]"#;
        let now = r#"[{"id":7,"state":"PENDING","body":"edited in the browser","comments_count":1,"user":{"login":"me"}}]"#;
        let fake = fake_listing(was, now, Canned::json(200, r#"{"login":"me"}"#), "abc");
        crate::runtime::testing::configure("editor", "true");
        let argv =
            ["pr", "review", "42", "-R", "o/r", "--pending", "-e", "--line", "README.md:1=x"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("changed"), "{e}");
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(!hint.contains("saved in"), "{hint}");
    }

    /// Bug this prevents: a reviewer who may read pull requests but not code gets a 403 for
    /// `git/refs/pull/42/head`, and that stopped the review. It is taken as no ref.
    #[test]
    fn a_pull_ref_the_token_may_not_read_is_no_ref() {
        let me = Canned::json(200, r#"{"login":"me"}"#);
        let denied = Canned::json(
            403,
            r#"{"message":"token does not have at least one of required scope(s): [read:repository]"}"#,
        );
        let fake = fake_ref("[]", me, denied);
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert!(
            sent(&fake).get("commit_id").is_none_or(serde_json::Value::is_null),
            "{}",
            sent(&fake)
        );
    }

    /// Bug this prevents: `--pending --commit SHA --line …` on a draft of SHA put the comments on
    /// the head's lines while the draft stayed on SHA, without a word, when the head had moved.
    #[test]
    fn comments_on_a_named_commit_other_than_the_head_are_confirmed() {
        let draft = r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"abc1234000000000000000000000000000000000","user":{"login":"me"}}]"#;
        let fake = fake_with(draft);
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--commit",
            "abc1234",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("--yes"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: `--pending --commit SHA` alone, to move a draft, refused as adding
    /// nothing. It moves the draft, once confirmed.
    #[test]
    fn a_pending_review_that_only_moves_the_draft_is_sent() {
        let old =
            r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"0ld","user":{"login":"me"}}]"#;
        let fake = fake_with(old);
        let argv = ["pr", "review", "42", "-R", "o/r", "--pending", "--commit", "abc1234", "--yes"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(sent(&fake)["commit_id"], "abc1234000000000000000000000000000000000");
        assert_eq!(sent(&fake)["body"], "b");
    }

    /// Bug this prevents: the draft's body given back with a trailing newline (an editor saved
    /// untouched, a file) counted as a change, and an empty write was sent.
    #[test]
    fn a_body_differing_only_in_trailing_space_adds_nothing() {
        let mine = r#"[{"id":7,"state":"PENDING","body":"half-written","comments_count":2,"user":{"login":"me"}}]"#;
        let fake = fake_with(mine);
        let argv =
            ["pr", "review", "42", "-R", "o/r", "--pending", "-b", "half-written\n", "--no-input"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("nothing to add"), "{e}");
    }

    /// Bug this prevents: without a login, `-b ''` refused with advice to leave `-b` out to keep
    /// the draft's body, which is not kept then.
    #[test]
    fn with_no_login_an_empty_body_refusal_does_not_offer_the_drafts() {
        let theirs = r#"[{"id":7,"state":"PENDING","body":"theirs","comments_count":1,"user":{"login":"someone"}}]"#;
        let fake = fake_as(theirs, no_read_user());
        let argv =
            ["pr", "review", "42", "-R", "o/r", "--pending", "-b", "", "--line", "README.md:1=x"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(!e.to_string().contains("leave"), "{e}");
    }

    /// Bug this prevents: with `refs/pull/42/head` unreadable, the review was pinned to the
    /// pull request's `head.sha`, which for a fork is its branch and can be ahead of what the
    /// base repository has. No commit is sent then; Gitea takes its own pull ref.
    #[test]
    fn with_no_pull_ref_no_commit_is_sent() {
        let me = Canned::json(200, r#"{"login":"me"}"#);
        let fake = fake_ref(
            "[]",
            me,
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert!(
            sent(&fake).get("commit_id").is_none_or(serde_json::Value::is_null),
            "{}",
            sent(&fake)
        );
    }

    /// Bug this prevents: a draft moved to another commit while this review was written was not
    /// seen as changed (only its id, body and comment count were compared), so the commit read
    /// before was sent back over it.
    #[test]
    fn a_draft_moved_to_another_commit_before_sending_is_refused() {
        let was = r#"[{"id":7,"state":"PENDING","body":"a","comments_count":1,"commit_id":"abc","user":{"login":"me"}}]"#;
        let now = r#"[{"id":7,"state":"PENDING","body":"a","comments_count":1,"commit_id":"n3w","user":{"login":"me"}}]"#;
        let fake = fake_listing(was, now, Canned::json(200, r#"{"login":"me"}"#), "abc");
        let argv = ["pr", "review", "42", "-R", "o/r", "--pending", "--line", "README.md:1=x"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("changed"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: "its body were not sent". The verb follows the count.
    #[test]
    fn a_refused_verdict_says_was_or_were_by_count() {
        for (extra, says) in [
            (&["-b", "x"][..], "this review's body was not sent"),
            (&["--line", "README.md:1=x"][..], "this review's 1 inline comment was not sent"),
            (
                &["--line", "README.md:1=x", "-b", "x"][..],
                "this review's 1 inline comment and its body were not sent",
            ),
        ] {
            let fake = fake_with(MY_DRAFT);
            let mut argv = vec!["pr", "review", "42", "-R", "o/r", "-c"];
            argv.extend_from_slice(extra);
            let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
            assert!(e.to_string().contains(says), "{extra:?}: {e}");
        }
    }

    /// Bug this prevents: the "could not read who you are" note printed on every run of a token
    /// without read:user, though it matters only when a pending review is in view.
    #[test]
    fn the_unknown_login_note_shows_only_with_a_draft_in_view() {
        let said = testing::asides(|| {
            let fake = fake_as("[]", no_read_user());
            let argv = ["pr", "review", "42", "-R", "o/r", "--pending", "--yes", "-b", "b"];
            testing::run_argv(&argv, fake, testing::checkout).unwrap();
        });
        assert!(said.iter().all(|s| !s.contains("who you are")), "{said:?}");
        let said = testing::asides(|| {
            let theirs = r#"[{"id":7,"state":"PENDING","user":{"login":"someone"}}]"#;
            let fake = fake_as(theirs, no_read_user());
            let argv = ["pr", "review", "42", "-R", "o/r", "--pending", "--yes", "-b", "b"];
            testing::run_argv(&argv, fake, testing::checkout).unwrap();
        });
        assert_eq!(said.iter().filter(|s| s.contains("who you are")).count(), 1, "{said:?}");
    }

    /// Bug this prevents: reading `GET /user` once per draft lookup (twice a run, so its notice
    /// twice), and taking any failure of it, a server error too, as "no read:user scope". It is
    /// read once, and only a 403 falls back.
    #[test]
    fn the_login_is_read_once_and_only_a_refusal_falls_back() {
        let fake = fake_as("[]", no_read_user());
        let argv =
            ["pr", "review", "42", "-R", "o/r", "--pending", "-b", "b", "--line", "README.md:1=x"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(testing::calls(&fake, "GET", "/api/v1/user").len(), 1);

        let fake = fake_as("[]", Canned::json(500, r#"{"message":"boom"}"#));
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_ne!(e.exit_code(), 2, "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: with no login (an admin sees every draft), the refusal of a verdict
    /// called the visible drafts "yours" and offered to delete them. It names each draft's author,
    /// and offers no delete.
    #[test]
    fn with_no_login_a_refused_verdict_names_authors_and_offers_no_delete() {
        let fake = fake_as(MY_DRAFT, no_read_user());
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let said = format!("{e} {}", e.ctx.hint.clone().unwrap_or_default());
        assert!(said.contains("by Me") && said.contains("by someone"), "{said}");
        assert!(!said.contains("review delete"), "{said}");
    }

    /// Bug this prevents: with no login, a `--pending` took a visible draft's body and commit,
    /// which may be another user's. It sends only what this run gives, and with a draft in view
    /// it needs a body, since an empty one would wipe the draft's if it is the caller's.
    #[test]
    fn with_no_login_a_pending_review_reuses_nothing_of_a_draft() {
        let theirs = r#"[{"id":7,"state":"PENDING","body":"theirs","commit_id":"0ld","comments_count":1,"user":{"login":"someone"}}]"#;
        let fake = fake_as(theirs, no_read_user());
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--yes",
            "-b",
            "mine",
            "--line",
            "README.md:1=x",
        ];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(sent(&fake)["body"], "mine");
        // No commit either: if the draft is the caller's, sending the head would move it, and
        // `submit` could no longer see what it was written on.
        assert!(
            sent(&fake).get("commit_id").is_none_or(serde_json::Value::is_null),
            "{}",
            sent(&fake)
        );

        let fake = fake_as(theirs, no_read_user());
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--yes",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("read:user"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: `--pending --commit SHA` on a draft moved the whole draft to SHA without
    /// a word. Moving it is confirmed first (`--yes`).
    #[test]
    fn a_named_commit_never_silently_moves_a_draft() {
        let old =
            r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"0ld","user":{"login":"me"}}]"#;
        let mut argv = vec![
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--commit",
            "abc1234",
            "-b",
            "new",
            "--no-input",
        ];
        let fake = fake_with(old);
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("0ld") && e.to_string().contains("--yes"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());

        argv.push("--yes");
        let fake = fake_with(old);
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(sent(&fake)["commit_id"], "abc1234000000000000000000000000000000000");
    }

    /// Bug this prevents: `-b ''`, or an editor seeded with the draft's body and emptied, sent
    /// `""` over the draft's body. The flag is refused; the emptied editor cancels.
    #[test]
    fn an_empty_body_never_replaces_the_drafts() {
        let mine = r#"[{"id":7,"state":"PENDING","body":"half-written","comments_count":2,"user":{"login":"me"}}]"#;
        let fake = fake_with(mine);
        let argv =
            ["pr", "review", "42", "-R", "o/r", "--pending", "-b", "", "--line", "README.md:1=x"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());

        let fake = fake_with(mine);
        crate::runtime::testing::configure("editor", ": >");
        let argv =
            ["pr", "review", "42", "-R", "o/r", "--pending", "-e", "--line", "README.md:1=x"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Cancelled), "{e:?}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: a body typed in the editor lost to a refusal that came after it (a
    /// draft started meanwhile). It is saved in a file the refusal names.
    #[test]
    fn a_body_typed_before_a_refusal_is_kept() {
        let fake = fake_listing("[]", MY_DRAFT, Canned::json(200, r#"{"login":"me"}"#), "abc");
        crate::runtime::testing::configure("editor", "printf 'typed words' >");
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-c", "-e"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let hint = e.ctx.hint.clone().unwrap_or_default();
        let path = hint.rsplit("saved in ").next().expect("a path").trim();
        let kept = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{hint}: {e}"));
        let _ = std::fs::remove_file(path);
        assert_eq!(kept, "typed words", "{hint}");
    }

    /// Bug this prevents: `pr review --in-editor -b "looks good"` with no comment written and no
    /// verdict saying "nothing to send" and dropping the body. A body given is something to
    /// send: the verdict is asked for (or, unable to ask, refused with exit 2).
    #[test]
    fn an_editor_review_with_a_body_is_never_dropped() {
        assert!(nothing_to_send(true, true, false), "no comments, no verdict, no body");
        assert!(!nothing_to_send(true, true, true), "a body is something to send");
        assert!(!nothing_to_send(false, true, false));
        assert!(!nothing_to_send(true, false, false));
    }

    /// Bug this prevents: `-b ''` (or an empty `-F` file) on a review that needs words read as
    /// "never mind" and exiting as cancelled. Only an emptied editor or prompt cancels; an empty
    /// flag is a usage error naming the ways to give the body.
    #[test]
    fn an_empty_body_flag_is_a_usage_error_not_a_cancel() {
        let fake = fake();
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-c", "-b", "  "],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e:?}");
        let said = e.to_string();
        assert!(said.contains("-b") && said.contains("-F") && said.contains("-e"), "{said}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    #[test]
    fn commit_is_expanded_and_sent_as_commit_id() {
        let fake = fake();
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a", "--commit", "abc1234"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(sent(&fake)["commit_id"], "abc1234000000000000000000000000000000000");
    }

    /// Bug this prevents: `--in-editor -a` over a pending draft opened the diff in the editor,
    /// let the comments be written, and only then refused. The drafts are looked for first.
    #[test]
    fn an_editor_review_with_a_verdict_over_a_draft_is_refused_before_the_editor() {
        let fake = fake_with(MY_DRAFT);
        crate::runtime::testing::configure("editor", "false");
        let argv = ["pr", "review", "42", "-R", "o/r", "--in-editor", "-a"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("pending review 7"), "{e}");
        assert!(testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls/42.diff").is_empty());
    }

    /// Bug this prevents: the refusal of a verdict over a draft said how to finish the draft but
    /// not that this run's body and comments were dropped, nor how to keep them. It says they
    /// were not sent, how to add the comments to the draft first, and carries `-b` into the
    /// `submit` it suggests.
    #[test]
    fn a_refused_verdict_says_its_own_words_were_not_sent_and_how_to_keep_them() {
        let fake = fake_with(MY_DRAFT);
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "-r",
            "-b",
            "needs work",
            "--line",
            "README.md:1=x",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        let said = format!("{e} {}", e.ctx.hint.clone().unwrap_or_default());
        assert!(said.contains("1 inline comment and its body were not sent"), "{said}");
        assert!(said.contains("--pending"), "{said}");
        let submit = said.split('`').find(|c| c.contains("review submit")).expect("a submit");
        assert!(
            submit.contains("--request-changes") && submit.contains("-b 'needs work'"),
            "{said}"
        );
    }

    /// Bug this prevents — read from Gitea 28.4's `CreatePullReview`: a review sent with no
    /// `commit_id` is filed against the head the server sees when it arrives, so an approval
    /// typed while someone pushed landed, fresh, on code its author never saw. Every review is
    /// sent against the head read before any editor opened, which Gitea marks stale if the head
    /// has moved since.
    #[test]
    fn a_review_is_pinned_to_the_head_read_before_any_editor() {
        for verdict in [&["-a"][..], &["-c", "-b", "x"][..], &["-r", "-b", "x"][..]] {
            let fake = fake();
            let mut argv = vec!["pr", "review", "42", "-R", "o/r"];
            argv.extend_from_slice(verdict);
            testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
            assert_eq!(sent(&fake)["commit_id"], "abc", "{verdict:?}");
        }
    }

    /// Bug this prevents — read from Gitea 28.4: a review is judged stale against
    /// `refs/pull/N/head` in the base repository (`SubmitReview` reads `GetRefCommitID` of
    /// `GetGitHeadRefName`), while a fork's `head.sha` is its branch, which can be ahead of what
    /// the base repository has. The review is pinned to the base repository's ref.
    #[test]
    fn a_review_is_pinned_to_the_base_repositorys_pull_ref() {
        let fake = fake_full("[]", Canned::json(200, r#"{"login":"me"}"#), "f0f0f0f");
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(sent(&fake)["commit_id"], "f0f0f0f");
    }

    #[test]
    fn comments_file_comments_travel_with_the_review() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, r#"[{"path":"README.md","body":"hm","old_position":2}]"#).unwrap();
        let fake = fake();
        let p = path.display().to_string();
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--comments-file", &p, "--line", "src/new.rs:3=x"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(
            sent(&fake)["comments"],
            serde_json::json!([
                {"path": "src/new.rs", "body": "x", "new_position": 3},
                {"path": "README.md", "body": "hm", "old_position": 2},
            ])
        );
        assert_eq!(sent(&fake)["event"], "COMMENT");
    }

    #[test]
    fn comments_file_paths_outside_the_diff_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.json");
        std::fs::write(&path, r#"[{"path":"src/nwe.rs","body":"typo","new_position":2}]"#).unwrap();
        let fake = fake();
        let p = path.display().to_string();
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--comments-file", &p],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("src/nwe.rs"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// A pull ref the token may not read.
    fn refused_ref() -> Canned {
        Canned::json(
            403,
            r#"{"message":"token does not have at least one of required scope(s): [read:repository]"}"#,
        )
    }

    /// The routes an `--in-editor` review reads and writes on #42 (read as `pr`, its pull ref
    /// answered with `pull_ref`), whose reviews are `first` when first listed and `then` after.
    fn editor_fake(
        pr: &str,
        pull_ref: Canned,
        me: Canned,
        lists: (&str, &str),
    ) -> Arc<gitea_core::http::FakeTransport> {
        editor_fake_moving((pr, pr), pull_ref, me, lists)
    }

    /// [`editor_fake`], #42 read as `pr_first` the first time and `pr_then` after.
    fn editor_fake_moving(
        (pr_first, pr_then): (&str, &str),
        pull_ref: Canned,
        me: Canned,
        (first, then): (&str, &str),
    ) -> Arc<gitea_core::http::FakeTransport> {
        let lists = std::sync::atomic::AtomicUsize::new(0);
        let (first, then) = (first.to_owned(), then.to_owned());
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let (pr_first, pr_then) = (pr_first.to_owned(), pr_then.to_owned());
        let f =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls/42", move |_| {
                let at_first = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                Canned::json(200, if at_first { pr_first.clone() } else { pr_then.clone() })
            });
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42.diff", Canned::text(200, DIFF));
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head", pull_ref);
        let f = testing::on(f, "GET", "/api/v1/user", me);
        let f = testing::on_fn(f, "GET", "/api/v1/repos/o/r/pulls/42/reviews", move |_| {
            let at_first = lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            testing::one_page(if at_first { &first } else { &then })
        });
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/7/comments",
            Canned::json(200, "[]"),
        );
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/files", testing::one_page(FILES));
        let f =
            testing::on(f, "POST", "/api/v1/repos/o/r/pulls/42/reviews", Canned::json(200, REVIEW));
        let full = r#"{"sha":"abc1234000000000000000000000000000000000"}"#;
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/commits/abc1234", Canned::json(200, full));
        let f =
            testing::on(f, "GET", "/api/v1/repos/o/r/git/commits/abc1234", Canned::json(200, full));
        Arc::new(f)
    }

    /// One draft of mine, as listed.
    fn mine_draft() -> Vec<PullReview> {
        serde_json::from_str(
            r#"[{"id":7,"state":"PENDING","body":"b","comments_count":1,"user":{"login":"me"}}]"#,
        )
        .expect("a review list")
    }

    /// The instance the refusals name.
    fn host() -> HostKey {
        HostKey::parse("git.example.org").expect("a host")
    }

    fn found() -> common::Found {
        let pr = gitea_model::PullRequest {
            number: gitea_core::types::ids::IssueIndex::new(42),
            ..gitea_model::PullRequest::default()
        };
        common::Found { slug: gitea_core::types::RepoSlug::new("o", "r"), pr }
    }

    #[tokio::test]
    async fn inline_comments_carry_the_side_in_the_position_the_api_reads() {
        let a = args(&["gea", "--line", "src/new.rs:3=new", "--old-line", "src/new.rs:9=old"]);
        let comments: Vec<LineComment> = a.lines.iter().chain(&a.old_lines).cloned().collect();
        let sent = check_paths(&testing::api(fake()), &found(), &host(), &comments).await.unwrap();
        assert_eq!(
            serde_json::to_value(&sent).unwrap(),
            serde_json::json!([
                {"path": "src/new.rs", "body": "new", "new_position": 3},
                {"path": "src/new.rs", "body": "old", "old_position": 9},
            ])
        );
    }

    /// Bug this prevents: a comment on a renamed file's old name accepted, though Gitea files
    /// review comments under the file's current name, so it landed where no view shows it. The
    /// old name is refused, naming the new one; either side of the diff is the new name's.
    #[tokio::test]
    async fn a_renamed_files_old_name_is_refused_naming_the_new_one() {
        let a = args(&["gea", "--old-line", "src/old.rs:9=old"]);
        let e =
            check_paths(&testing::api(fake()), &found(), &host(), &a.old_lines).await.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let said = e.to_string();
        assert!(said.contains("src/old.rs") && said.contains("src/new.rs"), "{said}");
    }

    #[tokio::test]
    async fn a_review_without_inline_comments_lists_no_files() {
        let fake = Arc::new(testing::transport());
        let api = testing::api(fake.clone());
        assert!(check_paths(&api, &found(), &host(), &[]).await.unwrap().is_empty());
        assert_eq!(fake.call_count(), 0);
    }

    const DIFF: &str = "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1,2 +1,2 @@\n keep\n-old\n+new\n";

    fn diff_api() -> gitea_client::Api {
        diff_api_at("")
    }

    /// [`diff_api`], with the pull request's head at `head` when it is read again.
    fn diff_api_at(head: &str) -> gitea_client::Api {
        diff_api_moving(head, head)
    }

    /// [`diff_api`], the base repository's `refs/pull/42/head` at `before` when first read and at
    /// `after` from then on (`""`: no such ref).
    fn diff_api_moving(before: &str, after: &str) -> gitea_client::Api {
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42.diff",
            Canned::text(200, DIFF),
        );
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let (before, after) = (before.to_owned(), after.to_owned());
        let f = testing::on_fn(f, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head", move |_| {
            let first = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            match if first { &before } else { &after } {
                sha if sha.is_empty() => Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
                sha => pull_ref(sha),
            }
        });
        let f =
            testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/reviews", testing::one_page("[]"));
        // Read again when there is no ref: a pull request that says no head.
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, r#"{"number":42}"#),
        );
        testing::api(Arc::new(f))
    }

    /// An "editor" that writes `# nit` under the `+new` line, as a person would.
    const NIT_EDITOR: &str =
        r##"f() { awk '{print} /^\+new$/{print "# nit"}' "$1" > "$1.t" && mv "$1.t" "$1"; }; f"##;

    #[tokio::test]
    async fn an_editor_comment_lands_on_the_line_above_it() {
        let editor = Interact::for_test(NIT_EDITOR);
        let edited =
            comments_on_diff(&diff_api(), &found(), &editor, &Unchecked::default(), |_| None)
                .await
                .unwrap();
        assert_eq!(
            edited.comments,
            [LineComment {
                path: "README.md".into(),
                line: 2,
                body: "nit".into(),
                side: Side::New
            }]
        );
    }

    /// Bug this prevents: a push while the editor was open moving the comments, which were
    /// posted with no commit and so landed on the new head's lines. The review is pinned to the
    /// head the diff was downloaded for.
    #[tokio::test]
    async fn an_editor_review_is_pinned_to_the_head_it_showed() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let mut at = found();
        at.pr.head = Some(gitea_model::PrBranchInfo { sha: sha.to_owned(), ..Default::default() });
        let editor = Interact::for_test(NIT_EDITOR);
        let edited =
            comments_on_diff(&diff_api_at(sha), &at, &editor, &Unchecked::default(), |_| None)
                .await
                .unwrap();
        assert_eq!(edited.commit.as_deref(), Some(sha));
    }

    /// Bug this prevents: a push between reading the pull request and downloading its diff, so
    /// the diff shown was the new head's while the review was pinned to the old one, and every
    /// comment landed on the wrong lines. The head is read again after the download; a moved
    /// head is refused before the editor opens.
    #[tokio::test]
    async fn a_head_that_moved_before_the_diff_was_read_is_refused() {
        let mut at = found();
        at.pr.head = Some(gitea_model::PrBranchInfo { sha: "a".repeat(40), ..Default::default() });
        let editor = Interact::for_test("false");
        let api = diff_api_moving(&"a".repeat(40), &"b".repeat(40));
        let e = comments_on_diff(&api, &at, &editor, &Unchecked::default(), |_| None)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("moved") && e.to_string().contains("bbbbbbb"), "{e}");
    }

    /// Bug this prevents: with `refs/pull/42/head` missing, the head read after the download was
    /// the pull request as read before it, so a push in between went unseen. For a pull request
    /// from the repository itself, whose `head.sha` follows the ref, it is read again.
    #[tokio::test]
    async fn with_no_pull_ref_the_head_is_read_again_after_the_diff() {
        let mut at = found();
        let repo = gitea_model::Repository { full_name: "o/r".to_owned(), ..Default::default() };
        at.pr.head = Some(gitea_model::PrBranchInfo {
            sha: "a".repeat(40),
            r#ref: "feature".to_owned(),
            label: "feature".to_owned(),
            repo: Some(repo),
            ..Default::default()
        });
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42.diff",
            Canned::text(200, DIFF),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/git/refs/pull/42/head",
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let moved =
            format!(r#"{{"number":42,"head":{{"ref":"feature","sha":"{}"}}}}"#, "b".repeat(40));
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42", Canned::json(200, moved));
        let api = testing::api(Arc::new(f));
        let e = comments_on_diff(
            &api,
            &at,
            &Interact::for_test("false"),
            &Unchecked::default(),
            |_| None,
        )
        .await
        .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("bbbbbbb"), "{e}");
    }

    /// Bug this prevents: with no pull ref, an editor review was pinned to the head the pull
    /// request reports, a guess at the ref: like a refused one, a missing ref pins nothing.
    #[tokio::test]
    async fn with_no_pull_ref_an_editor_review_is_unpinned() {
        let sha = "a".repeat(40);
        let mut at = found();
        at.pr.head = Some(gitea_model::PrBranchInfo { sha: sha.clone(), ..Default::default() });
        let editor = Interact::for_test(NIT_EDITOR);
        let edited =
            comments_on_diff(&diff_api_moving("", ""), &at, &editor, &Unchecked::default(), |_| {
                None
            })
            .await
            .unwrap();
        assert_eq!(edited.commit, None, "{sha}");
    }

    /// The routes `comments_on_diff` reads on a fork's #42 whose pull ref is refused: the head is
    /// `a…` when the pull request is first read (by the caller), `now` when read again.
    fn refused_fork_api(now: &str) -> gitea_client::Api {
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42.diff",
            Canned::text(200, DIFF),
        );
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head", refused_ref());
        let pr = format!(r#"{{"number":42,"head":{{"ref":"feature","sha":"{now}"}}}}"#);
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42", Canned::json(200, pr));
        let f =
            testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/reviews", testing::one_page("[]"));
        testing::api(Arc::new(f))
    }

    /// Bug this prevents: an `--in-editor` review of a fork whose pull ref was refused was pinned
    /// to the reported head (the fork's branch) and checked against it, though neither stands
    /// in for the ref. It is sent unpinned, and the note says the diff was Gitea's, of its ref.
    #[test]
    fn with_a_refused_fork_ref_an_editor_review_is_unpinned_and_says_why() {
        let mut at = found();
        at.pr.head = Some(gitea_model::PrBranchInfo { sha: "a".repeat(40), ..Default::default() });
        let editor = Interact::for_test(NIT_EDITOR);
        let mut result = None;
        let said = testing::asides(|| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let api = refused_fork_api(&"b".repeat(40));
            result = Some(rt.block_on(comments_on_diff(
                &api,
                &at,
                &editor,
                &Unchecked::default(),
                |_| None,
            )));
        });
        let edited = result.expect("ran").expect("not refused");
        assert_eq!(edited.commit, None);
        assert!(said.iter().any(|s| s.contains("diff")), "{said:?}");
    }

    /// Bug this prevents: an `--in-editor` review of a pull request from the repository itself,
    /// its pull ref refused, was pinned to its `head.sha`: no commit is sent without the ref.
    #[tokio::test]
    async fn with_a_refused_pull_ref_a_same_repository_editor_review_is_unpinned() {
        let mut at = found();
        let repo = gitea_model::Repository { full_name: "o/r".to_owned(), ..Default::default() };
        at.pr.head = Some(gitea_model::PrBranchInfo {
            sha: "a".repeat(40),
            r#ref: "feature".to_owned(),
            label: "feature".to_owned(),
            repo: Some(repo),
            ..Default::default()
        });
        let editor = Interact::for_test(NIT_EDITOR);
        let edited = comments_on_diff(
            &refused_fork_api(&"a".repeat(40)),
            &at,
            &editor,
            &Unchecked::default(),
            |_| None,
        )
        .await
        .unwrap();
        assert_eq!(edited.commit, None);
    }

    /// Bug this prevents: with the pull ref refused, the moved-head check was skipped for every
    /// pull request, though for one from the repository itself `head.sha` is the same branch the
    /// ref follows. It is compared against the pull request read again; only a fork's is skipped.
    #[tokio::test]
    async fn with_a_refused_pull_ref_a_same_repository_head_is_still_checked() {
        let mut at = found();
        let repo = gitea_model::Repository { full_name: "o/r".to_owned(), ..Default::default() };
        at.pr.head = Some(gitea_model::PrBranchInfo {
            sha: "a".repeat(40),
            r#ref: "feature".to_owned(),
            label: "feature".to_owned(),
            repo: Some(repo),
            ..Default::default()
        });
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42.diff",
            Canned::text(200, DIFF),
        );
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head", refused_ref());
        let moved =
            format!(r#"{{"number":42,"head":{{"ref":"feature","sha":"{}"}}}}"#, "b".repeat(40));
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42", Canned::json(200, moved));
        let api = testing::api(Arc::new(f));
        let e = comments_on_diff(
            &api,
            &at,
            &Interact::for_test("false"),
            &Unchecked::default(),
            |_| None,
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("moved"), "{e}");
    }

    /// Bug this prevents: an `--in-editor` review adding comments to a draft of a fork whose
    /// pull ref was refused went without a word, though the comments land on the head's lines,
    /// which cannot be compared with the draft's commit: asked, as with `--commit`; `--yes` sends
    /// it, the draft kept on its commit.
    #[test]
    fn a_refused_fork_ref_asks_about_comments_added_to_a_draft() {
        let draft = r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"0ld","comments_count":1,"user":{"login":"me"}}]"#;
        let mut argv = vec!["pr", "review", "42", "-R", "o/r", "--in-editor", "--pending"];
        let fake =
            editor_fake(PR, refused_ref(), Canned::json(200, r#"{"login":"me"}"#), (draft, draft));
        crate::runtime::testing::configure("editor", NIT_EDITOR);
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("--yes"), "{e}");
        let hint = e.ctx.hint.clone().unwrap_or_default();
        if let Some(path) = hint.rsplit("saved in ").next().filter(|_| hint.contains("saved in ")) {
            let _ = std::fs::remove_file(path.trim());
        }
        argv.push("--yes");
        let fake =
            editor_fake(PR, refused_ref(), Canned::json(200, r#"{"login":"me"}"#), (draft, draft));
        crate::runtime::testing::configure("editor", NIT_EDITOR);
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(sent(&fake)["commit_id"], "0ld");
    }

    /// Bug this prevents: without a login, with a draft in view and no body given, `--in-editor`
    /// opened the editor and refused only once the comments were written.
    #[test]
    fn with_no_login_a_draft_and_no_body_an_editor_review_is_refused_first() {
        let theirs = r#"[{"id":7,"state":"PENDING","body":"theirs","user":{"login":"someone"}}]"#;
        for argv in [
            &["pr", "review", "42", "-R", "o/r", "--in-editor", "--pending"][..],
            &["pr", "review", "42", "-R", "o/r", "--in-editor"][..],
        ] {
            let fake = fake_as(theirs, no_read_user());
            crate::runtime::testing::configure("editor", "false");
            let e = testing::run_argv(argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            assert!(e.to_string().contains("read:user"), "{e}");
            assert!(testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls/42.diff").is_empty());
            // Bug this prevents: `-e` offered, though it cannot be given with --in-editor.
            assert!(!e.to_string().contains("-e/--editor"), "{e}");
            // Bug this prevents: the drafts listed twice before the editor would have opened.
            let lists = testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls/42/reviews");
            assert_eq!(lists.len(), 1, "{argv:?}");
        }
    }

    /// Bug this prevents: without a login, the refusal over a changed draft said "your pending
    /// review", which it may not be.
    #[test]
    fn with_no_login_a_changed_draft_is_a_pending_review_in_view() {
        let one = r#"[{"id":7,"state":"PENDING","body":"a","user":{"login":"someone"}}]"#;
        let changed =
            r#"[{"id":7,"state":"PENDING","body":"a, edited","user":{"login":"someone"}}]"#;
        let fake = fake_listing(one, changed, no_read_user(), "abc");
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--yes",
            "-b",
            "x",
            "--line",
            "README.md:1=x",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("a pending review in view on #42 changed"), "{e}");
    }

    /// Bug this prevents: a review refused after `--in-editor` (a draft started meanwhile) said
    /// to rerun it with --pending, which would open an empty editor; it says `--in-editor
    /// --pending`, and names the file the comments were saved in.
    #[test]
    fn a_refused_editor_review_says_rerun_in_editor_pending_with_the_saved_file() {
        let fake = editor_fake(
            PR,
            pull_ref("abc"),
            Canned::json(200, r#"{"login":"me"}"#),
            ("[]", MY_DRAFT),
        );
        crate::runtime::testing::configure("editor", NIT_EDITOR);
        let argv = ["pr", "review", "42", "-R", "o/r", "--in-editor", "-c", "-b", "x"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("--in-editor --pending"), "{hint}");
        let path = hint.rsplit("saved in ").next().expect("a path").trim();
        let kept = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{hint}: {e}"));
        let _ = std::fs::remove_file(path);
        assert!(kept.contains("# nit"), "{kept}");
    }

    /// Bug this prevents: without a login and with drafts in view, `--pending --commit SHA` moved
    /// the caller's own draft (if one in view is theirs) without a word. Confirmed, saying so.
    #[test]
    fn with_no_login_a_named_commit_may_move_a_draft_in_view_and_is_confirmed() {
        let theirs = r#"[{"id":7,"state":"PENDING","body":"theirs","commit_id":"0ld","user":{"login":"someone"}}]"#;
        let fake = fake_as(theirs, no_read_user());
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "-b",
            "x",
            "--commit",
            "abc1234",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let said = e.to_string();
        assert!(said.contains("--yes") && said.contains("move"), "{said}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: without a login, an `--in-editor --pending` review sent the head it
    /// was written on, which moves the caller's own draft there if one in view is theirs,
    /// without a word, where `--commit` asked. It asks too, unless every draft in view is on it.
    #[test]
    fn with_no_login_an_editor_pending_review_asks_before_moving_a_draft() {
        let on = |commit: &str| {
            format!(
                r#"[{{"id":7,"state":"PENDING","body":"theirs","commit_id":"{commit}","user":{{"login":"someone"}}}}]"#
            )
        };
        let argv = ["pr", "review", "42", "-R", "o/r", "--in-editor", "--pending", "-b", "x"];
        crate::runtime::testing::configure("editor", NIT_EDITOR);
        let old = on("0ld");
        let fake = editor_fake(PR, pull_ref("abc"), no_read_user(), (&old, &old));
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("move") && e.to_string().contains("--yes"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
        // The comments written were kept in a file the hint names: not left behind by a test.
        let hint = e.ctx.hint.clone().unwrap_or_default();
        if let Some(path) = hint.rsplit("saved in ").next().filter(|_| hint.contains("saved in ")) {
            let _ = std::fs::remove_file(path.trim());
        }
        // All on the head already: nothing would move. (The editor is set again: a run clears
        // the settings, and without one this would pick up whatever editor the environment names.)
        let there = on("abc");
        let fake = editor_fake(PR, pull_ref("abc"), no_read_user(), (&there, &there));
        crate::runtime::testing::configure("editor", NIT_EDITOR);
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(sent(&fake)["commit_id"], "abc");
    }

    /// Bug this prevents: without a login, `--commit SHA` asked whether to move a draft in view
    /// even when every one was on SHA already, where nothing would move.
    #[test]
    fn with_no_login_a_named_commit_every_draft_is_on_is_not_asked() {
        let theirs = r#"[{"id":7,"state":"PENDING","body":"theirs","commit_id":"abc1234000000000000000000000000000000000","user":{"login":"someone"}}]"#;
        let fake = fake_as(theirs, no_read_user());
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "-b",
            "x",
            "--commit",
            "abc1234",
            "--no-input",
        ];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(sent(&fake)["commit_id"], "abc1234000000000000000000000000000000000");
    }

    /// Bug this prevents: a closed (or merged) pull request's `head.sha` taken as a stand-in for
    /// a refused pull ref, though the ref stays where the pull request was closed while the
    /// branch moves on: only an open one's is, and a closed one's review is sent with no commit.
    #[test]
    fn with_a_refused_pull_ref_a_closed_pull_requests_head_is_no_stand_in() {
        let closed = r#"{"number":42,"title":"t","state":"closed","merged":false,"html_url":"https://forge.test/o/r/pulls/42","head":{"ref":"feature","label":"feature","sha":"abc","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"}}},"base":{"ref":"main","label":"main","sha":"def","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"}}}}"#;
        let fake = editor_fake(
            closed,
            refused_ref(),
            Canned::json(200, r#"{"login":"me"}"#),
            ("[]", "[]"),
        );
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-c", "-b", "x"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert!(
            sent(&fake).get("commit_id").is_none_or(serde_json::Value::is_null),
            "{}",
            sent(&fake)
        );
    }

    /// Bug this prevents: with the pull ref refused, a review pinned all the same (to a draft's
    /// own commit, here) was asked about as if Gitea would file it against the moved head; it
    /// is filed against what it is pinned to. Asked only when nothing is.
    #[test]
    fn a_pinned_review_is_not_asked_about_a_moved_head() {
        let pr = |sha: &str| {
            format!(
                r#"{{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42","head":{{"ref":"feature","label":"feature","sha":"{sha}","repo":{{"full_name":"o/r","name":"r","owner":{{"login":"o"}}}}}},"base":{{"ref":"main","label":"main","sha":"def"}}}}"#
            )
        };
        let draft =
            r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"0ld","user":{"login":"me"}}]"#;
        let fake = editor_fake_moving(
            (&pr("abc"), &pr("m0ved")),
            refused_ref(),
            Canned::json(200, r#"{"login":"me"}"#),
            (draft, draft),
        );
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "--pending", "-b", "x"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(sent(&fake)["commit_id"], "0ld");
    }

    /// Bug this prevents: without a login, whether Gitea would move a draft in view to the head
    /// was judged by the head read at the start, before any editor or prompt; it is read again
    /// right before the question.
    #[test]
    fn with_no_login_the_head_is_read_again_before_the_draft_move_question() {
        let draft = r#"[{"id":7,"state":"PENDING","body":"theirs","commit_id":"abc","user":{"login":"someone"}}]"#;
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, PR),
        );
        let f = testing::on_fn(f, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head", move |_| {
            let first = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            pull_ref(if first { "abc" } else { "n3w" })
        });
        let f = testing::on(f, "GET", "/api/v1/user", no_read_user());
        let f =
            testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/reviews", testing::one_page(draft));
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/files", testing::one_page(FILES));
        let f = Arc::new(testing::on(
            f,
            "POST",
            "/api/v1/repos/o/r/pulls/42/reviews",
            Canned::json(200, REVIEW),
        ));
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "-b",
            "x",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, f.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("current head"), "{e}");
        assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: with a fork's pull ref refused, `--commit SHA --line …` went without a
    /// word, though its comments land on the head's lines, not SHA's: asked about anyway.
    #[test]
    fn with_a_refused_fork_ref_comments_on_a_named_commit_are_asked_about() {
        let fake =
            editor_fake(PR, refused_ref(), Canned::json(200, r#"{"login":"me"}"#), ("[]", "[]"));
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "-c",
            "-b",
            "x",
            "--commit",
            "abc1234",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("--yes"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: a review pinned with `--commit` said its head move was not checked,
    /// though a pinned review has nothing to check: it is filed against that commit.
    #[test]
    fn a_review_pinned_with_commit_says_nothing_of_an_unchecked_head() {
        let said = testing::asides(|| {
            let fake = editor_fake(
                PR,
                refused_ref(),
                Canned::json(200, r#"{"login":"me"}"#),
                ("[]", "[]"),
            );
            let argv = ["pr", "review", "42", "-R", "o/r", "-c", "-b", "x", "--commit", "abc1234"];
            testing::run_argv(&argv, fake, testing::checkout).unwrap();
        });
        assert!(said.iter().all(|s| !s.contains("not checked")), "{said:?}");
    }

    /// Bug this prevents: without a login, the commands a refusal suggested (`submit`, the
    /// `--in-editor` rerun) left out the body, which is required then: they carry `-b BODY`.
    #[test]
    fn with_no_login_the_suggested_commands_carry_a_body() {
        let theirs = r#"[{"id":7,"state":"PENDING","user":{"login":"someone"}}]"#;
        let fake = fake_as(theirs, no_read_user());
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        let submit = hint.split('`').find(|c| c.contains("review submit")).expect("a submit");
        assert!(submit.contains("-b BODY"), "{hint}");

        let a = args(&["gea", "--in-editor", "-c"]);
        let e = refuse_over(
            &found(),
            &host(),
            &ReviewStateType::Comment,
            (&mine_draft(), false),
            &a,
            1,
        )
        .unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        let rerun = hint.split('`').find(|c| c.contains("--in-editor")).expect("a rerun");
        assert!(rerun.contains("-b BODY"), "{hint}");
    }

    /// Bug this prevents: without a login, with the ref refused on a pull request from the
    /// repository itself, two questions in a row (a draft in view may move; the head moved): one
    /// run asks one question, saying both.
    #[test]
    fn one_question_is_asked_a_run() {
        let theirs = r#"[{"id":7,"state":"PENDING","body":"theirs","commit_id":"0ld","user":{"login":"someone"}}]"#;
        let fake = same_repo_with(("abc", "m0ved"), refused_ref(), no_read_user(), theirs);
        let argv = ["pr", "review", "42", "-R", "o/r", "--pending", "-b", "x", "--no-input"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        let said = e.to_string();
        assert!(said.contains("may be yours") && said.contains("m0ved"), "{said}");
    }

    /// Bug this prevents: with the ref refused, a draft's commit was compared with `head.sha` as
    /// read at the start, so a push while the review was written went unseen; it is read again.
    #[test]
    fn with_a_refused_ref_a_draft_is_compared_with_the_head_read_again() {
        let mine = r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"abc","comments_count":1,"user":{"login":"me"}}]"#;
        let fake = same_repo_with(
            ("abc", "m0ved"),
            refused_ref(),
            Canned::json(200, r#"{"login":"me"}"#),
            mine,
        );
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("m0ved"), "{e}");
    }

    /// Bug this prevents: with a fork's ref refused, the "head not checked" note said for a
    /// review pinned to my draft's commit, which has nothing to check.
    #[test]
    fn a_review_pinned_by_a_drafts_commit_says_nothing_of_an_unchecked_head() {
        let mine =
            r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"0ld","user":{"login":"me"}}]"#;
        let said = testing::asides(|| {
            let fake = editor_fake(
                PR,
                refused_ref(),
                Canned::json(200, r#"{"login":"me"}"#),
                (mine, mine),
            );
            let argv = ["pr", "review", "42", "-R", "o/r", "--pending", "-b", "x"];
            testing::run_argv(&argv, fake, testing::checkout).unwrap();
        });
        assert!(said.iter().all(|s| !s.contains("not checked")), "{said:?}");
    }

    /// Bug this prevents: a body piped on stdin (`-F -`) left out of the commands suggested, as
    /// if none were needed; it cannot be read again, so `-b BODY` stands in.
    #[test]
    fn a_body_from_stdin_is_a_placeholder_in_the_suggested_commands() {
        for words in [&["gea", "--in-editor", "-c", "-F", "-"][..], &["gea", "-c", "-F", "-"][..]] {
            let a = args(words);
            let e = refuse_over(
                &found(),
                &host(),
                &ReviewStateType::Comment,
                (&mine_draft(), true),
                &a,
                1,
            )
            .unwrap_err();
            let hint = e.ctx.hint.clone().unwrap_or_default();
            let cmd =
                hint.split('`').find(|c| c.contains("--in-editor") || c.contains("review submit"));
            assert!(cmd.is_some_and(|c| c.contains("-b BODY")), "{words:?}: {hint}");
        }
    }

    /// Bug this prevents: with the pull ref missing (not refused), a pull request from the
    /// repository itself had no move checked: a missing ref is treated like a refused one.
    #[test]
    fn with_a_missing_pull_ref_a_moved_same_repository_head_is_asked_about() {
        let missing = Canned::json(
            404,
            r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
        );
        let fake =
            same_repo_with(("abc", "m0ved"), missing, Canned::json(200, r#"{"login":"me"}"#), "[]");
        let e = testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert!(e.to_string().contains("m0ved") && e.to_string().contains("--yes"), "{e}");
    }

    /// Bug this prevents: with the pull ref readable, a draft's commit was compared with the ref
    /// as read at the start, so a push while the body was written or a question was open went
    /// unseen; the ref is read again after them.
    #[test]
    fn a_draft_is_compared_with_the_pull_ref_read_again() {
        let mine = r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"abc","comments_count":1,"user":{"login":"me"}}]"#;
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, PR),
        );
        let f = testing::on_fn(f, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head", move |_| {
            let first = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            pull_ref(if first { "abc" } else { "n3w" })
        });
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f =
            testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/reviews", testing::one_page(mine));
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/files", testing::one_page(FILES));
        let f = Arc::new(testing::on(
            f,
            "POST",
            "/api/v1/repos/o/r/pulls/42/reviews",
            Canned::json(200, REVIEW),
        ));
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, f.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("n3w"), "{e}");
        assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: with nothing pinned (an empty commit) and the ref unreadable, a
    /// question about comments "compared with" an empty commit was asked.
    #[test]
    fn no_question_is_asked_about_an_empty_pin() {
        assert_eq!(on_head_question((None, ""), ("", RefState::Unchecked), &found()), None);
    }

    /// Bug this prevents: with the pull ref missing, the note said the diff was Gitea's "of that
    /// ref", a ref that is not there.
    #[test]
    fn with_a_missing_ref_the_note_names_no_ref_for_the_diff() {
        let mut at = found();
        at.pr.head = Some(gitea_model::PrBranchInfo { sha: "a".repeat(40), ..Default::default() });
        let editor = Interact::for_test(NIT_EDITOR);
        let mut result = None;
        let said = testing::asides(|| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            result = Some(rt.block_on(comments_on_diff(
                &diff_api_moving("", ""),
                &at,
                &editor,
                &Unchecked::default(),
                |_| None,
            )));
        });
        result.expect("ran").expect("not refused");
        let note = said.iter().find(|s| s.contains("diff")).unwrap_or_else(|| panic!("{said:?}"));
        assert!(!note.contains("of that ref"), "{note}");
    }

    /// Bug this prevents: a pull request from the repository itself, reached under another name
    /// (a renamed or redirected repository, as typed with -R), taken for a fork because its head
    /// repository's name differed from the one typed: the head and base repositories are compared.
    #[tokio::test]
    async fn a_renamed_repository_is_not_taken_for_a_fork() {
        let mut at = found();
        let repo = gitea_model::Repository {
            full_name: "o/renamed".to_owned(),
            id: gitea_core::types::ids::RepoId::new(5),
            ..Default::default()
        };
        at.pr.head = Some(gitea_model::PrBranchInfo {
            sha: "a".repeat(40),
            r#ref: "feature".to_owned(),
            label: "feature".to_owned(),
            repo_id: 5,
            repo: Some(repo.clone()),
        });
        at.pr.base =
            Some(gitea_model::PrBranchInfo { repo_id: 5, repo: Some(repo), ..Default::default() });
        let e = comments_on_diff(
            &refused_fork_api(&"b".repeat(40)),
            &at,
            &Interact::for_test("false"),
            &Unchecked::default(),
            |_| None,
        )
        .await
        .unwrap_err();
        assert!(e.to_string().contains("moved"), "{e}");
    }

    /// The routes of #42 (read as `PR`) whose pull ref answers `refs(n)` on its n-th read
    /// (from 0), whose reviews are `reviews`, read by `me`.
    fn ref_moving_fake(
        refs: impl Fn(usize) -> Canned + Send + Sync + 'static,
        me: Canned,
        reviews: &str,
    ) -> Arc<gitea_core::http::FakeTransport> {
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, PR),
        );
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42.diff", Canned::text(200, DIFF));
        let f = testing::on_fn(f, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head", move |_| {
            refs(reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
        });
        let f = testing::on(f, "GET", "/api/v1/user", me);
        let f =
            testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/reviews", testing::one_page(reviews));
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/7/comments",
            Canned::json(200, "[]"),
        );
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/pulls/42/files", testing::one_page(FILES));
        Arc::new(testing::on(
            f,
            "POST",
            "/api/v1/repos/o/r/pulls/42/reviews",
            Canned::json(200, REVIEW),
        ))
    }

    /// Bug this prevents: a review with inline comments and no draft or `--commit`, pinned to
    /// the head read at the start (or the head an editor review was written on), went without a
    /// word when the head moved before sending, though Gitea places the comments on the new
    /// head's lines. Asked; for `--in-editor`, a push after the diff editor counts too.
    #[test]
    fn comments_pinned_to_a_head_that_moved_are_asked_about() {
        let me = || Canned::json(200, r#"{"login":"me"}"#);
        let after = |n: usize| move |i: usize| pull_ref(if i < n { "abc" } else { "n3w" });
        let fake = ref_moving_fake(after(1), me(), "[]");
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "-c",
            "-b",
            "x",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("n3w") && e.to_string().contains("--yes"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());

        // The diff editor read the ref twice (before and after the download); then it moved.
        let fake = ref_moving_fake(after(2), me(), "[]");
        crate::runtime::testing::configure("editor", NIT_EDITOR);
        let argv = ["pr", "review", "42", "-R", "o/r", "--in-editor", "-c", "-b", "x"];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("n3w"), "{e}");
        let hint = e.ctx.hint.clone().unwrap_or_default();
        if let Some(path) = hint.rsplit("saved in ").next().filter(|_| hint.contains("saved in ")) {
            let _ = std::fs::remove_file(path.trim());
        }
    }

    /// Bug this prevents: the head read for the question, then not again once it was
    /// answered, so a push while "Send it anyway?" was open had the review filed with its
    /// comments on lines nobody was asked about. Read again after the answer: moved, or
    /// unreadable, nothing is sent.
    #[test]
    fn a_head_that_moves_while_the_question_is_open_is_refused() {
        let me = || Canned::json(200, r#"{"login":"me"}"#);
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "-c",
            "-b",
            "x",
            "--line",
            "README.md:1=x",
            "--yes",
        ];
        // Read at the start (abc), for the question (n3w), and after it is answered.
        let later = |third: fn() -> Canned| {
            move |i: usize| match i {
                0 => pull_ref("abc"),
                1 => pull_ref("n3w"),
                _ => third(),
            }
        };
        let boom = || Canned::json(500, r#"{"message":"boom"}"#);
        for (third, said) in [
            (later(|| pull_ref("n4w")), "#42's head moved to n4w while this review was being sent"),
            // Why it could not be read is said aside; the refusal says only what is unknown.
            (later(boom), "whether #42's head moved while this review was being sent is not known"),
        ] {
            let fake = ref_moving_fake(third, me(), "[]");
            let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
            // A race, not a misuse: the state it found. Under --yes no question was shown.
            let ErrorKind::StateConflict { server_message, .. } = e.kind() else { panic!("{e:?}") };
            assert!(server_message.contains(said), "{server_message}");
            assert!(!server_message.contains("could not be read again"), "{server_message}");
            assert!(server_message.contains("; nothing was sent"), "{server_message}");
            assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
        }
        // Where it was when asked about: sent.
        let fake = ref_moving_fake(later(|| pull_ref("n3w")), me(), "[]");
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").len(), 1);
    }

    /// The head is read again only when something is compared with it.
    #[test]
    fn the_head_is_read_again_only_when_needed() {
        let me = || Canned::json(200, r#"{"login":"me"}"#);
        let fake = ref_moving_fake(|_| pull_ref("abc"), me(), "[]");
        testing::run_argv(
            &["pr", "review", "42", "-R", "o/r", "-a"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap();
        assert_eq!(
            testing::calls(&fake, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head").len(),
            1
        );
    }

    /// Bug this prevents: a failure to read the head again (a server error) taken as "nothing
    /// moved", the head as first read standing in, silently. Whether it moved is unknown: said,
    /// and asked about (`--yes` off a terminal).
    #[test]
    fn a_head_that_cannot_be_read_again_is_asked_about() {
        let me = || Canned::json(200, r#"{"login":"me"}"#);
        let mine = r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"abc","comments_count":1,"user":{"login":"me"}}]"#;
        let boom = |i: usize| match i {
            0 => pull_ref("abc"),
            _ => Canned::json(500, r#"{"message":"boom"}"#),
        };
        let mut argv = vec![
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let fake = ref_moving_fake(boom, me(), mine);
        let mut result = None;
        let said = testing::asides(|| {
            result = Some(testing::run_argv(&argv, fake.clone(), testing::checkout))
        });
        let e = result.expect("ran").unwrap_err();
        assert!(e.to_string().contains("is not known") && e.to_string().contains("--yes"), "{e}");
        // Why it could not be read is said aside, once; the question does not say it again.
        assert!(!e.to_string().contains("could not be read again"), "{e}");
        assert!(said.iter().any(|s| s.contains("could not be read again")), "{said:?}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
        argv.push("--yes");
        let fake = ref_moving_fake(boom, me(), mine);
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(sent(&fake)["commit_id"], "abc");
    }

    /// Bug this prevents: without a login, a review sending no commit asked about its comments as
    /// if it were pinned to the head read at the start, a pin it does not have.
    #[test]
    fn with_no_login_no_question_is_asked_about_a_pin_not_sent() {
        let theirs = r#"[{"id":7,"state":"PENDING","body":"theirs","commit_id":"abc","user":{"login":"someone"}}]"#;
        let fake = ref_moving_fake(
            |i| pull_ref(if i < 1 { "abc" } else { "n3w" }),
            no_read_user(),
            theirs,
        );
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "-b",
            "x",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(!e.to_string().contains("pinned to"), "{e}");
    }

    /// Bug this prevents: without a login and without a readable ref, an open pull request from
    /// the repository itself asked whether Gitea would move a draft to its head even when the
    /// draft was there already: `head.sha` (which follows the ref) tells.
    #[test]
    fn with_no_login_a_following_head_tells_whether_a_draft_would_move() {
        let theirs = r#"[{"id":7,"state":"PENDING","body":"theirs","commit_id":"abc","user":{"login":"someone"}}]"#;
        let fake = same_repo_with(("abc", "abc"), refused_ref(), no_read_user(), theirs);
        let argv = ["pr", "review", "42", "-R", "o/r", "--pending", "-b", "x", "--no-input"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
    }

    /// Bug this prevents: without a login, the head was read once more for the question about
    /// moving a draft in view, after it had just been read again: it is read once.
    #[test]
    fn with_no_login_the_head_is_read_again_once() {
        let theirs = r#"[{"id":7,"state":"PENDING","body":"theirs","commit_id":"abc","user":{"login":"someone"}}]"#;
        let fake = ref_moving_fake(|_| pull_ref("abc"), no_read_user(), theirs);
        let argv =
            ["pr", "review", "42", "-R", "o/r", "--pending", "-b", "x", "--line", "README.md:1=x"];
        testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap();
        assert_eq!(
            testing::calls(&fake, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head").len(),
            2
        );
    }

    /// Bug this prevents: a draft with no commit of its own (pinned to the head the review sends)
    /// went unchecked, its pin taken as the draft's empty commit: the commit actually sent is
    /// what the comments are compared with.
    #[test]
    fn a_draft_without_a_commit_is_compared_by_the_commit_sent() {
        let mine =
            r#"[{"id":7,"state":"PENDING","body":"b","comments_count":1,"user":{"login":"me"}}]"#;
        let fake = ref_moving_fake(
            |i| pull_ref(if i < 1 { "abc" } else { "n3w" }),
            Canned::json(200, r#"{"login":"me"}"#),
            mine,
        );
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert!(e.to_string().contains("n3w"), "{e}");
    }

    /// Bug this prevents: a re-read of the head refused for authentication (401) turned into a
    /// question about an unknown head, hiding the real failure. Only a transient or not-found
    /// read becomes the question; this one is the error it is.
    #[test]
    fn an_auth_failure_reading_the_head_again_is_an_error() {
        let mine = r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"abc","comments_count":1,"user":{"login":"me"}}]"#;
        let denied = |i: usize| match i {
            0 => pull_ref("abc"),
            _ => Canned::json(401, r#"{"message":"token is required"}"#),
        };
        let fake = ref_moving_fake(denied, Canned::json(200, r#"{"login":"me"}"#), mine);
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_ne!(e.exit_code(), 2, "{e}");
        assert!(!e.to_string().contains("could not be read again"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/42/reviews").is_empty());
    }

    /// Bug this prevents: a re-read of the pull ref refused (403) taken as a ref "no longer
    /// there", and asked about as an unknown head; it is the error a refusal is.
    #[test]
    fn a_refused_second_read_of_the_pull_ref_is_an_error() {
        let mine = r#"[{"id":7,"state":"PENDING","body":"b","commit_id":"abc","comments_count":1,"user":{"login":"me"}}]"#;
        let refused = |i: usize| match i {
            0 => pull_ref("abc"),
            _ => refused_ref(),
        };
        let fake = ref_moving_fake(refused, Canned::json(200, r#"{"login":"me"}"#), mine);
        let argv = [
            "pr",
            "review",
            "42",
            "-R",
            "o/r",
            "--pending",
            "--line",
            "README.md:1=x",
            "--no-input",
        ];
        let e = testing::run_argv(&argv, fake.clone(), testing::checkout).unwrap_err();
        assert_ne!(e.exit_code(), 2, "{e}");
        assert!(!e.to_string().contains("could not be read again"), "{e}");
    }

    /// Bug this prevents: a second refused editor session replacing the first one's saved
    /// comments, since both were kept in one file per pull request. Each session's draft is a
    /// file of its own, named in the refusal.
    #[test]
    fn each_kept_draft_is_a_file_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let first = keep_draft_in(dir.path(), &found(), "# first\n", "diff").expect("kept");
        let second = keep_draft_in(dir.path(), &found(), "# second\n", "diff").expect("kept");
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "# first\n");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "# second\n");
        let name = first.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("pr-review-o-r-42") && name.ends_with(".diff"), "{name}");
    }

    /// Bug this prevents: a diff edited by mistake moving every comment below it. Nothing is
    /// sent, and the error names where the comments were kept.
    #[tokio::test]
    async fn an_edited_diff_is_refused_and_the_text_kept() {
        let editor = Interact::for_test(
            r#"f() { sed 's/^+new$/+newer/' "$1" > "$1.t" && mv "$1.t" "$1"; }; f"#,
        );
        let mut kept = None;
        let e = comments_on_diff(&diff_api(), &found(), &editor, &Unchecked::default(), |text| {
            kept = Some(text.to_owned());
            Some(PathBuf::from("/kept/here.diff"))
        })
        .await
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("/kept/here.diff"), "{e}");
        assert!(kept.is_some_and(|t| t.contains("+newer")));
    }

    /// Every failure after the editor returns names the saved session; a dry run's withheld
    /// write does not (nothing was lost), and nothing is saved for it.
    #[test]
    fn a_failure_after_the_editor_keeps_the_draft() {
        let e =
            keep_draft_on(usage("refused by the server"), ("your review comments", true), || {
                Some(PathBuf::from("/kept.diff"))
            });
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(hint.contains("/kept.diff"), "{hint}");
        // The verb is keep_draft_on's, by number.
        assert!(hint.contains("your review comments are saved in"), "{hint}");
        let e =
            keep_draft_on(usage("x"), ("your review body", false), || Some(PathBuf::from("/b.md")));
        assert!(e.ctx.hint.unwrap_or_default().contains("your review body is saved in"));

        let withheld = Error::new(ErrorKind::DryRunWithheld { what: "POST x".to_owned() });
        let mut saved = false;
        let e = keep_draft_on(withheld, ("your review comments", true), || {
            saved = true;
            None
        });
        assert!(gitea_core::dry_run::withheld(&e) && !saved);
    }
}
