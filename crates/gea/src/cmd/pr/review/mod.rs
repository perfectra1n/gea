//! `gea pr review` — review a pull request, and the life of a review after it is written.
//!
//! **A group that still reviews when given no verb.** `gea pr review 42 -a` approves, as it always
//! has; `gea pr review list|view|submit|delete|dismiss|undismiss` are verbs on the reviews that
//! exist. clap's `args_conflicts_with_subcommands` keeps the two apart (the `gea ci` precedent),
//! so a branch named like a verb is reviewed with `gea pr review -- list`. The tooling that counts
//! leaves (`cli::leaf_paths`) counts `pr review` as one as well as a group.
//!
//! * [`create`]: write a review — a verdict, inline comments from flags, a JSON file or the diff in
//!   your editor ([`diff_review`]), or a pending review to finish later.
//! * [`read`]: `list` and `view`.
//! * [`lifecycle`]: `submit` a pending review, `delete`, `dismiss` and `undismiss`.
//!
//! Every verb takes the pull request the way every `gea pr` command does (an optional positional,
//! inferred from the branch), and a review by `--review ID`, the way `pr reply --to` names a
//! comment.

pub mod comments_file;
pub mod create;
pub mod diff_review;
pub mod lifecycle;
pub mod read;

use clap::{Args as ClapArgs, Subcommand};
use gitea_core::Result;
use gitea_model::ReviewStateType;

use crate::cmd::support::{Emit, FieldTable, in_runtime};
use crate::global::GlobalOpts;

/// `gea pr review --help`: set on the `pr` group's variant, where clap reads it.
pub const LONG_ABOUT: &str = "\
Review a pull request, or work with its reviews.

Given no verb, reviews it. Choose one of --approve, --comment, or --request-changes, or
--pending to start a review you submit later. Comments, change requests and pending
reviews require a body or at least one inline comment. Supply a body with -b, -F, or the interactive prompt.
While you have a pending review on the pull request, a verdict is refused: Gitea would publish
the draft with it. Finish the draft with `gea pr review submit`.

Add inline comments with --line PATH:LINE=TEXT, or --old-line for a removed line, from a
JSON file with --comments-file, or by writing them on the diff with --in-editor. With
inline comments and no verdict, the review is a comment.

To review a branch named like a verb, put -- before it: gea pr review -a -- list

  gea pr review --approve
  gea pr review 42 --request-changes -b 'the lexer still mishandles CRLF'
  gea pr review --comment -F notes.md
  gea pr review --line src/lex.rs:42='CRLF is dropped here' --line src/lex.rs:57='and here'
  gea pr review -r -b 'see inline' --old-line README.md:3='why remove this?'
  gea pr review --in-editor --comment -b 'a few nits'
  gea pr review --pending --line src/lex.rs:42='later'
  gea pr review list 42
  gea pr review submit 42 --approve";

#[derive(Debug, ClapArgs)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<Cmd>,

    // Bare `gea pr review [PR] …` writes a review.
    #[command(flatten)]
    pub create: create::Args,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the reviews of a pull request
    List(read::ListArgs),
    /// Show one review and its inline comments
    View(read::ViewArgs),
    /// Submit your pending review
    Submit(lifecycle::SubmitArgs),
    /// Delete reviews
    Delete(lifecycle::DeleteArgs),
    /// Dismiss a review, with a reason
    Dismiss(lifecycle::DismissArgs),
    /// Restore a dismissed review
    Undismiss(lifecycle::UndismissArgs),
}

impl Args {
    /// What the verb's `--json` selects from.
    pub fn fields(&self) -> FieldTable {
        use gitea_client::fields::FIELDS_PULL_REVIEW;
        match &self.command {
            None
            | Some(
                Cmd::List(_) | Cmd::View(_) | Cmd::Submit(_) | Cmd::Dismiss(_) | Cmd::Undismiss(_),
            ) => FieldTable::Model(FIELDS_PULL_REVIEW),
            // Notes on stderr only.
            Some(Cmd::Delete(_)) => FieldTable::Ignored,
        }
    }
}

