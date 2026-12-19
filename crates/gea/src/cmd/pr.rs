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

pub mod checkout;
pub mod checks;
pub mod common;
pub mod create;
pub mod diff;
pub mod files;
pub mod list;
pub mod merge;
pub mod review;
pub mod state;
pub mod threads;
pub mod view;

use clap::{Args as ClapArgs, Subcommand};
use gitea_core::Result;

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
    /// Close a pull request without merging
    Close(state::CloseArgs),
    /// Reopen a closed pull request
    Reopen(state::ReopenArgs),
    /// Take a pull request out of draft
    Ready(state::ReadyArgs),
    /// Approve, comment on, or request changes to a pull request
    Review(review::Args),
    /// Comment on a pull request
    Comment(state::CommentArgs),
    /// Change a pull request's title, body, base or metadata
    Edit(state::EditArgs),
    /// State, mergeability and checks, at a glance
    Status(checks::StatusArgs),
    /// CI checks (exit code 8 while pending)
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
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    match &args.command {
        Cmd::Create(a) => create::run(globals, a),
        Cmd::List(a) => list::run(globals, a),
        Cmd::View(a) => view::run(globals, a),
        Cmd::Checkout(a) => checkout::run(globals, a),
        Cmd::Diff(a) => diff::run(globals, a),
        Cmd::Merge(a) => merge::run(globals, a),
        Cmd::Close(a) => state::run_close(globals, a),
        Cmd::Reopen(a) => state::run_reopen(globals, a),
        Cmd::Ready(a) => state::run_ready(globals, a),
        Cmd::Review(a) => review::run(globals, a),
        Cmd::Comment(a) => state::run_comment(globals, a),
        Cmd::Edit(a) => state::run_edit(globals, a),
        Cmd::Status(a) => checks::run_status(globals, a),
        Cmd::Checks(a) => checks::run(globals, a),
        Cmd::Files(a) => files::run(globals, a),
        Cmd::Threads(a) => threads::run_threads(globals, a),
        Cmd::Reply(a) => threads::run_reply(globals, a),
        Cmd::Resolve(a) => threads::run_resolve(globals, a),
        Cmd::Unresolve(a) => threads::run_unresolve(globals, a),
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use gitea_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const PR: &str = r#"{"id":50,"number":5,"title":"Add the thing","body":"Why it matters.","state":"open","merged":false,"mergeable":true,"comments":2,"review_comments":1,"changed_files":2,"additions":3,"deletions":1,"user":{"login":"alice"},"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"},"clone_url":"https://forge.test/o/r.git"}},"base":{"ref":"main","label":"main","sha":"def","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"},"clone_url":"https://forge.test/o/r.git"}}}"#;
    const EMPTY_PR: &str = r#"{"id":60,"number":6,"title":"Nothing yet","state":"open","merged":false,"html_url":"https://forge.test/o/r/pulls/6","head":{"ref":"empty","label":"empty","sha":"abd"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
    const STATUS: &str = r#"{"state":"success","sha":"abc","total_count":1,"statuses":[{"id":1,"context":"ci/build","status":"success","description":"passed","target_url":"https://ci.test/1"}]}"#;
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
        let fake =
            t::on(fake, "GET", "/api/v1/repos/o/r/commits/abc/status", Canned::json(200, STATUS));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5/files", t::one_page(FILES));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/6/files", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/5/reviews", t::one_page(REVIEWS));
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
        ];
        insta::assert_snapshot!(t::output_report(runs, &fake(), t::checkout));
    }
}
