//! `gea pr review submit|delete|dismiss|undismiss`: what happens to a review after it is written.
//!
//! * **submit** finishes a pending review (`gea pr review --pending`) with a verdict. Without
//!   `--review` it finds *my* pending review: `state == PENDING` and written by the authenticated
//!   user. Gitea allows one per user and pull request, but an older server or a race can leave
//!   two; then the ids are listed and nothing is guessed. Gitea files the verdict against the head
//!   as it is when submitted, so approving (or requesting changes on) a draft written on an older
//!   head is confirmed first, naming both commits (`--yes` skips the question). Gitea replaces
//!   the draft's body with the one sent, so with none given the draft's own is sent, and `-e`
//!   opens on it. A `--review` naming someone else's pending review (an admin sees them) is
//!   refused: Gitea would submit the caller's own draft instead.
//! * **delete** removes reviews, several at once (each checked first, confirmed once). The server
//!   refuses anything but a pending review or one of your own; its message is kept.
//! * **dismiss** marks someone's review as no longer counting, with a reason (required: the
//!   reviewer is told why). **undismiss** restores it.

use clap::Args as ClapArgs;
use futures::TryStreamExt;
use gitea_client::Api;
use gitea_core::config::HostKey;
use gitea_core::error::Resource;
use gitea_core::types::ids::ReviewId;
use gitea_core::{Error, ErrorKind, Result};
use gitea_model::{DismissPullReviewOptions, PullReview, ReviewStateType, SubmitPullReviewOptions};

use super::super::common;
use super::read::{get, missing_review};
use super::{Verdict, needs_body};
use crate::args::{PrSelector, YesArg};
use crate::cmd::support::interact::{self, Needed};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, BodyOpts, Emit, Ext, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Submit your pending review with a verdict.

Without --review, submits your own pending review on the pull request; start one with
`gea pr review --pending`. The draft's body is kept unless you give a new one; -e
opens on it. A comment or a change request needs a body unless the review
already has inline comments. Approving or requesting changes on a draft written on an older
head asks first (--yes skips the question): Gitea files the verdict against the head as it is now.

  gea pr review submit --approve
  gea pr review submit 42 --comment -b 'a few nits inline'
  gea pr review submit 42 --review 9 -r -F notes.md")]
// No title here: the editor buffer is the body whole, so `-e` says so.
#[command(mut_arg("editor", |a| a.help(support::WHOLE_BUFFER_HELP)))]
pub struct SubmitArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// The pending review to submit (default: yours)
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<ReviewId>)]
    pub review: Option<ReviewId>,

    #[command(flatten)]
    pub verdict: Verdict,

    #[command(flatten)]
    pub body: BodyOpts,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete reviews: your pending review, or reviews of your own. Every id is checked before
any is deleted.

  gea pr review delete --review 9
  gea pr review delete 42 --review 9 --review 10 --yes")]
pub struct DeleteArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// A review to delete, from `gea pr review list`. Repeatable
    #[arg(
        long,
        value_name = "ID",
        value_parser = crate::args::refusing::<ReviewId>,
        required = true,
        action = clap::ArgAction::Append
    )]
    pub review: Vec<ReviewId>,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Dismiss a review, so that it no longer counts towards the pull request's approvals.
The reason is required; the reviewer sees it.

  gea pr review dismiss --review 9 -b 'superseded by the rewrite'
  gea pr review dismiss 42 --review 9 -F reason.md")]
// No title here: the editor buffer is the reason whole, so `-e` says so.
#[command(mut_arg("editor", |a| a.help(support::WHOLE_BUFFER_HELP)))]
pub struct DismissArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// The review to dismiss, from `gea pr review list`
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<ReviewId>)]
    pub review: ReviewId,

    #[command(flatten)]
    pub reason: BodyOpts,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Restore a dismissed review, so that it counts again.

  gea pr review undismiss --review 9")]
pub struct UndismissArgs {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// The dismissed review, from `gea pr review list`
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<ReviewId>)]
    pub review: ReviewId,
}

pub async fn run_submit(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &SubmitArgs,
    event: ReviewStateType,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let login = whoami(&api).await?;
    let me = login.me();
    let review = match args.review {
        Some(id) => {
            let review = get(&api, &found, id).await?;
            if review.state != ReviewStateType::Pending {
                return Err(usage(format!(
                    "review {id} on #{} is {}, not pending; only a pending review is submitted",
                    found.pr.number,
                    review.state.as_str()
                )));
            }
            // Gitea submits the caller's own draft whatever the id names, so another's (which
            // only an admin sees) would publish mine instead.
            match me {
                Some(me) => refuse_anothers(&review, me, &found)?,
                // Without a login, the one draft in view, named, is taken; with several in view,
                // whose is whose cannot be told.
                None => {
                    let one = my_pending(&api, &found, rt.host(), &login).await?;
                    if one.id != review.id {
                        return Err(usage(format!(
                            "review {id} is not the one pending review in view on #{}",
                            found.pr.number
                        )));
                    }
                }
            }
            review
        }
        None => my_pending(&api, &found, rt.host(), &login).await?,
    };
    // Without my login the draft may be someone else's (an admin sees them all): nothing of it
    // is reused, neither its body nor its commit.
    let mine = me.is_some();
    let (body, typed) = submitted_body(rt, args, &event, &review, mine)?;
    let kept_text = body.clone();
    let finish = async {
        if matches!(event, ReviewStateType::Approved | ReviewStateType::RequestChanges) {
            // Read once the body is written: a push while an editor or a prompt was open moves
            // what Gitea would approve. The base repository's ref, which Gitea files the verdict
            // against (the pull request read again, when the ref cannot be).
            let unchecked = super::create::Unchecked::default();
            let head = super::create::base_head_now(&api, &found, &unchecked).await?;
            let head = head.as_deref().unwrap_or_default();
            if mine {
                let may_ask = support::can_prompt(rt);
                confirm_older_draft(&review, head, (&event, &found, rt.host()), args.yes, may_ask)?;
            } else {
                confirm_unknown_draft(&review, head, &found, args.yes)?;
            }
        }
        // Read again once every question is answered (an editor, `-F -`, a prompt, a
        // confirmation): a draft changed meanwhile, in the browser, would be submitted with
        // what was read before.
        let now = match args.review {
            // Gone (deleted or submitted meanwhile) is a change like any other.
            Some(id) => match get(&api, &found, id).await {
                Ok(now) => Some(now),
                Err(e) if e.is_not_found() || e.answered_not_found() => None,
                Err(e) => return Err(e),
            },
            None => my_drafts(&api, &found, &login).await?.into_iter().find(|r| r.id == review.id),
        };
        let shape = |r: &PullReview| {
            (r.id, r.body.clone(), r.comments_count, r.commit_id.clone(), r.state.clone())
        };
        if now.as_ref().map(shape) != Some(shape(&review)) {
            return Err(usage(format!(
                "pending review {} on #{} changed (or went) while this was being written; nothing \
                 was sent, so run it again",
                review.id, found.pr.number
            )));
        }
        let options = SubmitPullReviewOptions { body: Some(body), event: Some(event.clone()) };
        api.repo()
            .submit_pull_review(
                &found.slug.owner,
                &found.slug.name,
                found.index(),
                review.id.get(),
                &options,
            )
            .await
            .map_err(|e| missing_review(e, &found, review.id))
    };
    // Whatever refuses it from here on, a body typed in an editor or a prompt is kept.
    let submitted = finish.await.map_err(|e| match typed {
        true => super::create::keep_draft_on(e, ("your review body", false), || {
            super::create::save_draft(rt, &found, &kept_text, "md")
        }),
        false => e,
    })?;
    if emit.machine() {
        return emit.json(&submitted);
    }
    support::note(
        rt.term(),
        &format!("Submitted review {} on #{} as {}", review.id, found.pr.number, event.as_str()),
    );
    Ok(())
}

