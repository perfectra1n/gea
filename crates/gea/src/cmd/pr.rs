//! `gea pr` — pull requests, including AGit.
//!
//! The group people will type most, so its shape is worth stating plainly.
//!
//! **Every verb takes the same optional selector**, and every verb infers it from the branch you are
//! on when you leave it out. `gea pr merge`, `gea pr diff`, `gea pr checks` with no arguments, in a
//! checkout, are the commands this whole layer exists for. The selector accepts a number, a URL, or a
//! branch name; see [`common`], which owns the rule and its tests. `reply`, `resolve` and
//! `unresolve` keep the rule too: the comment they act on is a flag. See [`threads`].
//!
//! **AGit is here.** `gea pr create --agit` opens a pull request with no branch and no fork, by
//! pushing to `refs/for/<base>/<topic>`. That is a Gitea capability with no GitHub equivalent — not
//! a feature `gh` has not got round to, but one there is no API call for — and [`create`] documents
//! it at length because most users will never have met it.
//!
//! **Two Gitea shapes that surprise people**, both documented where they bite:
//!
//! * A **draft** is a `WIP:` title prefix, not a field. `--draft` and `gea pr ready` are title
//!   edits. See [`common`].
//! * A **merge style** is one enum value, not three booleans, and it has `fast-forward-only`, which
//!   `gh` lacks. `--merge`/`--rebase`/`--squash` are kept as aliases. See [`merge`].
//!
//! # Flag names that differ from `gh`
//!
//! The flags in [`crate::global`] are clap *globals*: propagated into every subcommand, and a
//! duplicate long or short name makes clap panic. So `-t/--title` is `--title` (the global
//! `--template` owns `-t`), `pr diff` uses the global `--color`, `pr checkout --force` is `-f`, and
//! `-L` is declared per command while `--limit` stays global. Each one says so in its own help.

pub mod backport;
pub mod checkout;
pub mod checks;
pub mod clean;
pub mod cleanup;
pub mod common;
pub mod create;
pub mod delete;
pub mod diff;
pub mod files;
pub mod list;
pub mod local;
pub mod merge;
pub mod pin;
pub mod review;
pub mod reviewers;
pub mod state;
pub mod threads;
pub mod update;
pub mod view;

use clap::{Args as ClapArgs, Subcommand};
use gitea_core::Result;

use crate::cmd::issue::attachment;
use crate::cmd::support::{Emit, FieldTable, Prepared, in_runtime};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Create a pull request, with a branch or over AGit
    Create(create::Args),
    /// List pull requests
    List(list::Args),
    /// Show one pull request
    View(view::Args),
    /// Check out a pull request locally, fork or AGit included
    Checkout(checkout::Args),
    /// Show a pull request's diff
    Diff(diff::Args),
    /// Merge a pull request
    Merge(merge::Args),
    /// Close one or more pull requests without merging
    Close(state::CloseArgs),
    /// Reopen one or more closed pull requests
    Reopen(state::ReopenArgs),
    /// Take a pull request out of draft
    Ready(state::ReadyArgs),
    /// Review a pull request, or list, view, submit, delete or dismiss its reviews
    #[command(long_about = review::LONG_ABOUT)]
    // Boxed: writing a review takes the most flags of any `pr` verb, and clippy's
    // `large_enum_variant` measures the whole command tree by its largest leaf.
    Review(Box<review::Args>),
    /// Comment on a pull request
    Comment(state::CommentArgs),
    /// Change a pull request's title, body, base or metadata
    // Boxed: the edit fields it shares with `issue edit` make it one of the largest leaves, and
    // clippy's `large_enum_variant` measures the whole command tree by its largest one.
    Edit(Box<state::EditArgs>),
    /// State, mergeability and checks, at a glance
    #[command(long_about = checks::STATUS_LONG_ABOUT)]
    Status(checks::StatusArgs),
    /// CI checks (exit code 8 while pending)
    #[command(long_about = checks::LONG_ABOUT)]
    Checks(checks::Args),
    /// Files a pull request changes
    Files(files::Args),
    /// Inline review threads, and whether each is resolved
    Threads(threads::ThreadsArgs),
    /// Reply to an inline review comment
    Reply(threads::ReplyArgs),
    /// Resolve inline review threads
    Resolve(threads::ResolveArgs),
    /// Reopen resolved inline review threads
    Unresolve(threads::UnresolveArgs),
    /// Lock the conversation on a pull request, so only collaborators can comment
    Lock(state::LockArgs),
    /// Unlock the conversation on a pull request
    Unlock(state::UnlockArgs),
    /// Show what happened on a pull request, in order: comments, reviews, pushes, references
    Timeline(state::TimelineArgs),
    /// Bring a pull request's head up to date with its base
    UpdateBranch(update::Args),
    /// Delete a merged or closed pull request's branches
    Clean(clean::Args),
    /// Cherry-pick a merged pull request onto other branches
    Backport(backport::Args),
    /// Pin a pull request to the top of the repository's list
    Pin(pin::PinArgs),
    /// Unpin a pull request
    Unpin(pin::UnpinArgs),
    /// Delete pull requests permanently (the branches stay)
    Delete(delete::DeleteArgs),
    /// Files attached to a pull request or to one of its comments
    #[command(subcommand)]
    Attachment(attachment::AttachmentCmd<AttachmentTarget>),
}