/// Run the review verb, or write a review when there is none.
pub fn run(globals: &GlobalOpts, args: &Args, emit: Emit) -> Result<()> {
    match &args.command {
        None => {
            let a = &args.create;
            let checked = create::Checked::of(a)?;
            in_runtime(globals, emit, async |rt, out| {
                create::run(rt, globals, a, checked, out).await
            })
        }
        Some(Cmd::List(a)) => {
            in_runtime(globals, emit, async |rt, out| read::run_list(rt, globals, a, out).await)
        }
        Some(Cmd::View(a)) => {
            in_runtime(globals, emit, async |rt, out| read::run_view(rt, globals, a, out).await)
        }
        Some(Cmd::Submit(a)) => {
            let event = a.verdict.required()?;
            in_runtime(globals, emit, async |rt, out| {
                lifecycle::run_submit(rt, globals, a, event, out).await
            })
        }
        Some(Cmd::Delete(a)) => {
            in_runtime(globals, emit, async |rt, _| lifecycle::run_delete(rt, globals, a).await)
        }
        Some(Cmd::Dismiss(a)) => in_runtime(globals, emit, async |rt, out| {
            lifecycle::run_dismiss(rt, globals, a, out).await
        }),
        Some(Cmd::Undismiss(a)) => in_runtime(globals, emit, async |rt, out| {
            lifecycle::run_undismiss(rt, globals, a, out).await
        }),
    }
}

// `-a/--approve`, `-c/--comment`, `-r/--request-changes`: the verdict, shared by writing a review
// and submitting a pending one. No doc comment on the struct on purpose: clap would make it the
// `about` of every command that flattens it.
#[derive(Debug, Clone, Copy, Default, ClapArgs)]
pub struct Verdict {
    /// Approve it
    #[arg(short = 'a', long, conflicts_with_all = ["comment", "request_changes"])]
    pub approve: bool,

    /// Leave a review comment without a verdict
    #[arg(short = 'c', long, conflicts_with = "request_changes")]
    pub comment: bool,

    /// Request changes
    #[arg(short = 'r', long)]
    pub request_changes: bool,
}

impl Verdict {
    /// The verdict the flags name, if any.
    pub fn chosen(self) -> Option<ReviewStateType> {
        match (self.approve, self.comment, self.request_changes) {
            (true, _, _) => Some(ReviewStateType::Approved),
            (_, true, _) => Some(ReviewStateType::Comment),
            (_, _, true) => Some(ReviewStateType::RequestChanges),
            (false, false, false) => None,
        }
    }

    /// The verdict, which must have been given.
    ///
    /// No default. A `gea pr review` that quietly approved would be the worst possible default,
    /// and one that quietly commented would be a review nobody meant to leave.
    pub fn required(self) -> Result<ReviewStateType> {
        self.chosen().ok_or_else(|| {
            crate::cmd::support::usage(
                "say what the review is: -a/--approve, -c/--comment, or -r/--request-changes",
            )
        })
    }
}

/// Whether Gitea will reject this review without a body (or an inline comment).
///
/// A pending review too, measured on 28.4: `review requires a body or a comment`, even though
/// nobody but its author will read it before it is submitted.
pub(crate) fn needs_body(event: &ReviewStateType) -> bool {
    matches!(
        event,
        ReviewStateType::Comment | ReviewStateType::RequestChanges | ReviewStateType::Pending
    )
}

/// Text that must have words (a review body that needs one, a dismissal's reason), as `-b`,
/// `-F` or `-e` gave it: `Ok(Some)` with words, `Ok(None)` when none of them was given (to be
/// asked for). Empty from `-b` or `-F` (`flagged`) is a usage error naming the three ways to give
/// it; empty from the editor is "never mind", [`ErrorKind::Cancelled`](gitea_core::ErrorKind::Cancelled), as an emptied prompt is.
pub(crate) fn needed_words(
    read: Option<String>,
    flagged: bool,
    what: &str,
) -> Result<Option<String>> {
    match read {
        Some(text) if !text.trim().is_empty() => Ok(Some(text)),
        Some(_) if flagged => Err(gitea_core::error::usage(format!(
            "the {what} is empty; give it with -b/--body, -F/--body-file or -e/--editor"
        ))),
        Some(_) => Err(gitea_core::Error::new(gitea_core::error::ErrorKind::Cancelled)),
        None => Ok(None),
    }
}

