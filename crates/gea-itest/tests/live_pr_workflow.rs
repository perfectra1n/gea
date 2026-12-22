//! The pull-request workflow verbs, against a real Gitea: reviews after they are written, and the
//! commands that move a pull request along.
//!
//! What a fixture cannot tell: that a pending review is visible to its author and nobody else,
//! that `submit` turns that same review (same id) into a verdict, that a dismissal moves only the
//! `dismissed` flag, and where Gitea files a comment written on a line of the diff.

use std::path::{Path, PathBuf};

use gea_itest::{Instance, ScopedUser, TestRepo, commit_and_push, cover, instance_or_skip};

// ---------------------------------------------------------------------------------- the fixtures

/// A scratch directory that cleans up after itself.
///
/// Copied rather than shared, as `live_pulls.rs` explains: one file per group.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let d = std::env::temp_dir()
            .join(format!("gea-itest-pr-workflow-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        Self(d)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Clone `repo`, put `file` on a new `branch` off `main`, push it, and open a pull request over
/// the API (a test of reviews must fail when reviews break, not when creation does).
fn open_pull_request(repo: &TestRepo<'_>, dir: &Path, branch: &str, file: &str) -> i64 {
    repo.clone_to(dir);
    commit_and_push(dir, branch, file, "first line\n", &format!("add {file}"));
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(&format!(r#"{{"title":"{branch}","head":"{branch}","base":"main","body":"seed"}}"#)),
    );
    assert_eq!(code, 201, "could not open a pull request from {branch}: {body}");
    let pr: serde_json::Value = serde_json::from_str(&body).expect("a pull request");
    pr["number"].as_i64().expect("a pull request number")
}

/// A second account with write access to `repo`: Gitea refuses an approval of your own pull
/// request, so a review to dismiss has to come from somebody else.
fn collaborator(inst: &Instance, repo: &TestRepo<'_>, prefix: &str) -> ScopedUser {
    let user = inst
        .scoped_user(prefix, &["write:repository", "read:user"])
        .unwrap_or_else(|e| panic!("could not mint a second account for {prefix}: {e}"));
    let (code, body) =
        repo.api("PUT", &format!("collaborators/{}", user.name), Some(r#"{"permission":"write"}"#));
    assert!((200..300).contains(&code), "could not add {}: HTTP {code}: {body}", user.name);
    user
}

/// One review, straight from the server.
fn review(repo: &TestRepo<'_>, index: i64, id: i64) -> serde_json::Value {
    let (code, body) = repo.api("GET", &format!("pulls/{index}/reviews/{id}"), None);
    assert_eq!(code, 200, "reading review {id} on #{index}: {body}");
    serde_json::from_str(&body).expect("a review")
}

// ----------------------------------------------------------------------------- review lifecycle

/// A pending review is started with an inline comment, listed as PENDING, viewed with its
/// comment, and submitted as a comment, keeping its id.
#[test]
fn a_pending_review_is_started_listed_viewed_and_submitted() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr review", "pr review list", "pr review view", "pr review submit"],
        hits: ["repoCreatePullReview", "repoListPullReviews", "repoGetPullReview",
               "repoGetPullReviewComments", "repoSubmitPullReview"],
    );
    let repo = TestRepo::create_initialized(inst, "pr-pending");
    let scratch = Scratch::new("pending");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt");
    let (n, slug) = (index.to_string(), repo.slug());

    inst.gea(["pr", "review", &n, "--pending", "--line", "f.txt:1=nit", "-R", &slug])
        .assert_ok("gea pr review --pending");

    let listed = inst.gea(["pr", "review", "list", &n, "--json", "id,state", "-R", &slug]);
    listed.assert_ok("gea pr review list");
    let rows = listed.json();
    let rows = rows.as_array().expect("an array of reviews");
    assert_eq!(rows.len(), 1, "{}", listed.stdout);
    assert_eq!(rows[0]["state"], "PENDING", "{}", listed.stdout);
    let id = rows[0]["id"].as_i64().expect("a review id").to_string();

    inst.gea(["pr", "review", "view", &n, "--review", &id, "-R", &slug])
        .assert_ok("gea pr review view")
        .assert_says("f.txt:1")
        .assert_says("nit");

    inst.gea(["pr", "review", "submit", &n, "-c", "-b", "done", "-R", &slug])
        .assert_ok("gea pr review submit, finding the pending review by itself");
    let after = review(&repo, index, id.parse().expect("an id"));
    assert_eq!(after["state"], "COMMENT", "the same review became a comment: {after}");
    assert_eq!(after["body"], "done", "{after}");
}

/// A draft is neither published by a verdict nor wiped by a second `--pending`, and approving a
/// draft written before a push asks first. Gitea 28.4 folds any review into the author's pending
/// one and replaces its body, and submits against the head as it is then.
#[test]
fn a_pending_draft_is_kept_until_it_is_submitted_on_purpose() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr review", "pr review submit"],
        hits: ["repoCreatePullReview", "repoListPullReviews", "repoSubmitPullReview"],
    );
    let repo = TestRepo::create_initialized(inst, "pr-draft");
    let scratch = Scratch::new("draft");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt");
    let (n, slug) = (index.to_string(), repo.slug());
    let reviewer = collaborator(inst, &repo, "wsdraft");
    let gea = |words: &[&str]| {
        let mut argv = words.to_vec();
        argv.extend(["-R", &slug]);
        inst.gea_as(&reviewer.token, argv)
    };

    let started = gea(&[
        "pr",
        "review",
        &n,
        "--pending",
        "-b",
        "first pass",
        "--line",
        "f.txt:1=nit",
        "--json",
        "id",
    ]);
    started.assert_ok("a pending review");
    let id = started.json()["id"].as_i64().expect("a review id");
    gea(&["pr", "review", &n, "--pending", "--line", "f.txt:1=and another"])
        .assert_ok("a second pending call, with no body");
    let draft = review(&repo, index, id);
    assert_eq!(draft["state"], "PENDING", "{draft}");
    assert_eq!(draft["body"], "first pass", "the second call kept the body: {draft}");

    gea(&["pr", "review", &n, "-a"])
        .assert_code(2, "an approval while the draft is pending")
        .assert_says("pending review");
    let draft = review(&repo, index, id);
    assert_eq!(draft["state"], "PENDING", "the draft was not published: {draft}");

    // The author's own draft: an inline comment, and no body.
    let author = |words: &[&str]| {
        let mut argv = words.to_vec();
        argv.extend(["-R", &slug]);
        inst.gea(argv)
    };
    let own = author(&["pr", "review", &n, "--pending", "--line", "f.txt:1=mine", "--json", "id"]);
    own.assert_ok("the author's body-less pending review");
    let own = own.json()["id"].as_i64().expect("a review id");

    commit_and_push(scratch.path(), "feature", "f.txt", "first line\nsecond\n", "push after");
    let pushed = gea_itest::git(scratch.path(), &["rev-parse", "HEAD"]).trim().to_owned();
    // Gitea moves refs/pull/N/head after the push, asynchronously: wait for it (bounded), so
    // what follows sees the new head.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let (code, body) = repo.api("GET", &format!("git/refs/pull/{index}/head"), None);
        if code == 200 && body.contains(&pushed) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "refs/pull/{index}/head never reached {pushed}: {body}"
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    }

    // Moving a body-less draft with comments needs no body: Gitea counts the draft's own
    // comments as its words (28.4's SubmitReview, an existing pending review).
    author(&["pr", "review", &n, "--pending", "--commit", &pushed, "--yes"])
        .assert_ok("moving the author's draft to the new head, with no body");
    let moved = review(&repo, index, own);
    assert_eq!(moved["state"], "PENDING", "{moved}");
    assert_eq!(moved["commit_id"], pushed.as_str(), "{moved}");

    gea(&["pr", "review", "submit", &n, "-a"])
        .assert_code(2, "approving a draft of an older head, unconfirmed")
        .assert_says("--yes");
    gea(&["pr", "review", "submit", &n, "-a", "--yes"]).assert_ok("approving it, confirmed");
    let done = review(&repo, index, id);
    assert_eq!(done["state"], "APPROVED", "{done}");
    assert_eq!(done["body"], "first pass", "submit kept the draft's body: {done}");

    // A token that cannot read the user (`GET /user` needs read:user) still reviews. A draft in
    // view may be its own or, for an admin, anyone's, so it is never reused, only refused over.
    let narrow = inst
        .scoped_user("wsnouser", &["write:repository"])
        .unwrap_or_else(|e| panic!("could not mint a write:repository-only account: {e}"));
    let (code, body) = repo.api(
        "PUT",
        &format!("collaborators/{}", narrow.name),
        Some(r#"{"permission":"write"}"#),
    );
    assert!((200..300).contains(&code), "could not add {}: HTTP {code}: {body}", narrow.name);
    let narrow_gea = |words: &[&str]| {
        let mut argv = words.to_vec();
        argv.extend(["-R", &slug]);
        inst.gea_as(&narrow.token, argv)
    };
    narrow_gea(&["pr", "review", &n, "--pending", "-b", "narrow draft"])
        .assert_ok("a pending review with a write:repository-only token");
    narrow_gea(&["pr", "review", &n, "-c", "-b", "x"])
        .assert_code(2, "a verdict over that draft, found without reading the user");
    // With no login, nothing of a draft is reused: its body must be given.
    narrow_gea(&["pr", "review", "submit", &n, "-c"])
        .assert_code(2, "submitting it without a body, its own not kept");
    narrow_gea(&["pr", "review", "submit", &n, "-c", "-b", "narrow done"])
        .assert_ok("submitting it with a write:repository-only token");
}

/// An approval from somebody else is dismissed and restored (its state stays APPROVED, only
/// `dismissed` moves), and a pending review is deleted; deleting a missing one alongside it
/// deletes nothing.
#[test]
fn reviews_are_dismissed_restored_and_deleted() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr review dismiss", "pr review undismiss", "pr review delete"],
        hits: ["repoDismissPullReview", "repoUnDismissPullReview", "repoDeletePullReview"],
    );
    let repo = TestRepo::create_initialized(inst, "pr-dismiss");
    let scratch = Scratch::new("dismiss");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt");
    let (n, slug) = (index.to_string(), repo.slug());
    let reviewer = collaborator(inst, &repo, "wsreviewer");

    let approved = inst
        .gea_as(&reviewer.token, ["pr", "review", &n, "--approve", "--json", "id", "-R", &slug]);
    approved.assert_ok("an approval from the second account");
    let id = approved.json()["id"].as_i64().expect("a review id");

    inst.gea([
        "pr",
        "review",
        "dismiss",
        &n,
        "--review",
        &id.to_string(),
        "-b",
        "stale",
        "-R",
        &slug,
    ])
    .assert_ok("gea pr review dismiss");
    let dismissed = review(&repo, index, id);
    assert_eq!(dismissed["dismissed"], true, "{dismissed}");
    assert_eq!(dismissed["state"], "APPROVED", "a dismissal keeps the verdict: {dismissed}");

    inst.gea(["pr", "review", "undismiss", &n, "--review", &id.to_string(), "-R", &slug])
        .assert_ok("gea pr review undismiss");
    assert_eq!(review(&repo, index, id)["dismissed"], false);

    let pending =
        inst.gea(["pr", "review", &n, "--pending", "-b", "draft", "--json", "id", "-R", &slug]);
    pending.assert_ok("a pending review to delete");
    let pending = pending.json()["id"].as_i64().expect("a review id").to_string();

    inst.gea([
        "pr", "review", "delete", &n, "--review", &pending, "--review", "999999", "--yes", "-R",
        &slug,
    ])
    .assert_code(5, "one missing review deletes nothing, with its not-found code");
    let (code, _) = repo.api("GET", &format!("pulls/{index}/reviews/{pending}"), None);
    assert_eq!(code, 200, "the pending review survived the refused delete");

    inst.gea(["pr", "review", "delete", &n, "--review", &pending, "--yes", "-R", &slug])
        .assert_ok("gea pr review delete");
    let (code, body) = repo.api("GET", &format!("pulls/{index}/reviews/{pending}"), None);
    assert_eq!(code, 404, "the pending review is gone: {body}");
}

