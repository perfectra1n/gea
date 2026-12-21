//! The git-heavy half of the pull-request workflow, against a real Gitea: required checks and
//! watching them, diff filters, and server-side branch updates.

use std::path::Path;
use std::time::{Duration, Instant};

use gea_itest::{TestRepo, commit_and_push, cover, git, instance_or_skip};

// ---------------------------------------------------------------------------------- the fixtures

/// Clone `repo` into `dir`, put `file` on a new `branch` off `main`, push it, and open a pull
/// request over the API (a test of checks must not fail because `pr create` did).
fn open_pull_request(repo: &TestRepo<'_>, dir: &Path, branch: &str, file: &str) -> i64 {
    if !dir.join(".git").exists() {
        repo.clone_to(dir);
    }
    git(dir, &["checkout", "--quiet", "main"]);
    commit_and_push(dir, branch, file, "first line\n", &format!("add {file}"));
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(&format!(r#"{{"title":"{branch}","head":"{branch}","base":"main","body":"seed"}}"#)),
    );
    assert_eq!(code, 201, "could not open a pull request from {branch}: {body}");
    serde_json::from_str::<serde_json::Value>(&body).expect("a pull request")["number"]
        .as_i64()
        .expect("a number")
}

/// The pull request, straight from the server.
fn pull(repo: &TestRepo<'_>, index: i64) -> serde_json::Value {
    let (code, body) = repo.api("GET", &format!("pulls/{index}"), None);
    assert_eq!(code, 200, "reading #{index} back: {body}");
    serde_json::from_str(&body).expect("a pull request")
}

fn head_sha(repo: &TestRepo<'_>, index: i64) -> String {
    pull(repo, index)["head"]["sha"].as_str().expect("a head sha").to_owned()
}

/// Commit to `branch` (which exists) without moving it elsewhere, and push it.
fn commit_on(dir: &Path, branch: &str, file: &str, contents: &str, message: &str) {
    git(dir, &["checkout", "--quiet", branch]);
    std::fs::write(dir.join(file), contents).expect("write a file in the clone");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", message]);
    git(dir, &["push", "--quiet", "origin", branch]);
}

// ------------------------------------------------------------ checks, diff, update-branch ----

/// Post a commit status `state` for `context` on `sha`, as external CI would.
fn post_status(repo: &TestRepo<'_>, sha: &str, context: &str, state: &str) {
    let (code, body) = repo.api(
        "POST",
        &format!("statuses/{sha}"),
        Some(&format!(r#"{{"state":"{state}","context":"{context}"}}"#)),
    );
    assert!((200..300).contains(&code), "could not post a status: HTTP {code}: {body}");
}

/// `--required` reads the base branch's protection (`GET /branches/main`, no admin needed): a
/// required pattern nothing has reported for is pending (exit 8), and checks the protection
/// does not name do not count. `--watch` gives up at `--timeout` with exit 8. A `warning` fails,
/// because Gitea's merge gate folds it into `failure`.
#[test]
fn checks_required_and_watch_follow_branch_protection() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checks"], hits: ["repoCreateStatus"]);
    let repo = TestRepo::create_initialized(inst, "pr-required");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let index = open_pull_request(&repo, &clone, "feature", "f.txt");
    let n = index.to_string();
    let slug = repo.slug();
    let checks = |extra: &[&str]| {
        let mut argv = vec!["pr", "checks", n.as_str(), "-R", slug.as_str()];
        argv.extend_from_slice(extra);
        inst.gea(argv)
    };

    // Unprotected: nothing is required, which is a pass (the note is for a terminal only).
    let none = checks(&["--required", "--json", "statuses"]);
    none.assert_ok("nothing required");
    assert!(
        none.json()["statuses"].as_array().is_none_or(Vec::is_empty),
        "no required check: {}",
        none.stdout
    );

    inst.gea(["branch", "protect", "main", "--add-status-check", "ci/*", "-R", &slug])
        .assert_ok("gea branch protect --add-status-check");
    let pending = checks(&["--required"]);
    pending.assert_code(8, "ci/* has not reported");
    assert!(pending.stdout.contains("ci/*"), "{}", pending.stdout);

    let sha = head_sha(&repo, index);
    post_status(&repo, &sha, "ci/build", "success");
    checks(&["--required"]).assert_ok("ci/build matches ci/* and passed");

    post_status(&repo, &sha, "lint", "pending");
    let required = checks(&["--required"]);
    required.assert_ok("lint is not required");
    assert!(!required.stdout.contains("lint"), "{}", required.stdout);
    checks(&[]).assert_code(8, "without --required, lint is pending");

    let started = Instant::now();
    checks(&["--watch", "-i", "1", "--timeout", "2"])
        .assert_code(8, "the watch times out on lint")
        .assert_says("still pending");
    assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());

    post_status(&repo, &sha, "lint", "warning");
    checks(&[]).assert_code(1, "a warning blocks the merge, so it fails");
}

/// Gitea skips a required pattern its glob syntax cannot read, and with no pattern left it
/// matches no check and will not merge: it is not "nothing required". `--required` agrees with
/// the server's own merge gate: pending (exit 8), while a merge is refused.
#[test]
fn checks_required_with_only_an_unreadable_pattern_matches_the_merge_gate() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checks"], hits: ["repoCreateBranchProtection"]);
    let repo = TestRepo::create_initialized(inst, "pr-required-bad");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let index = open_pull_request(&repo, &dir.path().join("clone"), "feature", "f.txt");
    let (code, body) = repo.api(
        "POST",
        "branch_protections",
        Some(r#"{"rule_name":"main","enable_status_check":true,"status_check_contexts":["ci/["]}"#),
    );
    assert!((200..300).contains(&code), "the protection: HTTP {code}: {body}");
    post_status(&repo, &head_sha(&repo, index), "ci/build", "success");

    // Gitea answers "try again later" until it has checked the pull request's mergeability.
    let deadline = Instant::now() + Duration::from_secs(30);
    let (code, body) = loop {
        let (code, body) =
            repo.api("POST", &format!("pulls/{index}/merge"), Some(r#"{"Do":"merge"}"#));
        if !body.contains("try again later") || Instant::now() > deadline {
            break (code, body);
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    assert!(!(200..300).contains(&code), "Gitea merged on no readable pattern: {body}");
    assert!(body.contains("status checks"), "refused for its status checks: {body}");
    let n = index.to_string();
    inst.gea(["pr", "checks", &n, "-R", &repo.slug(), "--required"])
        .assert_code(8, "no readable pattern: pending, as the server's gate is");
}

/// `--path`, `--exclude`, `--name-status` and `--stat` over the server's own diff.
#[test]
fn pr_diff_filters() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr diff", "commit diff"]);
    let repo = TestRepo::create_initialized(inst, "pr-diff-filters");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let index = open_pull_request(&repo, &clone, "feature", "a.rs");
    std::fs::create_dir_all(clone.join("docs")).expect("docs/");
    commit_on(&clone, "feature", "docs/x.md", "doc\n", "add docs");
    commit_on(&clone, "feature", "b.txt", "b\n", "add b");
    let n = index.to_string();
    let slug = repo.slug();
    let diff = |extra: &[&str]| {
        let mut argv = vec!["pr", "diff", n.as_str(), "-R", slug.as_str()];
        argv.extend_from_slice(extra);
        let run = inst.gea(argv);
        run.assert_ok(&format!("gea pr diff {extra:?}"));
        run.stdout
    };

    assert_eq!(diff(&["--path", "*.rs", "--name-only"]), "a.rs\n");
    assert_eq!(diff(&["--exclude", "docs/", "--name-status"]), "A\ta.rs\nA\tb.txt\n");
    let stat = diff(&["--stat"]);
    assert!(stat.ends_with(" 3 files changed, 3 insertions(+)\n"), "{stat}");
    let only_docs = diff(&["--path", "docs/"]);
    assert!(only_docs.starts_with("diff --git a/docs/x.md b/docs/x.md"), "{only_docs}");
    assert!(!only_docs.contains("a.rs"), "{only_docs}");

    let head = head_sha(&repo, index);
    let commit = inst.gea(["commit", "diff", &head, "-R", &slug, "--name-status"]);
    commit.assert_ok("gea commit diff --name-status");
    assert_eq!(commit.stdout, "A\tb.txt\n");
}

/// `pr update-branch` merges the base into the head (a two-parent commit) and `--rebase`
/// replays the head onto it (one parent: the base's tip).
#[test]
fn update_branch_merges_and_rebases_base() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr update-branch"], hits: ["repoUpdatePullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-update-branch");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let merged = open_pull_request(&repo, &clone, "by-merge", "m.txt");
    let rebased = open_pull_request(&repo, &clone, "by-rebase", "r.txt");
    commit_on(&clone, "main", "base.txt", "the base moved\n", "main moves on");
    let main_tip = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let parents = |sha: &str| -> Vec<String> {
        let (code, body) = repo.api("GET", &format!("git/commits/{sha}"), None);
        assert_eq!(code, 200, "{body}");
        let commit: serde_json::Value = serde_json::from_str(&body).expect("a commit");
        commit["parents"]
            .as_array()
            .expect("parents")
            .iter()
            .filter_map(|p| p["sha"].as_str().map(str::to_owned))
            .collect()
    };

    let slug = repo.slug();
    let before = head_sha(&repo, merged);
    inst.gea(["pr", "update-branch", &merged.to_string(), "-R", &slug])
        .assert_ok("gea pr update-branch");
    let after = head_sha(&repo, merged);
    assert_ne!(before, after, "the head must move");
    let merge_parents = parents(&after);
    assert_eq!(merge_parents.len(), 2, "a merge commit: {merge_parents:?}");
    assert!(merge_parents.contains(&main_tip), "{merge_parents:?} has {main_tip}");

    inst.gea(["pr", "update-branch", &rebased.to_string(), "-R", &slug, "--rebase"])
        .assert_ok("gea pr update-branch --rebase");
    let rebased_head = head_sha(&repo, rebased);
    assert_eq!(parents(&rebased_head), [main_tip], "replayed onto main's tip");
}

// --------------------------------------------------------------------- list --local, clean ----

/// In a clone, `pr list --local` pairs each branch with its pull request; a branch with none has
/// `number: null`.
#[test]
fn pr_list_local_matches_branches() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr list"], hits: ["repoListPullRequests"]);
    let repo = TestRepo::create_initialized(inst, "pr-local");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let index = open_pull_request(&repo, &clone, "feature", "f.txt");
    git(&clone, &["checkout", "--quiet", "-b", "orphan", "main"]);

    let run = inst.gea_in(&clone, ["pr", "list", "--local", "--json", "branch,number,current"]);
    run.assert_ok("gea pr list --local --json");
    let rows = run.json();
    let find = |name: &str| {
        rows.as_array()
            .and_then(|a| a.iter().find(|r| r["branch"] == name).cloned())
            .unwrap_or_else(|| panic!("no row for {name}: {rows}"))
    };
    assert_eq!(find("feature")["number"], index);
    assert!(find("orphan")["number"].is_null());
    assert_eq!(find("orphan")["current"], true);
    inst.gea_in(&clone, ["pr", "list", "--local"])
        .assert_ok("the human view")
        .assert_says("feature");
}

fn branch_exists_on_server(repo: &TestRepo<'_>, branch: &str) -> bool {
    repo.api("GET", &format!("branches/{branch}"), None).0 == 200
}

/// `pr clean` after a merge without `-d`: the local and the server's head branch go, and the
/// clone ends on `main`, fast-forwarded. With a local commit the pull request lacks, it exits 1
/// and keeps both.
#[test]
fn clean_deletes_merged_branches_locally_and_remotely() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr clean"], hits: ["repoDeleteBranch"]);
    let repo = TestRepo::create_initialized(inst, "pr-clean");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    let index = open_pull_request(&repo, &clone, "feature", "f.txt");
    let (code, body) = repo.merge_pull(u64::try_from(index).expect("positive"), "merge");
    assert!((200..300).contains(&code), "merging: {code} {body}");
    // The clone is on `feature`, and `main` there is now behind the server's.
    inst.gea_in(&clone, ["pr", "clean", &index.to_string()]).assert_ok("gea pr clean");
    assert_eq!(git(&clone, &["branch", "--show-current"]).trim(), "main");
    assert!(git(&clone, &["branch", "--list", "feature"]).trim().is_empty(), "local branch gone");
    assert!(!branch_exists_on_server(&repo, "feature"), "head branch gone on the server");
    let local_main = git(&clone, &["rev-parse", "main"]);
    let (_, body) = repo.api("GET", "branches/main", None);
    let server: serde_json::Value = serde_json::from_str(&body).expect("a branch");
    assert_eq!(
        local_main.trim(),
        server["commit"]["id"].as_str().unwrap_or_default(),
        "main fast-forwarded"
    );

    // A second pull request, merged, with a local commit on top that never reached the server.
    let second = open_pull_request(&repo, &clone, "second", "s.txt");
    let (code, body) = repo.merge_pull(u64::try_from(second).expect("positive"), "merge");
    assert!((200..300).contains(&code), "merging: {code} {body}");
    git(&clone, &["checkout", "--quiet", "second"]);
    std::fs::write(clone.join("extra.txt"), "x\n").expect("write");
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "--quiet", "-m", "unpushed"]);
    inst.gea_in(&clone, ["pr", "clean", &second.to_string()])
        .assert_code(1, "unpushed commits")
        .assert_says("git branch -D second");
    assert!(!git(&clone, &["branch", "--list", "second"]).trim().is_empty(), "kept locally");
    assert!(branch_exists_on_server(&repo, "second"), "kept on the server");
}