/// Refuse a named pending review that is not mine (`me`): Gitea submits the caller's own draft
/// whatever the id names, so another's (which only an admin sees) would publish mine instead.
fn refuse_anothers(review: &PullReview, me: &str, found: &common::Found) -> Result<()> {
    if is_by(review, me) {
        return Ok(());
    }
    let whose = review
        .user
        .as_ref()
        .map_or("someone else".into(), |u| crate::output::table::defang_line(&u.login));
    Err(usage(crate::output::table::defang_line(&format!(
        "review {} on #{} is {whose}'s pending review, not yours ({me}); Gitea submits only your \
         own, so nothing was sent",
        review.id, found.pr.number
    ))))
}

/// The body to submit `review` with: given, or the draft's own when it is `mine`; and whether
/// it was typed here (in an editor or at a prompt), to be kept if the submit then fails.
///
/// Gitea sets the review's body to the one sent, always. With no body given, a draft that is
/// mine keeps its own (`-e` opens on it), and one with a body has its words already. An empty
/// one never replaces it: `-b ''` is refused and an emptied editor cancels. A draft that may
/// not be mine (no login) lends nothing, so a body must be given.
fn submitted_body(
    rt: &Runtime,
    args: &SubmitArgs,
    event: &ReviewStateType,
    review: &PullReview,
    mine: bool,
) -> Result<(String, bool)> {
    let kept = if mine { review.body.as_str() } else { "" };
    let guard = !mine || !kept.trim().is_empty();
    let wants_words =
        !mine || (needs_body(event) && review.comments_count == 0 && kept.trim().is_empty());
    let flagged = super::flagged(&args.body);
    let read = args.body.read(rt, kept, Ext::Markdown)?;
    let (body, typed) = match read {
        Some(text) if text.trim().is_empty() && guard && flagged => {
            // Leaving -b out keeps the draft's body only when the draft is known to be mine.
            let keep = if mine { ", or leave -b/-F out to keep the draft's" } else { "" };
            return Err(usage(format!(
                "the review body is empty, and it would replace pending review {}'s; give one \
                 with words{keep}",
                review.id
            )));
        }
        Some(text) if text.trim().is_empty() && flagged && wants_words => {
            return Err(usage(
                "the review body is empty; give it with -b/--body, -F/--body-file or -e/--editor",
            ));
        }
        // An emptied editor is "never mind", as an emptied prompt is.
        Some(text) if text.trim().is_empty() && (guard || wants_words) => {
            return Err(Error::new(ErrorKind::Cancelled));
        }
        Some(text) => (text, super::typed(&args.body)),
        None if !wants_words => (kept.to_owned(), false),
        None if support::can_prompt(rt) => {
            (interact::ask(Needed::Flag("--body"), "Review body", None)?, true)
        }
        None if !mine => {
            return Err(usage(format!(
                "who you are could not be read (GET /user needs a token with read:user), so \
                 pending review {} may not be yours and its body is not kept; pass -b/--body, \
                 -F/--body-file, or -e/--editor, or use a token with read:user",
                review.id
            )));
        }
        None => {
            return Err(usage(format!(
                "Gitea requires a body for a {} review with no inline comments; pass -b/--body, \
                 -F/--body-file, or -e/--editor",
                event.as_str()
            )));
        }
    };
    if (wants_words || guard) && body.trim().is_empty() {
        return Err(Error::new(ErrorKind::Cancelled));
    }
    Ok((body, typed))
}

/// Confirm a verdict on a draft that may not be mine (no login): which commit it was written on
/// cannot be relied on, and Gitea files the verdict against `head`.
fn confirm_unknown_draft(
    review: &PullReview,
    head: &str,
    found: &common::Found,
    yes: YesArg,
) -> Result<()> {
    let short: String = head.chars().take(7).collect();
    // With no head to name (no pull ref, none reported), the question names none.
    let (on, against) = if short.is_empty() {
        (String::new(), "the head as it is then".to_owned())
    } else {
        (format!(" ({short})"), short.clone())
    };
    let question = format!(
        "Who you are could not be read (GET /user needs read:user), so whether pending review {} \
         was written on #{}'s head{on} cannot be checked; Gitea files the verdict against \
         {against}. Submit it anyway?",
        review.id, found.pr.number
    );
    interact::confirm(yes, support::Action::Question(&crate::output::table::defang_line(&question)))
}

