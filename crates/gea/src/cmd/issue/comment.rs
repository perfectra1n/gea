//! One comment flow for `gea issue comment` and `gea pr comment`: add a comment, or edit or
//! delete one by id or your last one.
//!
//! A pull request is an issue to Gitea's comment routes (`/issues/{index}/comments`), so the
//! two groups differ only in how they find the index and in the words they use. Everything
//! else — where the text comes from, when a prompt may stand in for it, what an empty one
//! means, which comment "your last" is — is decided here once.
//!
//! # A comment id is not an issue index
//!
//! `/issues/comments/{id}` takes a database id shared by every issue on the instance, where
//! `/issues/{index}` takes the number users type. A comment id typed where it does not belong
//! edits or deletes a real comment on some other issue, so a comment named by id is read first
//! and refused unless it is on the issue the command named.

use clap::Args as ClapArgs;
use gitea_client::Api;
use gitea_client::query::IssueGetCommentsQuery;
use gitea_core::error::{Error, ErrorKind, Resource, Result};
use gitea_core::types::RepoSlug;
use gitea_core::types::ids::{CommentId, IssueIndex};
use gitea_model::{Comment, CreateIssueCommentOption, EditIssueCommentOption};

use super::attachment::{AttachArg, Host};
use crate::args::YesArg;
use crate::cmd::support::follow_ups::FollowUps;
use crate::cmd::support::interact::{Action, Needed};
use crate::cmd::support::{self, Emit, Ext};
use crate::output::table::defang_line;
use crate::runtime::Runtime;

/// `-b/--body`, `-F/--body-file` and `-e/--editor` for a comment. Unlike [`BodyOpts`](crate::cmd::support::BodyOpts), `-e`
/// may be given with `-b` or `-F`, whose text then seeds the editor: a draft to finish there.
/// The buffer is the comment whole; a comment has no title for its first line to become.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct CommentBody {
    /// Body text
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// Read the body from a file; `-` reads stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE", conflicts_with = "body")]
    pub body_file: Option<String>,

    /// Open the editor; the whole buffer is the body. With -b or -F, it starts from their text
    #[arg(
        short = 'e',
        long,
        help = support::WHOLE_BUFFER_HELP,
        long_help = "Open the editor; the whole buffer is the body. With -b or -F, it starts from \
                     their text"
    )]
    pub editor: bool,
}

impl CommentBody {
    /// Whether any of the three was given.
    pub fn given(&self) -> bool {
        self.body.is_some() || self.body_file.is_some() || self.editor
    }

    /// The text, or `None` when none of the three was given. The editor starts from what `-b`
    /// or `-F` gave, or else from `current` (the comment an edit changes, or nothing).
    fn read(&self, rt: &Runtime, current: &str) -> Result<Option<String>> {
        let given = support::editor::BodySource {
            text: self.body.as_deref(),
            file: self.body_file.as_deref(),
            names: support::editor::BODY,
        }
        .read_stdin()?;
        if self.editor {
            let edited =
                support::Interact::of(rt).edit(seed(given.as_deref(), current), Ext::Markdown)?;
            return Ok(Some(edited));
        }
        Ok(given)
    }
}

/// What the editor starts from: the text the flags gave, or else `current`.
fn seed<'a>(given: Option<&'a str>, current: &'a str) -> &'a str {
    given.unwrap_or(current)
}

/// What `issue comment` and `pr comment` do. At most one of these picks it; none means add.
#[derive(Debug, Default, ClapArgs)]
#[command(group(clap::ArgGroup::new("mode").multiple(false)))]
pub struct CommentMode {
    /// Edit this comment instead of adding one: a comment id, as `view --comments` prints, not an
    /// issue number
    #[arg(
        long,
        value_name = "COMMENT-ID",
        group = "mode",
        value_parser = crate::args::refusing::<CommentId>
    )]
    pub edit: Option<CommentId>,

    /// Edit your last comment here
    #[arg(long, group = "mode")]
    pub edit_last: bool,

    /// Delete this comment: a comment id, as `view --comments` prints
    #[arg(
        long,
        value_name = "COMMENT-ID",
        group = "mode",
        value_parser = crate::args::refusing::<CommentId>
    )]
    pub delete: Option<CommentId>,

    /// Delete your last comment here
    #[arg(long, group = "mode")]
    pub delete_last: bool,

    #[command(flatten)]
    pub yes: YesArg,
}