/// Whether a body read through `body` was typed during this run, and so is kept if the review
/// is then refused: in an editor, or piped on stdin with `-F -`, which cannot be read again.
pub(crate) fn typed(body: &crate::cmd::support::BodyOpts) -> bool {
    body.editor || body.body_file.as_deref() == Some("-")
}

/// Whether `-b` or `-F` was given, which an editor session does not override.
pub(crate) fn flagged(body: &crate::cmd::support::BodyOpts) -> bool {
    body.body.is_some() || body.body_file.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;

    #[test]
    fn each_flag_maps_to_the_apis_event_value() {
        let v = |a, c, r| Verdict { approve: a, comment: c, request_changes: r };
        assert_eq!(v(true, false, false).chosen(), Some(ReviewStateType::Approved));
        assert_eq!(v(false, true, false).chosen(), Some(ReviewStateType::Comment));
        assert_eq!(v(false, false, true).chosen(), Some(ReviewStateType::RequestChanges));
        assert_eq!(v(false, false, false).chosen(), None);
    }

    /// Bug this prevents: approving a pull request nobody meant to approve is not a recoverable
    /// mistake — a merge may follow automatically.
    #[test]
    fn no_verdict_is_a_usage_error_naming_the_flags() {
        let e = Verdict::default().required().unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--approve"), "{e}");
    }

    /// Bug this prevents: sending an empty body for a `COMMENT` review and surfacing Gitea's 422
    /// instead of asking. Approval, by contrast, is legitimately wordless.
    #[test]
    fn only_a_comment_or_a_request_for_changes_needs_words() {
        assert!(!needs_body(&ReviewStateType::Approved));
        assert!(needs_body(&ReviewStateType::Comment));
        assert!(needs_body(&ReviewStateType::RequestChanges));
        assert!(needs_body(&ReviewStateType::Pending));
    }

    /// Bug this prevents: a body piped on stdin (`-F -`) lost to a refusal after it was read, as
    /// it cannot be read again. It counts as typed here, and is kept, as an editor's is.
    #[test]
    fn a_body_from_stdin_counts_as_typed() {
        let opts = |file: Option<&str>, editor: bool| crate::cmd::support::BodyOpts {
            body: None,
            body_file: file.map(str::to_owned),
            editor,
        };
        assert!(typed(&opts(Some("-"), false)));
        assert!(typed(&opts(None, true)));
        assert!(!typed(&opts(Some("notes.md"), false)));
        assert!(!typed(&opts(None, false)));
    }

    /// The bare form still reviews, a verb is a verb, and `--` makes a verb-named branch the
    /// pull request again.
    #[test]
    fn a_verb_is_a_subcommand_and_dash_dash_makes_it_a_branch() {
        let parse = |words: &[&str]| {
            let mut argv = vec!["gea", "pr", "review"];
            argv.extend_from_slice(words);
            crate::cli::Parsed::from_argv(
                &argv.iter().map(std::ffi::OsString::from).collect::<Vec<_>>(),
            )
            .unwrap_or_else(|_| panic!("{argv:?} parses"))
        };
        assert_eq!(parse(&["42", "-a"]).leaf_path(), "pr review");
        assert_eq!(parse(&["list", "42"]).leaf_path(), "pr review list");
        let branch = parse(&["-a", "--", "list"]);
        assert_eq!(branch.leaf_path(), "pr review");
        let crate::cli::Cmd::Porcelain(crate::cmd::Porcelain::Pr(pr)) = &branch.cli.command else {
            panic!("not pr");
        };
        let crate::cmd::pr::Cmd::Review(review) = &pr.command else { panic!("not review") };
        assert!(review.command.is_none());
        assert_eq!(review.create.pr.as_ref().map(|p| p.as_str()), Some("list"));
    }

    /// `gea pr review -- list` asks the server for the pull request of branch `list`.
    #[test]
    fn a_branch_named_like_a_verb_is_reviewed_after_dash_dash() {
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r/pulls",
            testing::one_page("[]"),
        );
        let fake = std::sync::Arc::new(fake);
        let e = testing::run_argv(
            &["pr", "review", "-R", "o/r", "-a", "--", "list"],
            fake.clone(),
            testing::checkout,
        )
        .unwrap_err();
        assert!(e.to_string().contains("list"), "{e}");
        assert!(testing::calls(&fake, "POST", "/api/v1/repos/o/r/pulls/0/reviews").is_empty());
    }
}