/// Confirm a verdict on a draft written on another commit than the head.
///
/// Submitting cannot name a commit: Gitea 28.4's `SubmitPullReview` pins the review to the head
/// as it is then, so the verdict would be on code the draft never saw, and never marked stale.
/// Unable to ask (`may_ask`), the refusal names that risk and how to see what changed first,
/// rather than only offering `--yes`, which gives the verdict on the new code unseen.
fn confirm_older_draft(
    review: &PullReview,
    head: &str,
    (event, found, host): (&ReviewStateType, &common::Found, &HostKey),
    yes: YesArg,
    may_ask: bool,
) -> Result<()> {
    let was = review.commit_id.as_str();
    if was.is_empty() || head.is_empty() || was == head {
        return Ok(());
    }
    let short = |sha: &str| sha.chars().take(7).collect::<String>();
    let (was_s, now_s) = (short(was), short(head));
    let verdict = match event {
        ReviewStateType::Approved => "approve",
        _ => "request changes on",
    };
    let n = found.pr.number;
    let risk = format!(
        "pending review {} was written on {was_s}, but #{n}'s head is now {now_s}, and Gitea \
         would {verdict} {now_s}, code the draft never saw",
        review.id
    );
    if !yes.given() && !crate::session::previews_writes() && !may_ask {
        let compare = found.command(host, &format!("commit compare {was_s}...{now_s}"));
        let pending = found.command(host, &format!("pr review {n} --pending"));
        return Err(usage(crate::output::table::defang_line(&format!("{risk}; nothing was sent")))
            .with_hint(format!(
                "see what changed with `{compare}`, and add any comments on it with `{pending}` \
             before submitting; --yes would {verdict} {now_s} as it is"
            )));
    }
    let question = format!("{risk}. Submit it anyway?");
    let question = question[..1].to_uppercase() + &question[1..];
    interact::confirm(yes, support::Action::Question(&crate::output::table::defang_line(&question)))
}

/// The authenticated user's pending review on this pull request (state `PENDING`, written by
/// me; without a login, the one pending review in view). None is a not-found naming how to
/// start one; several are listed, never guessed. Without a login several cannot be told apart
/// at all, so then a token with read:user is asked for, not `--review`.
pub(crate) async fn my_pending(
    api: &Api,
    found: &common::Found,
    host: &HostKey,
    login: &Login,
) -> Result<PullReview> {
    let mut mine = my_drafts(api, found, login).await?;
    let n = found.pr.number;
    let start = found.command(host, &format!("pr review {n} --pending"));
    match (mine.len(), login.me()) {
        // The id is one word, as a headline shows it plainly; the hint says whose and where.
        (0, me) => {
            let hint = match me {
                Some(me) => format!(
                    "{me} has no pending review on #{n}; start one with `{start}`, or name a \
                     review with --review"
                ),
                None => format!("you have no pending review on #{n}; start one with `{start}`"),
            };
            Err(support::not_found(Resource::Review, "pending", &found.slug).with_hint(hint))
        }
        (1, _) => Ok(mine.remove(0)),
        (k, me) => {
            let ids: Vec<String> = mine.iter().map(|r| r.id.to_string()).collect();
            let ids = ids.join(", ");
            Err(usage(match me {
                Some(me) => format!(
                    "{me} has {k} pending reviews on #{n} ({ids}); choose one with --review"
                ),
                None => format!(
                    "you have {k} pending reviews in view on #{n} ({ids}), and without reading \
                     who you are they cannot be told apart, nor which is yours; use a token with \
                     read:user (GET /user needs it)"
                ),
            }))
        }
    }
}

/// Who I am, read once a run: my login, or, when the token may not read it, why not.
///
/// `GET /user` needs the `read:user` scope, which reviewing does not, so a 403 (no scope) is not
/// a failure: the caller goes on without a login. Any other failure is.
pub(crate) struct Login {
    me: Option<String>,
    /// Why there is no login, for the note said the first time a pending review is in view.
    why: String,
    noted: std::cell::Cell<bool>,
}

impl Login {
    /// My login, `None` when it could not be read.
    pub fn me(&self) -> Option<&str> {
        self.me.as_deref()
    }

    /// Say, once a run, that without a login the pending reviews in view on #`n` may be anyone's.
    /// Only when there is one to say it of.
    fn note_unknown(&self, n: impl std::fmt::Display, in_view: &[PullReview]) {
        if self.me.is_none() && !in_view.is_empty() && !self.noted.replace(true) {
            support::aside(&format!(
                "could not read who you are ({}); a pending review in view on #{n} may be yours \
                 or, for an admin, anyone's, so none is reused",
                self.why
            ));
        }
    }
}

/// [`Login`]: `GET /user`, read once.
pub(crate) async fn whoami(api: &Api) -> Result<Login> {
    let noted = std::cell::Cell::new(false);
    match crate::args::user::me(api).await {
        Ok(me) => Ok(Login { me: Some(me), why: String::new(), noted }),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::Forbidden { .. } | ErrorKind::InsufficientScope { .. }
            ) =>
        {
            Ok(Login { me: None, why: e.to_string(), noted })
        }
        Err(e) => Err(e),
    }
}

/// The pending reviews on this pull request that may be mine: the drafts Gitea's
/// `GetCurrentReview` finds, which any review I write next is folded into. Those written by
/// me; without a login, every one in view (Gitea 28.4's `ToPullReviewList` shows a pending
/// review only to its author and to admins, so they may be anyone's).
pub(crate) async fn my_drafts(
    api: &Api,
    found: &common::Found,
    login: &Login,
) -> Result<Vec<PullReview>> {
    let query = gitea_client::query::RepoListPullReviewsQuery::default();
    let (owner, name) = (&found.slug.owner, &found.slug.name);
    let reviews: Vec<PullReview> =
        api.repo().list_pull_reviews(owner, name, found.index(), &query).try_collect().await?;
    let me = login.me();
    let drafts: Vec<PullReview> = reviews
        .into_iter()
        .filter(|r| r.state == ReviewStateType::Pending && me.is_none_or(|me| is_by(r, me)))
        .collect();
    login.note_unknown(found.pr.number, &drafts);
    Ok(drafts)
}