// --------------------------------------------------------------------------------- backport ----

/// `pr backport` opens a pull request into `release/1` whose commit says where it was picked
/// from; `release/2`, which has its own `f.txt`, conflicts, is undone and reported, the command
/// exits 1, and the clone is back on the branch it started on.
#[test]
fn backport_cherry_picks_onto_release_branches() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr backport"], hits: ["repoCreatePullRequest"]);
    let repo = TestRepo::create_initialized(inst, "pr-backport");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    git(&clone, &["push", "--quiet", "origin", "main:release/1"]);
    git(&clone, &["checkout", "--quiet", "-b", "release/2", "main"]);
    std::fs::write(clone.join("f.txt"), "something else entirely\n").expect("write");
    git(&clone, &["add", "-A"]);
    git(&clone, &["commit", "--quiet", "-m", "release/2's own f.txt"]);
    git(&clone, &["push", "--quiet", "origin", "release/2"]);

    let index = open_pull_request(&repo, &clone, "feature", "f.txt");
    let (code, body) = repo.merge_pull(u64::try_from(index).expect("positive"), "merge");
    assert!((200..300).contains(&code), "merging: {code} {body}");

    let n = index.to_string();
    inst.gea_in(&clone, ["pr", "backport", &n, "--to", "release/1", "--to", "release/2", "--yes"])
        .assert_code(1, "one target conflicts")
        .assert_says("release/2");
    assert_eq!(
        git(&clone, &["branch", "--show-current"]).trim(),
        "feature",
        "back where it started"
    );
    assert!(git(&clone, &["status", "--porcelain"]).trim().is_empty(), "nothing left half-picked");

    let (code, body) = repo.api("GET", "pulls?state=open", None);
    assert_eq!(code, 200, "{body}");
    let open: serde_json::Value = serde_json::from_str(&body).expect("a list");
    let backport = open
        .as_array()
        .and_then(|a| a.iter().find(|p| p["base"]["ref"] == "release/1").cloned())
        .unwrap_or_else(|| panic!("no pull request into release/1: {open}"));
    assert_eq!(backport["title"], format!("feature (backport of #{index} to release/1)"));
    let sha = backport["head"]["sha"].as_str().expect("a head");
    let (_, body) = repo.api("GET", &format!("git/commits/{sha}"), None);
    let commit: serde_json::Value = serde_json::from_str(&body).expect("a commit");
    let message = commit["commit"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("(cherry picked from commit"), "{message:?}");

    // `--keep` leaves the conflict in a worktree of its own, named; resolved there,
    // `--continue` from the clone pushes it, opens its pull request, and removes the worktree.
    let kept = inst.gea_in(&clone, ["pr", "backport", &n, "--to", "release/2", "--keep", "--yes"]);
    kept.assert_code(1, "the conflict is kept");
    let marker = "kept in the worktree ";
    let at = kept.stderr.find(marker).map(|i| i + marker.len()).expect("the worktree is named");
    let worktree = kept.stderr[at..].split(':').next().expect("its path").trim().to_owned();
    let tree = Path::new(&worktree);
    assert!(tree.is_dir(), "{worktree}");
    assert_eq!(git(&clone, &["branch", "--show-current"]).trim(), "feature", "untouched");
    std::fs::write(tree.join("f.txt"), "resolved\n").expect("resolve");
    git(tree, &["add", "f.txt"]);
    git(tree, &["-c", "core.editor=true", "cherry-pick", "--continue"]);
    inst.gea_in(&clone, ["pr", "backport", "--continue", "--yes"])
        .assert_ok("gea pr backport --continue");
    assert!(!tree.exists(), "the worktree is removed");
    let (_, body) = repo.api("GET", "pulls?state=open", None);
    assert!(body.contains("to release/2)"), "a pull request into release/2: {body}");
}