/// The pull request an attachment leaf acts on. Required, not inferred from the branch: the
/// leaves take names and files after it, and an optional positional cannot come first.
#[derive(Debug, ClapArgs)]
pub struct AttachmentTarget {
    /// Pull request number, URL, or branch
    #[arg(value_name = "PR")]
    pub pr: crate::args::PrSelector,
}

impl Cmd {
    /// What the verb's `--json` selects from, answered before anything is built.
    fn fields(&self) -> FieldTable {
        use gitea_client::fields;
        match self {
            Self::List(a) if a.local => FieldTable::Local(local::FIELDS),
            Self::Backport(_) | Self::Pin(_) | Self::Unpin(_) | Self::Delete(_) => {
                FieldTable::Model(fields::FIELDS_PULL_REQUEST)
            }
            Self::Create(_) | Self::List(_) | Self::View(_) | Self::Edit(_) | Self::Status(_) => {
                FieldTable::Model(fields::FIELDS_PULL_REQUEST)
            }
            Self::Comment(_) => FieldTable::Model(fields::FIELDS_COMMENT),
            Self::Lock(_) | Self::Unlock(_) => FieldTable::Model(fields::FIELDS_ISSUE),
            Self::Timeline(_) => FieldTable::Model(fields::FIELDS_TIMELINE_COMMENT),
            Self::Attachment(_) => FieldTable::Model(fields::FIELDS_ATTACHMENT),
            Self::Review(a) => a.fields(),
            Self::Checks(_) => FieldTable::Model(fields::FIELDS_COMBINED_STATUS),
            Self::Files(_) => FieldTable::Model(fields::FIELDS_CHANGED_FILE),
            Self::Threads(_) | Self::Reply(_) => {
                FieldTable::Model(fields::FIELDS_PULL_REVIEW_COMMENT)
            }
            // Notes on stderr, or (`diff`) the diff itself: these have never read the output
            // flags.
            Self::Checkout(_)
            | Self::Diff(_)
            | Self::Merge(_)
            | Self::Close(_)
            | Self::Reopen(_)
            | Self::Ready(_)
            | Self::Resolve(_)
            | Self::Unresolve(_)
            | Self::UpdateBranch(_)
            | Self::Clean(_) => FieldTable::Ignored,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    // The checks below read only the command line, and run before the runtime exists.
    match &args.command {
        Cmd::Create(a) => {
            create::validate(a)?;
            in_runtime(globals, emit, async |rt, out| create::run(rt, globals, a, out).await)
        }
        Cmd::List(a) => {
            a.check(globals)?;
            in_runtime(globals, emit, async |rt, out| list::run(rt, globals, a, out).await)
        }
        Cmd::View(a) => {
            in_runtime(globals, emit, async |rt, out| view::run(rt, globals, a, out).await)
        }
        Cmd::Checkout(a) => {
            in_runtime(globals, emit, async |rt, _| checkout::run(rt, globals, a).await)
        }
        Cmd::Diff(a) => {
            in_runtime(globals, emit, async |rt, out| diff::run(rt, globals, a, out).await)
        }
        Cmd::Merge(a) => {
            let requested = merge::Requested::check(a, globals)?;
            in_runtime(globals, emit, async |rt, _| merge::run(rt, globals, a, requested).await)
        }
        Cmd::Close(a) => {
            in_runtime(globals, emit, async |rt, _| state::run_close(rt, globals, a).await)
        }
        Cmd::Reopen(a) => {
            in_runtime(globals, emit, async |rt, _| state::run_reopen(rt, globals, a).await)
        }
        Cmd::Ready(a) => {
            in_runtime(globals, emit, async |rt, _| state::run_ready(rt, globals, a).await)
        }
        Cmd::Review(a) => review::run(globals, a, emit),
        Cmd::Lock(a) => in_runtime(globals, emit, async |rt, out| {
            let change = crate::cmd::issue::lock::Change::Lock(a.reason.reason.as_ref());
            state::run_lock(rt, globals, a.pr.as_ref(), change, out).await
        }),
        Cmd::Unlock(a) => in_runtime(globals, emit, async |rt, out| {
            let change = crate::cmd::issue::lock::Change::Unlock;
            state::run_lock(rt, globals, a.pr.as_ref(), change, out).await
        }),
        Cmd::Timeline(a) => in_runtime(globals, emit, async |rt, out| {
            state::run_timeline(rt, globals, a, out).await
        }),
        Cmd::Comment(a) => {
            in_runtime(globals, emit, async |rt, out| state::run_comment(rt, globals, a, out).await)
        }
        Cmd::Attachment(a) => {
            a.action().validate()?;
            in_runtime(globals, emit, async |rt, out| {
                state::run_attachment(rt, globals, a, out).await
            })
        }
        Cmd::Edit(a) => {
            let sets = state::EditSets::check(a)?;
            in_runtime(globals, emit, async |rt, out| {
                state::run_edit(rt, globals, a, sets, out).await
            })
        }
        Cmd::Status(a) => {
            in_runtime(globals, emit, async |rt, out| checks::run_status(rt, globals, a, out).await)
        }
        Cmd::Checks(a) => {
            in_runtime(globals, emit, async |rt, out| checks::run(rt, globals, a, out).await)
        }
        Cmd::Files(a) => {
            in_runtime(globals, emit, async |rt, out| files::run(rt, globals, a, out).await)
        }
        Cmd::Threads(a) => in_runtime(globals, emit, async |rt, out| {
            threads::run_threads(rt, globals, a, out).await
        }),
        Cmd::Reply(a) => {
            let target = threads::reply_target(a, globals)?;
            in_runtime(globals, emit, async |rt, out| {
                threads::run_reply(rt, globals, a, target, out).await
            })
        }
        Cmd::Resolve(a) => {
            let targets = threads::targets(a.pr.as_deref(), &a.comments, "--comment", globals)?;
            in_runtime(globals, emit, async |rt, _| {
                threads::run_resolve(rt, globals, targets, true).await
            })
        }
        Cmd::Unresolve(a) => {
            let a = &a.inner;
            let targets = threads::targets(a.pr.as_deref(), &a.comments, "--comment", globals)?;
            in_runtime(globals, emit, async |rt, _| {
                threads::run_resolve(rt, globals, targets, false).await
            })
        }
        Cmd::UpdateBranch(a) => {
            in_runtime(globals, emit, async |rt, _| update::run(rt, globals, a).await)
        }
        Cmd::Backport(a) => {
            a.check()?;
            in_runtime(globals, emit, async |rt, out| backport::run(rt, globals, a, out).await)
        }
        Cmd::Clean(a) => in_runtime(globals, emit, async |rt, _| clean::run(rt, globals, a).await),
        Cmd::Pin(a) => {
            crate::cmd::conversation::check_position(a.position)?;
            in_runtime(globals, emit, async |rt, out| pin::run_pin(rt, globals, a, out).await)
        }
        Cmd::Unpin(a) => {
            in_runtime(globals, emit, async |rt, out| pin::run_unpin(rt, globals, a, out).await)
        }
        Cmd::Delete(a) => {
            in_runtime(globals, emit, async |rt, out| delete::run(rt, globals, a, out).await)
        }
    }
}

#[cfg(test)]
mod editor_help {
    use clap::CommandFactory;

    use crate::cli::Cli;

    fn editor_help(leaf: &str) -> String {
        let root = Cli::command();
        let pr = root.find_subcommand("pr").expect("pr");
        let cmd = pr.find_subcommand(leaf).unwrap_or_else(|| panic!("pr {leaf}"));
        let arg = cmd.get_arguments().find(|a| a.get_id() == "editor").expect("-e");
        arg.get_help().map(ToString::to_string).unwrap_or_default()
    }

    /// Bug this prevents: `pr comment -e` (and `review -e`, `reply -e`) saying the editor's first
    /// line becomes a title these commands do not have; the whole buffer is their body.
    #[test]
    fn e_says_what_the_buffer_becomes() {
        for leaf in ["comment", "review", "reply"] {
            assert_eq!(editor_help(leaf), crate::cmd::support::WHOLE_BUFFER_HELP, "pr {leaf}");
        }
        for leaf in ["create", "edit"] {
            assert!(editor_help(leaf).contains("first line becomes the title"), "pr {leaf}");
        }
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const PR: &str = r#"{"id":50,"number":5,"title":"Add the thing","body":"Why it matters.","state":"open","merged":false,"mergeable":true,"comments":2,"review_comments":1,"changed_files":2,"additions":3,"deletions":1,"user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc0000000000000000000000000000000000000","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"},"clone_url":"https://forge.test/o/r.git"}},"base":{"ref":"main","label":"main","sha":"def","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"},"clone_url":"https://forge.test/o/r.git"}}}"#;
    const EMPTY_PR: &str = r#"{"id":60,"number":6,"title":"Nothing yet","state":"open","merged":false,"html_url":"https://forge.test/o/r/pulls/6","head":{"ref":"empty","label":"empty","sha":"abd"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
    const STATUS: &str = r#"{"state":"success","sha":"abc0000000000000000000000000000000000000","total_count":1,"statuses":[{"id":1,"context":"ci/build","status":"success","description":"passed","target_url":"https://ci.test/1"}]}"#;
    const FILES: &str = r#"[{"filename":"src/a.rs","status":"modified","additions":2,"deletions":1},{"filename":"README.md","status":"added","additions":1,"deletions":0}]"#;
    const REVIEWS: &str = r#"[{"id":9,"state":"COMMENT","comments_count":1}]"#;
    const REVIEW_COMMENTS: &str = r#"[{"id":123,"pull_request_review_id":9,"path":"src/a.rs","position":1,"original_position":0,"body":"Rename this?","user":{"login":"bob"},"html_url":"https://forge.test/o/r/pulls/5#issuecomment-123"}]"#;
    const COMMENT: &str = r#"{"id":77,"body":"hi","user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5#issuecomment-77"}"#;
    const REVIEW: &str = r#"{"id":10,"state":"APPROVED","body":"","user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5#pullrequestreview-10"}"#;
    const REPLY: &str = r#"{"id":124,"pull_request_review_id":9,"path":"src/a.rs","body":"done","user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5#issuecomment-124"}"#;
    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-old\n+new\n";

    fn fake() -> Arc<gitea_core::http::FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls", t::one_page(&format!("[{PR}]")));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/pulls", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5", Canned::json(200, PR));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/6", Canned::json(200, EMPTY_PR));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/pulls/5", Canned::json(201, PR));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/issues/5/comments",
            t::one_page(&format!("[{COMMENT}]")),
        );
        let fake =
            t::on(fake, "POST", "/api/v1/repos/o/r/issues/5/comments", Canned::json(201, COMMENT));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/commits/abc0000000000000000000000000000000000000/status",
            Canned::json(200, STATUS),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5/files", t::one_page(FILES));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/6/files", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5/reviews", t::one_page(REVIEWS));
        let fake = t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/git/refs/pull/5/head",
            Canned::json(200, r#"[{"ref":"refs/pull/5/head","object":{"sha":"abc"}}]"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/6/reviews", t::one_page("[]"));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/5/reviews/9/comments",
            Canned::json(200, REVIEW_COMMENTS),
        );
        let fake =
            t::on(fake, "POST", "/api/v1/repos/o/r/pulls/5/reviews", Canned::json(200, REVIEW));
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/o/r/pulls/5/comments/123/replies",
            Canned::json(201, REPLY),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5.diff", Canned::text(200, DIFF));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/pulls", Canned::json(201, PR));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/pulls/comments/123/resolve", t::empty());
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/pulls/5/update", t::empty());
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/branches/main",
            Canned::json(200, r#"{"name":"main","enable_status_check":true}"#),
        );
        Arc::new(fake)
    }

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf
    /// that prints on stdout; and that the leaves which print nothing there still print nothing.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let runs: &[&[&str]] = &[
            &["pr", "list"],
            &["pr", "list", "--json", "number,title"],
            &["pr", "list", "--jq", ".[].number"],
            &["pr", "list", "--json"],
            &["pr", "list", "-R", "o/empty"],
            &["pr", "list", "-R", "o/empty", "--json", "number"],
            &["pr", "list", "--local"],
            &["pr", "list", "--local", "--json", "branch,number"],
            &["pr", "view", "5"],
            &["pr", "view", "5", "-c"],
            &["pr", "view", "5", "--json", "number,state"],
            &["pr", "view", "5", "--jq", ".title"],
            &["pr", "view", "5", "--json"],
            &["pr", "status", "5"],
            &["pr", "status", "5", "--json", "state"],
            &["pr", "status", "5", "--jq", ".mergeable"],
            &["pr", "status", "5", "--json"],
            &["pr", "checks", "5"],
            &["pr", "checks", "5", "--json", "state,sha"],
            &["pr", "checks", "5", "--jq", ".statuses[].context"],
            &["pr", "checks", "5", "--json"],
            &["pr", "checks", "5", "--required"],
            &["pr", "checks", "5", "--required", "--json", "state"],
            &["pr", "files", "5"],
            &["pr", "files", "5", "--json", "filename,additions"],
            &["pr", "files", "5", "--jq", ".[].filename"],
            &["pr", "files", "5", "--json"],
            &["pr", "files", "6"],
            &["pr", "files", "6", "--json", "filename"],
            &["pr", "threads", "5"],
            &["pr", "threads", "5", "--json", "id,body"],
            &["pr", "threads", "5", "--jq", ".[].path"],
            &["pr", "threads", "5", "--json"],
            &["pr", "threads", "6"],
            &["pr", "threads", "6", "--json", "id"],
            &["pr", "diff", "5"],
            &["pr", "diff", "5", "--name-only"],
            &["pr", "diff", "5", "--name-status"],
            &["pr", "diff", "5", "--stat"],
            &["pr", "diff", "5", "--path", "nothing/"],
            &["pr", "diff", "5", "--json"],
            &["pr", "comment", "5", "-b", "hi"],
            &["pr", "comment", "5", "-b", "hi", "--json", "id"],
            &["pr", "comment", "5", "-b", "hi", "--jq", ".html_url"],
            &["pr", "comment", "5", "--json"],
            &["pr", "edit", "5", "--title", "Add the thing"],
            &["pr", "edit", "5", "--title", "Add the thing", "--json", "number"],
            &["pr", "edit", "5", "--title", "Add the thing", "--jq", ".state"],
            &["pr", "edit", "5", "--json"],
            &["pr", "review", "5", "--approve"],
            &["pr", "review", "5", "--approve", "--json", "id,state"],
            &["pr", "review", "5", "--approve", "--jq", ".state"],
            &["pr", "review", "5", "--json"],
            &["pr", "reply", "5", "--to", "123", "-b", "done"],
            &["pr", "reply", "5", "--to", "123", "-b", "done", "--json", "id"],
            &["pr", "reply", "5", "--to", "123", "-b", "done", "--jq", ".body"],
            &["pr", "reply", "5", "--json"],
            &["pr", "create", "--title", "Add the thing", "-b", "Why.", "-B", "main"],
            &["pr", "create", "--title", "t", "-b", "b", "-B", "main", "--json", "number"],
            &["pr", "create", "--title", "t", "-b", "b", "-B", "main", "--jq", ".html_url"],
            &["pr", "create", "--json"],
            &["pr", "close", "5"],
            &["pr", "close", "5", "--json"],
            &["pr", "ready", "5"],
            &["pr", "resolve", "5", "--comment", "123"],
            &["pr", "update-branch", "5"],
        ];
        insta::assert_snapshot!(t::output_report(runs, &fake(), t::checkout));
    }

    /// Bug this prevents: a lone carriage return in a diff or a patch turned into `^M` on its
    /// way into a pipe, so `gea pr diff 5 --patch | git am` applied a different change. Only a
    /// terminal shows it as `^M`; a pipe or a file keeps it, as before.
    #[test]
    fn a_lone_carriage_return_reaches_a_pipe_as_it_is() {
        let body =
            "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\rline\x1b]0;t\x07\n";
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls/5", Canned::json(200, PR));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5.diff", Canned::text(200, body));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5.patch", Canned::text(200, body));
        let fake = Arc::new(fake);
        for argv in [&["pr", "diff", "5"][..], &["pr", "diff", "5", "--patch"]] {
            let (result, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            result.unwrap();
            assert!(out.contains("+new\rline^[]0;t^G\n"), "{argv:?}: {out:?}");
        }
    }

    /// Bug this prevents: `pr diff --name-only --allow-escape-sequences` defanging the names
    /// anyway, because the line went through the human-view filter the flag is there to opt
    /// out of. Without the flag a name is still shown in caret notation.
    #[test]
    fn name_only_honours_allow_escape_sequences() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5", Canned::json(200, PR));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/5/files",
            t::one_page(r#"[{"filename":"a\u001b]0;x\u0007b","status":"modified"}]"#),
        );
        let fake = Arc::new(fake);
        let run = |argv: &[&str]| {
            let (result, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            result.unwrap();
            out
        };
        let argv = ["pr", "diff", "5", "--name-only"];
        assert_eq!(run(&argv), "a^[]0;x^Gb\n");
        assert_eq!(run(&[&argv[..], &["--allow-escape-sequences"]].concat()), "a\x1b]0;x\x07b\n");
    }

    /// Bug this prevents: `gea pr diff --name-only` for a pull request that changes no file
    /// leaving an earlier run's names in `--output`'s file, read by a script as this one's.
    #[test]
    fn diff_name_only_with_no_files_replaces_an_old_output_file() {
        let argv = ["pr", "diff", "6", "--name-only"];
        assert_eq!(t::saved_over_stale(&argv, &fake(), t::checkout), "");
    }

    /// Bug this prevents: `pr comment -e` (and `review -e`, `reply -e`) sending the editor buffer
    /// without its first line, which was split off as a title none of them has.
    #[test]
    fn a_body_only_editor_buffer_is_sent_whole() {
        let written = "First line\nsecond line\n";
        for (argv, method, path, field) in [
            (
                &["pr", "comment", "5", "-e"][..],
                "POST",
                "/api/v1/repos/o/r/issues/5/comments",
                "body",
            ),
            (
                &["pr", "review", "5", "--comment", "-e"],
                "POST",
                "/api/v1/repos/o/r/pulls/5/reviews",
                "body",
            ),
            (
                &["pr", "reply", "5", "--to", "123", "-e"],
                "POST",
                "/api/v1/repos/o/r/pulls/5/comments/123/replies",
                "body",
            ),
        ] {
            let fake = fake();
            crate::runtime::testing::configure("editor", "printf 'First line\\nsecond line\\n' >");
            t::run_argv(argv, Arc::clone(&fake), t::checkout)
                .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(t::body(&fake, method, path)[field], written, "{argv:?}");
        }
    }

    /// Bug this prevents: `pr edit -e` opening on the body alone and then taking the body's first
    /// line for the new title. The buffer holds the title and the body, as `issue edit -e`'s does.
    #[test]
    fn pr_edit_opens_the_editor_on_the_title_and_the_body() {
        let fake = fake();
        crate::runtime::testing::configure("editor", "sed -i -e '1s/^/edited /'");
        t::run_argv(&["pr", "edit", "5", "-e"], Arc::clone(&fake), t::checkout).unwrap();
        let sent = t::body(&fake, "PATCH", "/api/v1/repos/o/r/pulls/5");
        assert_eq!(sent["title"], "edited Add the thing");
        assert_eq!(sent["body"], "Why it matters.");
    }

    /// Bug this prevents: `pr edit -e --title X` dropping the title edited in the editor for the
    /// flag's. The flag only seeds the buffer's first line; what the editor leaves there is the
    /// title.
    #[test]
    fn pr_edit_takes_the_title_edited_in_the_editor_over_the_flag() {
        let fake = fake();
        crate::runtime::testing::configure("editor", "sed -i -e '1s/^/edited /'");
        t::run_argv(
            &["pr", "edit", "5", "-e", "--title", "Seeded"],
            Arc::clone(&fake),
            t::checkout,
        )
        .unwrap();
        let sent = t::body(&fake, "PATCH", "/api/v1/repos/o/r/pulls/5");
        assert_eq!(sent["title"], "edited Seeded");
        assert_eq!(sent["body"], "Why it matters.");
    }

    /// Bug this prevents: `pr edit -e` keeping the description the editor buffer no longer
    /// holds. Deleting the body in the editor clears it, as `issue edit -e` does.
    #[test]
    fn pr_edit_clears_the_body_deleted_in_the_editor() {
        let fake = fake();
        crate::runtime::testing::configure("editor", "sed -i -e '2,$d'");
        t::run_argv(&["pr", "edit", "5", "-e"], Arc::clone(&fake), t::checkout).unwrap();
        let sent = t::body(&fake, "PATCH", "/api/v1/repos/o/r/pulls/5");
        assert_eq!(sent["title"], "Add the thing");
        assert_eq!(sent["body"], "");
    }

    /// Bug this prevents: `pr edit -e` with the buffer emptied, or its title line blanked,
    /// renaming the pull request to `""` or sending an edit nobody wrote. It is refused as a usage
    /// error, in `issue edit -e`'s words, and nothing is sent.
    #[test]
    fn pr_edit_refuses_an_editor_buffer_without_a_title() {
        for (editor, what) in
            [(": >", "an empty buffer"), ("sed -i -e '1s/.*//'", "an empty title line")]
        {
            let fake = fake();
            crate::runtime::testing::configure("editor", editor);
            let e = t::run_argv(&["pr", "edit", "5", "-e"], Arc::clone(&fake), t::checkout)
                .expect_err(what);
            assert_eq!(e.exit_code(), 2, "{what}: {e}");
            assert!(
                e.to_string().contains("the first line of the editor buffer is the title"),
                "{what}: {e}"
            );
            let sent: Vec<_> =
                t::requests(&fake).into_iter().filter(|r| !r.starts_with("GET ")).collect();
            assert!(sent.is_empty(), "{what}: {sent:?}");
        }
    }

    /// Bug this prevents: the human view landing on stdout when `--output` named a file, so
    /// `--output` worked only for `--json`. Each leaf writes the file exactly what it would
    /// have printed.
    #[test]
    fn the_human_view_honours_output() {
        let fake = fake();
        let runs: &[&[&str]] = &[
            &["pr", "list"],
            &["pr", "view", "5", "-c"],
            &["pr", "status", "5"],
            &["pr", "checks", "5"],
            &["pr", "files", "5"],
            &["pr", "threads", "5"],
            &["pr", "diff", "5"],
            // One line per file, each its own write: all of them must survive.
            &["pr", "diff", "5", "--name-only"],
            &["pr", "comment", "5", "-b", "hi"],
            &["pr", "edit", "5", "--title", "Add the thing"],
            &["pr", "reply", "5", "--to", "123", "-b", "done"],
            &["pr", "create", "--title", "Add the thing", "-b", "Why.", "-B", "main"],
        ];
        for argv in runs {
            let (printed, saved) = t::printed_and_saved(argv, &fake, t::checkout);
            assert!(!printed.is_empty(), "{argv:?} printed nothing to compare");
            assert_eq!(saved, printed, "{argv:?}");
        }
    }
}