/// Whether `review` was written by `login` (Gitea compares logins without case).
pub(crate) fn is_by(review: &PullReview, login: &str) -> bool {
    review.user.as_ref().is_some_and(|u| u.login.eq_ignore_ascii_case(login))
}

pub async fn run_delete(rt: &Runtime, globals: &GlobalOpts, args: &DeleteArgs) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let plan = Plan::resolve(
        &args.review,
        async |id: &ReviewId| get(&api, &found, *id).await,
        |review| review.id,
    )
    .await?;
    plan.confirm(args.yes, |r| format!("delete review {} on #{}", r.id, found.pr.number))?;
    plan.run(async |review| {
        api.repo()
            .delete_pull_review(&found.slug.owner, &found.slug.name, found.index(), review.id.get())
            .await
            .map_err(|e| missing_review(e, &found, review.id))?;
        support::note(rt.term(), &format!("Deleted review {} on #{}", review.id, found.pr.number));
        Ok(())
    })
    .await
}

pub async fn run_dismiss(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &DismissArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let read = args.reason.read(rt, "", Ext::Markdown)?;
    let message = match super::needed_words(read, super::flagged(&args.reason), "reason")? {
        Some(m) => m,
        None if support::can_prompt(rt) => {
            interact::ask(Needed::Flag("--body"), "Reason for dismissing", None)?
        }
        None => {
            return Err(support::missing(
                "-b/--body or -F/--body-file",
                "the reason for dismissing",
            ));
        }
    };
    if message.trim().is_empty() {
        return Err(Error::new(ErrorKind::Cancelled));
    }
    let options = DismissPullReviewOptions { message: Some(message), priors: None };
    let review = api
        .repo()
        .dismiss_pull_review(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            args.review.get(),
            &options,
        )
        .await
        .map_err(|e| missing_review(e, &found, args.review))?;
    if emit.machine() {
        return emit.json(&review);
    }
    support::note(rt.term(), &format!("Dismissed review {} on #{}", args.review, found.pr.number));
    Ok(())
}