/// The one thing a comment command does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentAction {
    Add,
    Edit(CommentId),
    EditLast,
    Delete(CommentId),
    DeleteLast,
}

impl CommentMode {
    /// The action the flags pick (clap's group allows at most one).
    pub fn action(&self) -> CommentAction {
        match (self.edit, self.edit_last, self.delete, self.delete_last) {
            (Some(id), ..) => CommentAction::Edit(id),
            (None, true, ..) => CommentAction::EditLast,
            (None, false, Some(id), _) => CommentAction::Delete(id),
            (None, false, None, true) => CommentAction::DeleteLast,
            (None, false, None, false) => CommentAction::Add,
        }
    }

    /// Refuse text or files given to a deletion, before anything is read: they would be
    /// silently ignored.
    pub fn validate(&self, body: &CommentBody, attach: &AttachArg) -> Result<()> {
        match self.action() {
            CommentAction::Delete(_) | CommentAction::DeleteLast
                if body.given() || !attach.files.is_empty() =>
            {
                Err(support::usage(
                    "--delete and --delete-last take no text or files; drop -b/--body, \
                     -F/--body-file, -e/--editor and --attachment",
                ))
            }
            CommentAction::Add
            | CommentAction::Edit(_)
            | CommentAction::EditLast
            | CommentAction::Delete(_)
            | CommentAction::DeleteLast => Ok(()),
        }
    }
}

/// Which kind of thread the comments are on, for the words and the commands messages name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thread {
    Issue,
    PullRequest,
}

impl Thread {
    /// The `gea` group that comments on this kind: `issue` or `pr`.
    pub fn group(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::PullRequest => "pr",
        }
    }
}

/// Where the comments are: an issue or pull request of a repository.
#[derive(Debug, Clone, Copy)]
pub struct On<'a> {
    pub slug: &'a RepoSlug,
    pub index: IssueIndex,
    pub thread: Thread,
    /// The repository a retry names, when `-R` or `--host` pointed there
    /// ([`follow_ups::carried`](crate::cmd::support::follow_ups::carried)).
    pub carried: &'a crate::cmd::support::follow_ups::Carry,
}

impl On<'_> {
    /// `gea {group} {verb} {n}{rest}` on this thread, for a hint: on this instance and
    /// repository, as this caller, through the shared command builder.
    fn gea(&self, verb: &str, rest: &str) -> String {
        // As the caller: a comment is its author's to edit or delete.
        self.carried
            .as_caller(gitea_core::error::render::command_with(
                &format!("{} {verb} {}{rest}", self.thread.group(), self.index),
                &[],
                crate::session::instance().as_deref(),
                Some(self.slug),
            ))
            .to_string()
    }
}

/// The one comment flow for an issue or a pull request.
pub async fn run(
    rt: &Runtime,
    api: &Api,
    on: On<'_>,
    mode: &CommentMode,
    body: &CommentBody,
    attach: &AttachArg,
    emit: &mut Emit,
) -> Result<()> {
    mode.validate(body, attach)?;
    attach.check()?;
    attach.check_instance(api).await?;
    let written = match mode.action() {
        CommentAction::Add => {
            let text = new_text(rt, body)?;
            let option = CreateIssueCommentOption { body: text };
            api.issue()
                .create_comment(&on.slug.owner, &on.slug.name, on.index.get(), &option)
                .await?
        }
        CommentAction::Edit(id) => {
            let comment = on_thread(api, on, id).await?;
            refuse_taken(api, on, attach, comment.id).await?;
            edit(rt, api, on, comment, body, attach).await?
        }
        CommentAction::EditLast => {
            let comment = last_own(api, on).await?;
            refuse_taken(api, on, attach, comment.id).await?;
            edit(rt, api, on, comment, body, attach).await?
        }
        CommentAction::Delete(id) => {
            return delete(api, on, on_thread(api, on, id).await?, mode.yes, emit).await;
        }
        CommentAction::DeleteLast => {
            return delete(api, on, last_own(api, on).await?, mode.yes, emit).await;
        }
    };
    let host = Host::Comment { issue: on.index, comment: written.id };
    let what = format!("comment {} on #{} was written", written.id, on.index);
    let mut steps = FollowUps::new(what, on.carried.clone());
    attach.upload(&mut steps, rt, api, on.slug, host, on.thread.group()).await?;
    emit.one_text(&written, |_| format!("{}\n", defang_line(&written.html_url)))?;
    steps.finish()
}