/// `pr pin` and `pr unpin` go through the issue routes on the pull request's number; `pr delete`
/// checks every target first, so a typo among them deletes nothing.
#[test]
fn pin_unpin_and_delete_a_pull_request() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr pin", "pr unpin", "pr delete"],
        hits: ["pinIssue", "unpinIssue", "issueDelete"]
    );
    let repo = TestRepo::create_initialized(inst, "prpin");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let index = open_pull_request(&repo, &dir.path().join("clone"), "feature", "f.txt");
    let n = index.to_string();

    inst.gea(["pr", "pin", &n, "-R", &repo.slug()]).assert_ok("gea pr pin");
    assert!(pull(&repo, index)["pin_order"].as_i64().unwrap_or(0) > 0, "pinned");
    inst.gea(["pr", "pin", &n, "-R", &repo.slug()]).assert_ok("pinning twice is a no-op");
    inst.gea(["pr", "unpin", &n, "-R", &repo.slug()]).assert_ok("gea pr unpin");
    assert_eq!(pull(&repo, index)["pin_order"].as_i64(), Some(0), "unpinned");

    inst.gea(["pr", "delete", &n, "99999", "-R", &repo.slug(), "--yes"])
        .assert_code(5, "one missing target among two, with its not-found code");
    assert_eq!(repo.api("GET", &format!("pulls/{index}"), None).0, 200, "nothing deleted");
    inst.gea(["pr", "delete", &n, "-R", &repo.slug(), "--yes"]).assert_ok("gea pr delete");
    assert_eq!(repo.api("GET", &format!("pulls/{index}"), None).0, 404, "deleted");
}