pub async fn run_undismiss(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &UndismissArgs,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let review = api
        .repo()
        .un_dismiss_pull_review(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            args.review.get(),
        )
        .await
        .map_err(|e| missing_review(e, &found, args.review))?;
    if emit.machine() {
        return emit.json(&review);
    }
    support::note(rt.term(), &format!("Restored review {} on #{}", args.review, found.pr.number));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing;
    use gitea_core::ErrorKind;

    /// Bug this prevents: `--review` taking any number of values, so `delete --review 9 42`
    /// read 42 as a second review and the pull request from the current branch. One value per
    /// `--review`, repeated for more; the positional stays the pull request.
    #[test]
    fn review_takes_one_value_and_leaves_the_pull_request_positional() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: super::DeleteArgs,
        }
        let parse = |argv: &[&str]| {
            <Harness as clap::Parser>::try_parse_from(argv).unwrap_or_else(|e| panic!("{e}")).args
        };
        let a = parse(&["x", "--review", "9", "42"]);
        assert_eq!(a.review.iter().map(|r| r.get()).collect::<Vec<_>>(), [9]);
        assert_eq!(a.pr.map(|p| p.to_string()).as_deref(), Some("42"));
        let a = parse(&["x", "--review", "9", "--review", "10"]);
        assert_eq!(a.review.iter().map(|r| r.get()).collect::<Vec<_>>(), [9, 10]);
        assert!(a.pr.is_none());
    }

    const PR: &str = r#"{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
    const BASE: &str = "/api/v1/repos/o/r/pulls/42/reviews";

    fn fake(reviews: &str) -> Arc<gitea_core::http::FakeTransport> {
        fake_as(reviews, Canned::json(200, r#"{"login":"me"}"#))
    }

    /// [`fake`], `GET /user` answered with `me`.
    fn fake_as(reviews: &str, me: Canned) -> Arc<gitea_core::http::FakeTransport> {
        fake_full(reviews, me, PR)
    }

    /// [`fake_as`], #42 read as `pr`.
    fn fake_full(reviews: &str, me: Canned, pr: &str) -> Arc<gitea_core::http::FakeTransport> {
        let pr = pr.to_owned();
        let pull_ref = r#"[{"ref":"refs/pull/42/head","object":{"sha":"abc"}}]"#;
        let pr = move |_: &gitea_core::http::transport::RecordedCall| Canned::json(200, pr.clone());
        fake_parts((reviews, reviews), me, pr, Canned::json(200, pull_ref))
    }

    /// [`fake_full`], #42 read through `pr` (which sees each request) and `refs/pull/42/head`
    /// answered with `pull_ref`.
    fn fake_parts(
        (first, then): (&str, &str),
        me: Canned,
        pr: impl Fn(&gitea_core::http::transport::RecordedCall) -> Canned + Send + Sync + 'static,
        pull_ref: Canned,
    ) -> Arc<gitea_core::http::FakeTransport> {
        let f = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls/42", pr);
        let f = testing::on(f, "GET", "/api/v1/user", me);
        let f = testing::on(f, "GET", "/api/v1/repos/o/r/git/refs/pull/42/head", pull_ref);
        let lists = std::sync::atomic::AtomicUsize::new(0);
        let (first, then) = (first.to_owned(), then.to_owned());
        let f = testing::on_fn(f, "GET", BASE, move |_| {
            let at_first = lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            testing::one_page(if at_first { &first } else { &then })
        });
        let done = r#"{"id":9,"state":"COMMENT"}"#;
        let f =
            testing::on(f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9", Canned::json(200, done));
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/9",
            Canned::json(200, r#"{"id":9,"state":"PENDING","user":{"login":"me"}}"#),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/8",
            Canned::json(200, r#"{"id":8,"state":"PENDING","user":{"login":"someone"}}"#),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/10",
            Canned::json(200, r#"{"id":10,"state":"COMMENT"}"#),
        );
        let f = testing::on(
            f,
            "GET",
            "/api/v1/repos/o/r/pulls/42/reviews/77",
            Canned::json(404, r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#),
        );
        let f = testing::on(f, "DELETE", "/api/v1/repos/o/r/pulls/42/reviews/9", testing::empty());
        let f = testing::on(f, "DELETE", "/api/v1/repos/o/r/pulls/42/reviews/10", testing::empty());
        let f = testing::on(
            f,
            "POST",
            "/api/v1/repos/o/r/pulls/42/reviews/9/dismissals",
            Canned::json(200, done),
        );
        let f = testing::on(
            f,
            "POST",
            "/api/v1/repos/o/r/pulls/42/reviews/9/undismissals",
            Canned::json(200, done),
        );
        Arc::new(f)
    }

    const MINE: &str = r#"[{"id":8,"state":"PENDING","user":{"login":"someone"}},{"id":9,"state":"PENDING","user":{"login":"Me"},"comments_count":1,"body":"first pass"}]"#;

    fn run(argv: &[&str], fake: &Arc<gitea_core::http::FakeTransport>) -> gitea_core::Result<()> {
        let mut full = argv.to_vec();
        full.extend(["-R", "o/r"]);
        testing::run_argv(&full, fake.clone(), testing::checkout)
    }

    /// Bug this prevents — read from Gitea 28.4's `SubmitReview`, which sets the review's body to
    /// the one sent, always: a submit with no body flag sent `""` and wiped the draft's text. It
    /// sends the draft's own body unless a new one is given.
    #[test]
    fn submit_without_id_finds_my_only_pending_review_and_keeps_its_body() {
        let f = fake(MINE);
        run(&["pr", "review", "submit", "42", "-c"], &f).unwrap();
        assert_eq!(
            testing::body(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9"),
            serde_json::json!({"body": "first pass", "event": "COMMENT"})
        );
        let f = fake(MINE);
        run(&["pr", "review", "submit", "42", "-c", "-b", "second pass"], &f).unwrap();
        assert_eq!(
            testing::body(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9")["body"],
            "second pass"
        );
    }

    /// Bug this prevents: a draft whose words are its body, with no inline comment, asked for a
    /// body again (or refused under `--no-input`), though it has one. And `-e` opened on an empty
    /// buffer, so the body written in the draft was retyped or lost: it opens on the draft's.
    #[test]
    fn a_drafts_own_body_is_its_words_and_seeds_the_editor() {
        let bodied = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"body":"first pass"}]"#;
        let f = fake(bodied);
        run(&["pr", "review", "submit", "42", "-c", "--no-input"], &f).unwrap();
        assert_eq!(
            testing::body(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9")["body"],
            "first pass"
        );
        let f = fake(bodied);
        crate::runtime::testing::configure("editor", "sed -i -e '1s/^/edited /'");
        run(&["pr", "review", "submit", "42", "-c", "-e"], &f).unwrap();
        assert_eq!(
            testing::body(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9")["body"],
            "edited first pass"
        );
    }

    /// An empty `-b` on a submit that needs words is a usage error, not a cancel; so is one on a
    /// dismissal, which always needs a reason.
    #[test]
    fn an_empty_body_flag_on_submit_or_dismiss_is_a_usage_error() {
        let bare = r#"[{"id":9,"state":"PENDING","user":{"login":"Me"}}]"#;
        let f = fake(bare);
        let e = run(&["pr", "review", "submit", "42", "-c", "-b", ""], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e:?}");
        assert!(e.to_string().contains("-b/--body"), "{e}");
        let f = fake(MINE);
        let e =
            run(&["pr", "review", "dismiss", "42", "--review", "9", "-b", " "], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e:?}");
        assert!(e.to_string().contains("-b/--body"), "{e}");
    }

    /// Bug this prevents — read from Gitea 28.4's `SubmitPullReview`: submitting pins the review
    /// to the head as it is then, whatever the draft was written on, so a draft started before a
    /// push was approved as if it had seen the new code. An approval or a change request of a
    /// draft written on another commit is refused without `--yes`, naming both; a comment is not
    /// a verdict on the code, and goes ahead.
    #[test]
    fn submitting_a_verdict_on_a_draft_of_an_older_head_needs_yes() {
        let old = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1,"commit_id":"0ld0ld0ld0ld"}]"#;
        for verdict in [&["-a"][..], &["-r", "-b", "no"][..]] {
            let f = fake(old);
            let mut argv = vec!["pr", "review", "submit", "42", "--no-input"];
            argv.extend_from_slice(verdict);
            let e = run(&argv, &f).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{verdict:?}: {e}");
            let said = format!("{e} {}", e.ctx.hint.clone().unwrap_or_default());
            assert!(said.contains("0ld0ld0") && said.contains("abc"), "{said}");
            assert!(said.contains("--yes"), "{said}");
            assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());

            argv.push("--yes");
            run(&argv, &f).unwrap();
            assert_eq!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").len(), 1);
        }
        let f = fake(old);
        run(&["pr", "review", "submit", "42", "-c", "--no-input"], &f).unwrap();
        // A draft of the head itself goes ahead.
        let f = fake(r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"commit_id":"abc"}]"#);
        run(&["pr", "review", "submit", "42", "-a", "--no-input"], &f).unwrap();
    }

    /// Bug this prevents — read from Gitea 28.4: `SubmitPullReview` checks only that the named
    /// review is pending, then submits the *caller's own* draft, so an admin naming someone
    /// else's pending review (which only an admin can see) published their own, or failed with
    /// a message about content. Refused, naming whose it is; nothing is sent.
    #[test]
    fn submitting_someone_elses_pending_review_is_refused() {
        let f = fake(MINE);
        let e = run(&["pr", "review", "submit", "42", "--review", "8", "-a"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("someone"), "{e}");
        assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/8").is_empty());
        assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());

        // My own, named, goes ahead.
        let f = fake(MINE);
        run(&["pr", "review", "submit", "42", "--review", "9", "-a"], &f).unwrap();
        assert_eq!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").len(), 1);
    }

    /// What a token without `read:user` gets from `GET /user`.
    fn no_read_user() -> Canned {
        Canned::json(
            403,
            r#"{"message":"token does not have at least one of required scope(s): [read:user]"}"#,
        )
    }

    /// Bug this prevents: `submit` reading `GET /user`, which needs `read:user`, so a token with
    /// only `write:repository` could not submit. Without a login a visible draft may be someone
    /// else's (an admin sees them all), so nothing of it is reused: the body must be given, and a
    /// verdict on code asks first, its commit unknown. The one draft in view may be named.
    #[test]
    fn a_token_that_cannot_read_the_user_submits_only_what_it_gives() {
        let one = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1,"body":"first pass","commit_id":"abc"}]"#;
        let f = fake_as(one, no_read_user());
        run(&["pr", "review", "submit", "42", "-c", "-b", "mine"], &f).unwrap();
        assert_eq!(
            testing::body(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9")["body"],
            "mine"
        );

        let f = fake_as(one, no_read_user());
        let e = run(&["pr", "review", "submit", "42", "-c", "--no-input"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("read:user"), "{e}");

        let f = fake_as(one, no_read_user());
        let e =
            run(&["pr", "review", "submit", "42", "-a", "-b", "ok", "--no-input"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("--yes"), "{e}");

        // Naming the one draft in view is no dead end.
        let f = fake_as(one, no_read_user());
        run(&["pr", "review", "submit", "42", "--review", "9", "-c", "-b", "x"], &f).unwrap();
        assert_eq!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").len(), 1);
    }

    /// Bug this prevents: without a login and two drafts in view, `submit` said to choose one
    /// with `--review`, which was then refused: a dead end. It says a token with read:user is
    /// needed to tell them apart, and never points at `--review`. "you have", not "you has".
    #[test]
    fn with_no_login_two_drafts_in_view_need_read_user_not_review() {
        for argv in [
            &["pr", "review", "submit", "42", "-c", "-b", "x"][..],
            &["pr", "review", "submit", "42", "--review", "9", "-c", "-b", "x"][..],
        ] {
            let f = fake_as(MINE, no_read_user());
            let e = run(argv, &f).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            let said = format!("{e} {}", e.ctx.hint.clone().unwrap_or_default());
            assert!(said.contains("read:user") && !said.contains("--review"), "{said}");
            assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());
        }
        let f = fake_as(MINE, no_read_user());
        let e = run(&["pr", "review", "submit", "42", "-c", "-b", "x"], &f).unwrap_err();
        assert!(e.to_string().contains("you have 2 pending reviews"), "{e}");
        let f = fake_as("[]", no_read_user());
        let e = run(&["pr", "review", "submit", "42", "-c", "-b", "x"], &f).unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        assert!(
            hint.contains("you have no pending review") && !hint.contains("--review"),
            "{hint}"
        );
    }

    /// Bug this prevents: `submit -e`'s typed body lost when the submit then failed. It is saved
    /// in a file the error names, as `pr review`'s is.
    #[test]
    fn a_body_typed_for_submit_is_kept_when_it_fails() {
        let draft = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1}]"#;
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, PR),
        );
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f = testing::on(f, "GET", BASE, testing::one_page(draft));
        let f = testing::on(
            f,
            "POST",
            "/api/v1/repos/o/r/pulls/42/reviews/9",
            Canned::json(500, r#"{"message":"boom"}"#),
        );
        let f = Arc::new(f);
        crate::runtime::testing::configure("editor", "printf 'typed words' >");
        let e = run(&["pr", "review", "submit", "42", "-c", "-e"], &f).unwrap_err();
        let hint = e.ctx.hint.clone().unwrap_or_default();
        // "is saved", not "saved".
        assert!(hint.contains("your review body is saved in "), "{hint}");
        let path = hint.rsplit("saved in ").next().expect("a path").trim();
        let kept = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{hint}: {e}"));
        let _ = std::fs::remove_file(path);
        assert_eq!(kept, "typed words", "{hint}");
    }

    /// Bug this prevents: any failure of `GET /user` (a server error, the network) read as "no
    /// read:user scope" and the review carried on guessing. Only a 403 falls back.
    #[test]
    fn only_a_refused_user_read_falls_back() {
        let f = fake_as(MINE, Canned::json(500, r#"{"message":"boom"}"#));
        let e = run(&["pr", "review", "submit", "42", "-c", "-b", "x"], &f).unwrap_err();
        assert_ne!(e.exit_code(), 2, "{e}");
        assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());
    }

    /// Bug this prevents: an emptied editor, seeded with the draft's body, or an explicit `-b ''`
    /// sent `""` and wiped the draft's body. The editor cancels; the flag is refused.
    #[test]
    fn an_empty_body_never_replaces_the_drafts() {
        let f = fake(MINE);
        let e = run(&["pr", "review", "submit", "42", "-c", "-b", ""], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());

        let f = fake(MINE);
        crate::runtime::testing::configure("editor", ": >");
        let e = run(&["pr", "review", "submit", "42", "-c", "-e"], &f).unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Cancelled), "{e:?}");
        assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());
    }

    /// Bug this prevents: with `refs/pull/42/head` missing, the head read after the body was the
    /// pull request as read at the start, so a push while the editor was open went unseen. The
    /// pull request is read again.
    #[test]
    fn with_no_pull_ref_the_head_is_read_again() {
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let pr = move |_: &gitea_core::http::transport::RecordedCall| {
            let first = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            let sha = if first { "abc" } else { "m0ved" };
            // A pull request from the repository itself, whose head.sha follows the ref.
            let head = format!(
                r#""sha":"{sha}","repo":{{"full_name":"o/r","name":"r","owner":{{"login":"o"}}}}"#
            );
            Canned::json(200, PR.replace(r#""sha":"abc""#, &head))
        };
        let draft = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"commit_id":"abc"}]"#;
        let f = fake_parts(
            (draft, draft),
            Canned::json(200, r#"{"login":"me"}"#),
            pr,
            Canned::json(
                404,
                r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
            ),
        );
        let e = run(&["pr", "review", "submit", "42", "-a", "--no-input"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("m0ved"), "{e}");
    }

    /// Bug this prevents: `submit` read the draft once, before any editor or `-F -`, and sent its
    /// body back over whatever was written in the browser meanwhile. It is read again right
    /// before submitting, and a draft whose body, comments or commit changed is refused.
    #[test]
    fn a_draft_that_changed_before_submitting_is_refused() {
        let was = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1,"body":"first pass","commit_id":"abc"}]"#;
        let now = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1,"body":"edited in the browser","commit_id":"abc"}]"#;
        let pr = |_: &gitea_core::http::transport::RecordedCall| Canned::json(200, PR);
        let ok = r#"[{"ref":"refs/pull/42/head","object":{"sha":"abc"}}]"#;
        let me = Canned::json(200, r#"{"login":"me"}"#);
        let f = fake_parts((was, now), me, pr, Canned::json(200, ok));
        let e = run(&["pr", "review", "submit", "42", "-c"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("changed"), "{e}");
        assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());
    }

    /// Bug this prevents: refusing to approve a draft of an older head, unconfirmed, ended with
    /// "pass --yes", whose approval goes to the new head, unseen. The refusal names that risk and
    /// how to see what changed first.
    #[test]
    fn a_refused_approval_of_an_older_draft_says_how_to_see_the_new_code() {
        let old = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1,"commit_id":"0ld0ld0"}]"#;
        let f = fake(old);
        let e = run(&["pr", "review", "submit", "42", "-a", "--no-input"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        let said = format!("{e} {}", e.ctx.hint.clone().unwrap_or_default());
        assert!(said.contains("never saw"), "{said}");
        assert!(said.contains("commit compare 0ld0ld0...abc"), "{said}");
    }

    /// Bug this prevents: without a login, `-b ''` refused with advice to leave `-b` out to keep
    /// the draft's body, which is not kept then (the draft may be someone else's).
    #[test]
    fn with_no_login_an_empty_body_refusal_does_not_offer_the_drafts() {
        let one =
            r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1,"body":"b"}]"#;
        let f = fake_as(one, no_read_user());
        let e = run(&["pr", "review", "submit", "42", "-c", "-b", ""], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(!e.to_string().contains("leave"), "{e}");
    }

    /// Bug this prevents: a named draft deleted (or submitted) while the body was being written
    /// came back from the re-read as a bare not-found. It is the same "changed or went" refusal.
    #[test]
    fn a_named_draft_that_went_meanwhile_is_the_changed_refusal() {
        let draft = r#"{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1}"#;
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let f = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls/42",
            Canned::json(200, PR),
        );
        let f = testing::on(f, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let f =
            testing::on_fn(f, "GET", "/api/v1/repos/o/r/pulls/42/reviews/9", move |_| match reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            {
                0 => Canned::json(200, draft),
                _ => Canned::json(
                    404,
                    r#"{"message":"not found","url":"https://git.example.org/api/swagger"}"#,
                ),
            });
        let f = Arc::new(f);
        let e = run(&["pr", "review", "submit", "42", "--review", "9", "-c", "-b", "x"], &f)
            .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("changed"), "{e}");
    }

    /// Bug this prevents: with no head to name (no pull ref, and none reported), the question
    /// said "head ()".
    #[test]
    fn with_no_head_the_question_names_no_commit() {
        let one = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1}]"#;
        let bare = r#"{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42"}"#;
        let pr = move |_: &gitea_core::http::transport::RecordedCall| Canned::json(200, bare);
        let f = fake_parts(
            (one, one),
            no_read_user(),
            pr,
            Canned::json(404, r#"{"message":"no","url":"https://git.example.org/api/swagger"}"#),
        );
        let e =
            run(&["pr", "review", "submit", "42", "-a", "-b", "ok", "--no-input"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(!e.to_string().contains("()"), "{e}");
    }

    /// Bug this prevents: with the pull ref refused, `submit`'s check of an older draft was
    /// skipped for every pull request; for one from the repository itself `head.sha` follows the
    /// same branch, so it is read again and compared.
    #[test]
    fn with_a_refused_pull_ref_a_same_repository_head_is_still_checked() {
        let same = r#"{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42","head":{"ref":"feature","label":"feature","sha":"m0ved","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"}}},"base":{"ref":"main","label":"main","sha":"def","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"}}}}"#;
        let draft = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1,"commit_id":"abc"}]"#;
        let pr = move |_: &gitea_core::http::transport::RecordedCall| Canned::json(200, same);
        let denied = Canned::json(
            403,
            r#"{"message":"token does not have at least one of required scope(s): [read:repository]"}"#,
        );
        let f = fake_parts((draft, draft), Canned::json(200, r#"{"login":"me"}"#), pr, denied);
        let e = run(&["pr", "review", "submit", "42", "-a", "--no-input"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("m0ved"), "{e}");
    }

    /// Bug this prevents: an AGit pull request (pushed to refs/for/…, with no head branch) was
    /// taken for a fork when its pull ref was refused, and the older-draft check skipped; Gitea
    /// reports an AGit pull request's `head.sha` from that very ref (28.4's convert `ToAPIPullRequest`
    /// for `PullRequestFlowAGit`), so it is read again and compared.
    #[test]
    fn with_a_refused_pull_ref_an_agit_head_is_still_checked() {
        let agit = r#"{"number":42,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/42","head":{"ref":"refs/pull/42/head","label":"","sha":"m0ved"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
        let draft = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1,"commit_id":"abc"}]"#;
        let pr = move |_: &gitea_core::http::transport::RecordedCall| Canned::json(200, agit);
        let denied = Canned::json(
            403,
            r#"{"message":"token does not have at least one of required scope(s): [read:repository]"}"#,
        );
        let f = fake_parts((draft, draft), Canned::json(200, r#"{"login":"me"}"#), pr, denied);
        let e = run(&["pr", "review", "submit", "42", "-a", "--no-input"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("m0ved"), "{e}");
    }

    /// Bug this prevents: the "head not checked" note said once a process, so a second run in
    /// the same process (a test, a library user) never said it. Once a run.
    #[test]
    fn the_unchecked_note_is_said_once_a_run() {
        let draft = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"comments_count":1,"commit_id":"0ld"}]"#;
        for _ in 0..2 {
            let said = testing::asides(|| {
                let pr = |_: &gitea_core::http::transport::RecordedCall| Canned::json(200, PR);
                let denied = Canned::json(
                    403,
                    r#"{"message":"token does not have at least one of required scope(s): [read:repository]"}"#,
                );
                let f =
                    fake_parts((draft, draft), Canned::json(200, r#"{"login":"me"}"#), pr, denied);
                run(&["pr", "review", "submit", "42", "-a", "--no-input"], &f).unwrap();
            });
            assert_eq!(said.iter().filter(|s| s.contains("not checked")).count(), 1, "{said:?}");
            // Bug this prevents: the note named only one cause of a refused ref.
            assert!(said.iter().any(|s| s.contains("read:repository")), "{said:?}");
        }
    }

    /// Bug this prevents: comparing the draft with the fork's `head.sha`, which can be ahead of
    /// `refs/pull/N/head` in the base repository, the head Gitea files the submitted verdict
    /// against. The draft is compared with the base repository's ref.
    #[test]
    fn submit_compares_the_draft_with_the_base_repositorys_pull_ref() {
        let draft = r#"[{"id":9,"state":"PENDING","user":{"login":"me"},"commit_id":"abc"}]"#;
        let me = Canned::json(200, r#"{"login":"me"}"#);
        let f = fake_full(draft, me, &PR.replace(r#""sha":"abc""#, r#""sha":"f0rk""#));
        // The fork's branch moved on to f0rk; the base repository still has abc, as the draft.
        run(&["pr", "review", "submit", "42", "-a", "--no-input"], &f).unwrap();
        assert_eq!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").len(), 1);
    }

    #[test]
    fn submit_with_two_pending_lists_both_ids() {
        let two = r#"[{"id":8,"state":"PENDING","user":{"login":"me"}},{"id":9,"state":"PENDING","user":{"login":"me"}}]"#;
        let f = fake(two);
        let e = run(&["pr", "review", "submit", "42", "-a"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("8, 9"), "{e}");
        assert!(testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());
    }

    #[test]
    fn submit_with_none_pending_says_how_to_start_one() {
        let f = fake("[]");
        let e = run(&["pr", "review", "submit", "42", "-a"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 5, "{e}");
        let shown = format!("{e} {:?}", e.ctx.hint);
        assert!(shown.contains("--pending"), "{shown}");
    }

    #[test]
    fn submit_needs_a_verdict() {
        let f = fake(MINE);
        let e = run(&["pr", "review", "submit", "42"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--approve"), "{e}");
        assert_eq!(f.call_count(), 0, "refused before any request");
    }

    #[test]
    fn submit_of_a_named_review_that_is_not_pending_is_refused() {
        let f = fake(MINE);
        let e = run(&["pr", "review", "submit", "42", "--review", "10", "-a"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("not pending"), "{e}");
    }

    #[test]
    fn delete_two_with_one_missing_deletes_nothing() {
        let f = fake(MINE);
        let e =
            run(&["pr", "review", "delete", "42", "--review", "9", "--review", "77", "--yes"], &f)
                .unwrap_err();
        // The one failure's own exit code: a missing review is a not-found.
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(format!("{e:?}").contains("77"), "{e:?}");
        assert!(testing::calls(&f, "DELETE", "/api/v1/repos/o/r/pulls/42/reviews/9").is_empty());
        run(&["pr", "review", "delete", "42", "--review", "9", "--review", "10", "--yes"], &f)
            .unwrap();
        assert_eq!(testing::calls(&f, "DELETE", "/api/v1/repos/o/r/pulls/42/reviews/10").len(), 1);
    }

    /// Bug this prevents: `review dismiss -e` with the buffer emptied falling through to the
    /// prompt (or, under `--no-input`, a "pass --body" error), where `review submit -e` and
    /// `pr merge -e` read an emptied buffer as "never mind". It cancels here too.
    #[test]
    fn an_emptied_editor_cancels_a_dismissal() {
        use gitea_core::error::ErrorKind;
        let words = super::super::needed_words;
        let e = words(Some("  \n".to_owned()), false, "reason").unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Cancelled), "{e:?}");
        assert_eq!(words(Some("why".to_owned()), false, "reason").unwrap().as_deref(), Some("why"));
        // An empty -b or -F is not an editor saying "never mind": it is a usage error.
        let e = words(Some(String::new()), true, "reason").unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert_eq!(words(None, false, "reason").unwrap(), None);
    }

    #[test]
    fn dismiss_without_reason_and_no_prompt_names_body() {
        let f = fake(MINE);
        let e =
            run(&["pr", "review", "dismiss", "42", "--review", "9", "--no-input"], &f).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--body"), "{e}");
        run(&["pr", "review", "dismiss", "42", "--review", "9", "-b", "stale"], &f).unwrap();
        assert_eq!(
            testing::body(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9/dismissals"),
            serde_json::json!({"message": "stale"})
        );
    }

    #[test]
    fn undismiss_hits_the_route() {
        let f = fake(MINE);
        run(&["pr", "review", "undismiss", "42", "--review", "9"], &f).unwrap();
        assert_eq!(
            testing::calls(&f, "POST", "/api/v1/repos/o/r/pulls/42/reviews/9/undismissals").len(),
            1
        );
    }
}