/// Refuse an `--attachment` name the edited comment already has, before the edit.
///
/// Read from the comment's attachment route: the comment document's own `assets` comes back
/// empty even when files are attached (measured, `live_issues::issue_attachments_round_trip_by_name`).
async fn refuse_taken(api: &Api, on: On<'_>, attach: &AttachArg, comment: CommentId) -> Result<()> {
    if attach.files.is_empty() {
        return Ok(());
    }
    let host = Host::Comment { issue: on.index, comment };
    attach.refuse_taken(host, &host.list(api, on.slug).await?)
}

/// The text of a new comment: the flags, then a prompt where one may be asked. Every comment
/// command refuses an empty one the same way.
fn new_text(rt: &Runtime, body: &CommentBody) -> Result<String> {
    let text = match body.read(rt, "")? {
        Some(text) if !text.trim().is_empty() => text,
        // The editor was opened and closed empty: the user backed out.
        Some(_) if body.editor => return Err(Error::new(ErrorKind::Cancelled)),
        Some(_) | None if support::can_prompt(rt) => {
            support::interact::ask(Needed::Flag("--body"), "Comment", None)?
        }
        Some(_) | None => return Err(missing()),
    };
    if text.trim().is_empty() {
        return Err(Error::new(ErrorKind::Cancelled));
    }
    Ok(text)
}

fn missing() -> Error {
    support::missing("-b/--body, -F/--body-file or -e/--editor", "a comment body")
}

/// Replace `comment`'s text. With no text flag, the editor opens on what is there now, so an
/// edit is an amend rather than a blind overwrite.
async fn edit(
    rt: &Runtime,
    api: &Api,
    on: On<'_>,
    comment: Comment,
    body: &CommentBody,
    attach: &AttachArg,
) -> Result<Comment> {
    // Files and no text: the files go onto the comment as it is, with no editor opened and no
    // body demanded for an edit that was not asked for.
    if !body.given() && !attach.files.is_empty() {
        return Ok(comment);
    }
    let text = match body.read(rt, &comment.body)? {
        Some(text) => text,
        None if support::can_prompt(rt) => {
            support::Interact::of(rt).edit(&comment.body, Ext::Markdown)?
        }
        None => return Err(missing()),
    };
    if text.trim().is_empty() {
        return Err(Error::new(ErrorKind::Cancelled));
    }
    let option = EditIssueCommentOption { body: text };
    api.issue().edit_comment(&on.slug.owner, &on.slug.name, comment.id.get(), &option).await
}

/// Delete `comment`, once confirmed.
async fn delete(
    api: &Api,
    on: On<'_>,
    comment: Comment,
    yes: YesArg,
    emit: &mut Emit,
) -> Result<()> {
    let what = format!("delete comment {} on #{}", comment.id, on.index);
    support::confirm(yes, Action::Fragment(&what))?;
    api.issue().delete_comment(&on.slug.owner, &on.slug.name, comment.id.get()).await?;
    emit.one_text(&comment, |_| format!("Deleted comment {} on #{}\n", comment.id, on.index))
}