/// `--in-editor`: an "editor" writes `# looks off` under the first added line of the diff, and
/// Gitea files that comment on that line.
#[test]
fn in_editor_review_posts_comments_from_an_annotated_diff() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr review"], hits: ["repoDownloadPullDiffOrPatch", "repoCreatePullReview"]);
    let repo = TestRepo::create_initialized(inst, "pr-in-editor");
    let scratch = Scratch::new("in-editor");
    let index = open_pull_request(&repo, scratch.path(), "feature", "f.txt");
    let (n, slug) = (index.to_string(), repo.slug());
    let editor = r##"f() { awk '{print} /^\+[^+]/ && !d {print "# looks off"; d=1}' "$1" > "$1.t" && mv "$1.t" "$1"; }; f"##;

    inst.gea_env(
        scratch.path(),
        &[("GEA_EDITOR", editor)],
        ["pr", "review", &n, "--in-editor", "--comment", "-b", "x", "-R", &slug],
    )
    .assert_ok("gea pr review --in-editor");

    let threads = inst.gea(["pr", "threads", &n, "--json", "path,body,position", "-R", &slug]);
    threads.assert_ok("gea pr threads");
    let rows = threads.json();
    let rows = rows.as_array().expect("an array of comments");
    assert_eq!(rows.len(), 1, "{}", threads.stdout);
    assert_eq!(rows[0]["path"], "f.txt", "{}", threads.stdout);
    assert_eq!(rows[0]["body"], "looks off", "{}", threads.stdout);
    assert_eq!(rows[0]["position"], 1, "on the first line: {}", threads.stdout);
}