/// Your newest comment on the thread, or a not-found naming it and how to add one.
async fn last_own(api: &Api, on: On<'_>) -> Result<Comment> {
    let me = crate::args::user::me(api).await?;
    let q = IssueGetCommentsQuery::default();
    // A single-page route in the specification: every comment comes back at once.
    let comments =
        api.issue().get_comments(&on.slug.owner, &on.slug.name, on.index.get(), &q).await?;
    comments
        .into_iter()
        .rev()
        .find(|c| c.user.as_ref().is_some_and(|u| u.login.eq_ignore_ascii_case(&me)))
        .ok_or_else(|| {
            support::not_found(Resource::Comment, format!("of yours on #{}", on.index), on.slug)
                .with_hint(format!(
                    "you have not commented on #{} yet; add one with `{}`",
                    on.index,
                    on.gea("comment", "")
                ))
        })
}

/// Comment `id`, refused unless it is on the thread: a comment id from another issue would
/// otherwise be edited or deleted there.
pub(crate) async fn on_thread(api: &Api, on: On<'_>, id: CommentId) -> Result<Comment> {
    let comment = api
        .issue()
        .get_comment(&on.slug.owner, &on.slug.name, id.get())
        .await
        .map_err(|e| e.retarget_not_found(Resource::Comment, id, Some(on.slug)))?;
    let here = [format!("/issues/{}", on.index), format!("/pulls/{}", on.index)];
    let on_it = [&comment.issue_url, &comment.pull_request_url]
        .into_iter()
        .any(|url| here.iter().any(|suffix| url.trim_end_matches('/').ends_with(suffix.as_str())));
    if !on_it {
        return Err(support::usage(format!(
            "comment {id} is not on #{} (it is on {}); a comment id is not an issue number — \
             `{}` lists this one's",
            on.index,
            // Gitea fills `pull_request_url` instead for a pull request's comment.
            [&comment.issue_url, &comment.pull_request_url]
                .into_iter()
                .find(|url| !url.is_empty())
                .map_or("another issue", String::as_str),
            on.gea("view", " --comments"),
        )));
    }
    Ok(comment)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gitea_core::http::FakeTransport;
    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const COMMENTS: &str = "/api/v1/repos/o/r/issues/4/comments";

    /// Bug this prevents: `issue comment 4 -b draft -e`, and `--edit 12 -b x -e`, refused as
    /// conflicting, where they used to open the editor on the text given. `-b`/`-F` seed the
    /// editor; without either, an edit seeds it with the comment as it is.
    #[test]
    fn body_flags_seed_the_editor() {
        use clap::Parser;

        #[derive(Parser)]
        struct Line {
            #[command(flatten)]
            body: super::CommentBody,
        }
        let parse = |argv: &[&str]| Line::try_parse_from(argv).map(|l| l.body);
        let both = parse(&["x", "-b", "draft", "-e"]).expect("-b with -e parses");
        assert!(both.editor && both.body.as_deref() == Some("draft"));
        assert!(parse(&["x", "-F", "notes.md", "-e"]).is_ok());
        assert!(parse(&["x", "-b", "a", "-F", "notes.md"]).is_err(), "-b and -F still conflict");

        assert_eq!(super::seed(Some("draft"), "as it is"), "draft");
        assert_eq!(super::seed(None, "as it is"), "as it is");
    }

    /// Issue 4 (and pull request 5) with comments by `me` (10, 12) and `bob` (11, 13); comment
    /// 99 is on issue 7. `me` is the signed-in user.
    fn forge() -> Arc<FakeTransport> {
        let comment = |id: i64, who: &str, on: &str| {
            format!(
                r#"{{"id":{id},"body":"c{id}","user":{{"login":"{who}"}},"issue_url":"https://forge.test/o/r/{on}","html_url":"https://forge.test/o/r/{on}#issuecomment-{id}"}}"#
            )
        };
        let thread = format!(
            "[{},{},{},{}]",
            comment(10, "me", "issues/4"),
            comment(11, "bob", "issues/4"),
            comment(12, "me", "issues/4"),
            comment(13, "bob", "issues/4")
        );
        let fake =
            t::on(t::transport(), "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let fake = t::on(fake, "GET", COMMENTS, Canned::json(200, &thread));
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/issues/5/comments", Canned::json(200, "[]"));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            Canned::json(200, r#"{"number":5,"title":"p","state":"open"}"#),
        );
        let mut fake = fake;
        for (id, on) in [(10, "issues/4"), (12, "issues/4"), (99, "issues/7")] {
            let path = format!("/api/v1/repos/o/r/issues/comments/{id}");
            fake = t::on(fake, "GET", &path, Canned::json(200, comment(id, "me", on)));
            fake = t::on(fake, "PATCH", &path, Canned::json(200, comment(id, "me", on)));
            fake = t::on(fake, "DELETE", &path, t::empty());
        }
        Arc::new(fake)
    }

    fn writes(fake: &FakeTransport) -> Vec<String> {
        t::requests(fake).into_iter().filter(|r| !r.starts_with("GET")).collect()
    }

    /// "Your last comment" is yours, and the newest of yours, not the thread's newest.
    #[test]
    fn edit_last_edits_your_newest_comment_only() {
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "comment", "4", "--edit-last", "-b", "amended", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), ["PATCH /api/v1/repos/o/r/issues/comments/12"]);
        assert_eq!(
            t::body(&fake, "PATCH", "/api/v1/repos/o/r/issues/comments/12"),
            serde_json::json!({"body": "amended"})
        );
    }

    /// A deletion asks first; with nobody to ask, it is refused naming `--yes`.
    #[test]
    fn delete_last_needs_yes() {
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "comment", "4", "--delete-last", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        assert!(result.unwrap_err().to_string().contains("--yes"));
        assert!(writes(&fake).is_empty());
        let (result, out) = t::run_captured(
            &["issue", "comment", "4", "--delete-last", "--yes", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        result.unwrap();
        assert_eq!(writes(&fake), ["DELETE /api/v1/repos/o/r/issues/comments/12"]);
        assert_eq!(out, "Deleted comment 12 on #4\n");
    }

    /// Bug this prevents: `--delete 99` on issue 4 deleting a comment on issue 7, because a
    /// comment id is global to the instance.
    #[test]
    fn delete_refuses_a_comment_on_another_issue() {
        let fake = forge();
        let (result, _) = t::run_captured(
            &["issue", "comment", "4", "--delete", "99", "--yes", "-R", "o/r"],
            fake.clone(),
            t::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("not on #4"), "{e}");
        assert!(writes(&fake).is_empty());
    }

    /// Text given to a deletion is refused before any request.
    #[test]
    fn delete_with_a_body_flag_is_a_usage_error() {
        for group in ["issue", "pr"] {
            let fake = forge();
            let (result, _) = t::run_captured(
                &[group, "comment", "4", "--delete-last", "-b", "x", "-R", "o/r"],
                fake.clone(),
                t::checkout,
            );
            assert_eq!(result.unwrap_err().exit_code(), 2, "{group}");
            assert!(fake.calls().is_empty(), "{group}: {:?}", t::requests(&fake));
        }
    }

    /// No comment of yours: a not-found that says how to add one.
    #[test]
    fn no_own_comment_is_a_not_found_with_a_hint() {
        let fake = forge();
        let (result, _) = t::run_captured(
            &["pr", "comment", "5", "--edit-last", "-b", "x", "-R", "o/r"],
            fake,
            t::checkout,
        );
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 5);
        let shown = gitea_core::error::render::render(&e, gitea_core::error::render::Color::Never);
        assert!(shown.contains("gea pr comment 5"), "{shown}");
    }

    /// `issue comment` and `pr comment` refuse a missing body with the same words.
    #[test]
    fn issue_and_pr_comment_share_one_prompt_rule() {
        let refusal = |argv: &[&str]| {
            let (result, _) = t::run_captured(argv, forge(), t::checkout);
            result.unwrap_err().to_string()
        };
        let issue = refusal(&["issue", "comment", "4", "-R", "o/r"]);
        let pr = refusal(&["pr", "comment", "5", "-R", "o/r"]);
        assert_eq!(issue, pr);
        assert!(issue.contains("-b/--body"), "{issue}");
    }
}
