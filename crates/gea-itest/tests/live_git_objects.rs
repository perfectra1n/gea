//! Commits, branches and tags, driven against a real Gitea.
//!
//! What only a server can say here: that `/git/commits/{ref}` resolves a branch name, that the
//! compare route takes `BASE...HEAD`, that `/commits/{sha}/pull` answers for a merge commit, and
//! that a commit status posted from outside moves `gea commit status` through its exit codes.

use std::path::Path;

use gea_itest::{Instance, TestRepo, commit_and_push, cover, git, instance_or_skip};

/// `gea <args> -R <repo>`, in `cwd`.
fn gea_r(inst: &Instance, repo: &TestRepo<'_>, cwd: &Path, args: &[&str]) -> gea_itest::Run {
    let mut all: Vec<String> = args.iter().map(ToString::to_string).collect();
    all.extend(repo.flag());
    inst.gea_in(cwd, all)
}

/// The HTTP status of a web page, fetched anonymously with `curl` following redirects: whether
/// a `-w` address really is a page.
fn page_status(url: &str) -> String {
    let out = std::process::Command::new("curl")
        .args(["-sS", "-L", "-o", "/dev/null", "-w", "%{http_code}", "--max-time", "30", url])
        .output()
        .expect("curl should run");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Make the repository public, so its web pages can be fetched without a session.
fn publish(inst: &Instance, repo: &TestRepo<'_>) {
    let (code, body) =
        inst.api("PATCH", &format!("repos/{}", repo.slug()), Some(r#"{"private":false}"#));
    assert!((200..300).contains(&code), "could not make the repository public: {body}");
}

/// `-w` in a pipe prints the address; assert it is a page the server serves.
fn assert_page(inst: &Instance, repo: &TestRepo<'_>, cwd: &Path, args: &[&str]) {
    let run = gea_r(inst, repo, cwd, args);
    let url = run.assert_ok("a -w address").stdout.trim().to_owned();
    assert_eq!(page_status(&url), "200", "{args:?} opened {url}");
}

/// Post a commit status `state` for `context` on `sha`, as external CI would.
fn post_status(repo: &TestRepo<'_>, sha: &str, context: &str, state: &str) {
    let (code, body) = repo.api(
        "POST",
        &format!("statuses/{sha}"),
        Some(&format!(r#"{{"state":"{state}","context":"{context}"}}"#)),
    );
    assert!((200..300).contains(&code), "could not post a status: HTTP {code}: {body}");
}

#[test]
fn commits_are_listed_viewed_diffed_and_compared() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["commit list", "commit view", "commit diff", "commit compare"]);
    let repo = TestRepo::create_initialized(inst, "commit-read");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "feature", "f1.txt", "one\n", "First change");
    commit_and_push(&clone, "feature", "f2.txt", "contents\n", "Second change");
    let head = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let here = dir.path();

    let listed =
        gea_r(inst, &repo, here, &["commit", "list", "feature", "-L", "1", "--json", "sha"]);
    assert_eq!(listed.assert_ok("commit list").json()[0]["sha"], head.as_str());

    let by_path = gea_r(
        inst,
        &repo,
        here,
        &["commit", "list", "feature", "--path", "f2.txt", "--json", "sha"],
    );
    let by_path = by_path.assert_ok("commit list --path").json();
    assert_eq!(by_path.as_array().map(Vec::len), Some(1), "{by_path}");

    // Without a REF, in the checkout: the branch it is on, as the server has it.
    let here_list = inst.gea_in(&clone, ["commit", "list", "-L", "1", "--json", "sha"]);
    assert_eq!(here_list.assert_ok("commit list here").json()[0]["sha"], head.as_str());

    let viewed = gea_r(inst, &repo, here, &["commit", "view", &head, "--json", "files"]);
    viewed.assert_ok("commit view").assert_says("f2.txt");
    gea_r(inst, &repo, here, &["commit", "view", "feature"]).assert_ok("commit view by branch");

    gea_r(inst, &repo, here, &["commit", "diff", &head])
        .assert_ok("commit diff")
        .assert_says("+contents");
    gea_r(inst, &repo, here, &["commit", "diff", "feature", "--patch"])
        .assert_ok("commit diff --patch")
        .assert_says("Second change");

    let compared = gea_r(
        inst,
        &repo,
        here,
        &["commit", "compare", "main...feature", "--json", "total_commits"],
    );
    assert_eq!(compared.assert_ok("commit compare").json()["total_commits"], 2);
    gea_r(inst, &repo, here, &["commit", "compare", "main", "feature"])
        .assert_ok("two positionals");
    gea_r(inst, &repo, here, &["commit", "compare", "main..feature"]).assert_code(2, "two dots");

    gea_r(inst, &repo, here, &["commit", "view", "no-such-ref"]).assert_code(5, "an unknown ref");

    publish(inst, &repo);
    assert_page(inst, &repo, here, &["commit", "list", "feature", "-w"]);
    assert_page(inst, &repo, here, &["commit", "list", "-w"]);
    assert_page(inst, &repo, here, &["commit", "view", "feature", "-w"]);
    assert_page(inst, &repo, here, &["commit", "compare", "main...feature", "-w"]);

    // A file in Latin-1: `\xe9` is not UTF-8 on its own. A patch saved with `--output` keeps
    // that byte, where a decoded one would hold U+FFFD and no longer apply with `git am`.
    std::fs::write(clone.join("latin1.txt"), b"caf\xe9\n").expect("write a Latin-1 file");
    git(&clone, &["add", "latin1.txt"]);
    git(&clone, &["commit", "--quiet", "-m", "Latin-1 file"]);
    git(&clone, &["push", "--quiet", "origin", "feature"]);
    let latin1 = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let saved = dir.path().join("latin1.patch");
    let saved_arg = saved.to_string_lossy().into_owned();
    gea_r(inst, &repo, here, &["commit", "diff", &latin1, "--patch", "--output", &saved_arg])
        .assert_ok("commit diff --patch --output");
    let bytes = std::fs::read(&saved).expect("the saved patch");
    assert!(bytes.windows(5).any(|w| w == b"caf\xe9\n"), "the Latin-1 byte was not kept");
    assert!(!bytes.windows(3).any(|w| w == "\u{fffd}".as_bytes()), "a byte was replaced");
}

#[test]
fn commit_status_follows_external_statuses_with_the_checks_exit_codes() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["commit status"], hits: ["repoCreateStatus"]);
    let repo = TestRepo::create_initialized(inst, "commit-status");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "main", "a.txt", "a\n", "Checked commit");
    let sha = git(&clone, &["rev-parse", "HEAD"]).trim().to_owned();
    let here = dir.path();

    post_status(&repo, &sha, "ci/x", "pending");
    gea_r(inst, &repo, here, &["commit", "status", &sha])
        .assert_code(8, "pending")
        .assert_says("ci/x");
    // Without a REF, in the checkout on `main`: the same commit.
    inst.gea_in(&clone, ["commit", "status"]).assert_code(8, "pending, here");

    post_status(&repo, &sha, "ci/y", "failure");
    gea_r(inst, &repo, here, &["commit", "status", "main"]).assert_code(1, "a failure");
    let json = gea_r(inst, &repo, here, &["commit", "status", "main", "--json", "sha,statuses"]);
    json.assert_code(1, "a failure under --json");
    assert_eq!(json.json()["sha"], sha.as_str());

    post_status(&repo, &sha, "ci/x", "success");
    post_status(&repo, &sha, "ci/y", "success");
    gea_r(inst, &repo, here, &["commit", "status", &sha]).assert_ok("all green");

    commit_and_push(&clone, "main", "b.txt", "b\n", "Unchecked commit");
    let none = gea_r(inst, &repo, here, &["commit", "status", "main"]);
    assert_eq!(none.assert_ok("no checks").stdout, "", "no checks prints no table");
}

#[test]
fn commit_pr_finds_the_pull_request_that_merged_a_commit() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["commit pr"]);
    let repo = TestRepo::create_initialized(inst, "commit-pr-porcelain");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let clone = dir.path().join("clone");
    repo.clone_to(&clone);
    commit_and_push(&clone, "topic", "t.txt", "t\n", "A change to merge");
    let (code, body) =
        repo.api("POST", "pulls", Some(r#"{"title":"merge me","head":"topic","base":"main"}"#));
    assert_eq!(code, 201, "could not open a pull request: {body}");
    let number =
        serde_json::from_str::<serde_json::Value>(&body).expect("a pull request")["number"]
            .as_u64()
            .expect("a number");
    let (code, body) = repo.merge_pull(number, "merge");
    assert!((200..300).contains(&code), "could not merge: HTTP {code}: {body}");
    let (_, body) = repo.api("GET", &format!("pulls/{number}"), None);
    let merged = serde_json::from_str::<serde_json::Value>(&body).expect("a pull request");
    let merge_sha = merged["merge_commit_sha"].as_str().expect("a merge commit").to_owned();

    let found =
        gea_r(inst, &repo, dir.path(), &["commit", "pr", &merge_sha[..7], "--json", "number"]);
    assert_eq!(found.assert_ok("commit pr").json()["number"], number);
    gea_r(inst, &repo, dir.path(), &["commit", "pr", &merge_sha[..7]]).assert_ok("human view");
}

#[test]
fn a_branch_is_created_listed_viewed_renamed_and_deleted() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "branch create", "branch list", "branch view", "branch rename", "branch delete"
    ]);
    let repo = TestRepo::create_initialized(inst, "branch-crud");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let here = dir.path();
    let g = |args: &[&str]| gea_r(inst, &repo, here, args);

    g(&["branch", "create", "b1"]).assert_ok("create from the default branch");
    let b2 = g(&["branch", "create", "b2", "--source", "b1", "--json", "name"]);
    assert_eq!(b2.assert_ok("create from b1").json()["name"], "b2");

    let listed = g(&["branch", "list", "--json", "name"]);
    let names: Vec<String> = listed
        .assert_ok("list")
        .json()
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|b| b["name"].as_str().map(str::to_owned))
        .collect();
    for want in ["main", "b1", "b2"] {
        assert!(names.iter().any(|n| n == want), "{want} missing from {names:?}");
    }
    g(&["branch", "list"]).assert_ok("human list").assert_says("default");

    let viewed = g(&["branch", "view", "b1", "--json", "name,protected"]);
    assert_eq!(
        viewed.assert_ok("view").json(),
        serde_json::json!({"name": "b1", "protected": false})
    );

    g(&["branch", "rename", "b2", "b3"]).assert_ok("rename");
    g(&["branch", "view", "b3"]).assert_ok("the new name");
    g(&["branch", "view", "b2"]).assert_code(5, "the old name is gone");

    g(&["branch", "delete", "b1", "nope", "--yes"])
        .assert_code(5, "one missing of two exits as the miss");
    g(&["branch", "view", "b1"]).assert_ok("b1 was not deleted");
    g(&["branch", "delete", "b1", "b3", "--yes"]).assert_ok("delete both");
    g(&["branch", "view", "b1"]).assert_code(5, "b1 is gone");
    g(&["branch", "delete", "main", "--yes"]).assert_code(2, "the default branch is refused");

    publish(inst, &repo);
    assert_page(inst, &repo, here, &["branch", "list", "-w"]);
    assert_page(inst, &repo, here, &["branch", "view", "main", "-w"]);
}

#[test]
fn branch_protection_is_created_then_patched_without_losing_settings() {
    let inst = instance_or_skip!();
    cover!(porcelain: [
        "branch protect", "branch unprotect", "branch protection list", "branch protection view"
    ]);
    let repo = TestRepo::create_initialized(inst, "branch-protect");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let here = dir.path();
    let g = |args: &[&str]| gea_r(inst, &repo, here, args);

    g(&["branch", "protect", "main", "--add-status-check", "ci/build"]).assert_ok("create");
    g(&["branch", "protect", "main", "--required-approvals", "2"]).assert_ok("patch");
    let rule = g(&[
        "branch",
        "protection",
        "view",
        "main",
        "--json",
        "required_approvals,status_check_contexts",
    ]);
    assert_eq!(
        rule.assert_ok("protection view").json(),
        serde_json::json!({"required_approvals": 2, "status_check_contexts": ["ci/build"]}),
        "a patch must not drop the status check"
    );

    // Created first: the rule allows no direct pushes, and creating a branch is one.
    g(&["branch", "create", "release/x"]).assert_ok("a release branch");
    g(&["branch", "protect", "--pattern", "release/*"]).assert_ok("a pattern rule");

    // A rule for one branch whose name is a glob escapes it.
    g(&["branch", "create", "feat{a,b}"]).assert_ok("a branch with glob characters");
    g(&["branch", "protect", "feat{a,b}"]).assert_ok("protect it");
    let list = g(&["branch", "protection", "list", "--json", "rule_name"]);
    let rules: Vec<String> = list
        .assert_ok("protection list")
        .json()
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|r| r["rule_name"].as_str().map(str::to_owned))
        .collect();
    assert!(rules.iter().any(|r| r == r"feat\{a,b\}"), "{rules:?}");
    g(&["branch", "protection", "list"]).assert_ok("human list");

    // A branch covered only by the pattern rule is refused, naming the rule.
    g(&["branch", "unprotect", "release/x", "--yes"])
        .assert_code(2, "covered by a pattern")
        .assert_says("release/*");

    g(&["branch", "unprotect", "main", "release/*", "feat{a,b}", "--yes"]).assert_ok("unprotect");
    let left = g(&["branch", "protection", "list", "--json", "rule_name"]);
    assert_eq!(left.assert_ok("emptied").json(), serde_json::json!([]));

    g(&["branch", "protect", "main", "--add-pusher", "someorg/team"])
        .assert_code(2, "a team on a user's repository");
    let still = g(&["branch", "protection", "list", "--json", "rule_name"]);
    assert_eq!(still.assert_ok("nothing written").json(), serde_json::json!([]));
}

#[test]
fn tags_are_created_listed_viewed_and_deleted() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["tag create", "tag list", "tag view", "tag delete"]);
    let repo = TestRepo::create_initialized(inst, "tag-crud");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let here = dir.path();
    let g = |args: &[&str]| gea_r(inst, &repo, here, args);

    g(&["tag", "create", "v1"]).assert_ok("a lightweight tag");
    g(&["tag", "create", "v2", "--target", "main", "--message", "two"]).assert_ok("annotated");
    g(&["tag", "create", "v3", "--message", ""]).assert_code(2, "an empty message");

    let listed = g(&["tag", "list", "--json", "name"]);
    let names = listed.assert_ok("list").json().to_string();
    assert!(names.contains("\"v1\"") && names.contains("\"v2\""), "{names}");
    let v2 = g(&["tag", "view", "v2", "--json", "message"]);
    assert_eq!(v2.assert_ok("view").json()["message"].as_str().map(str::trim), Some("two"));

    g(&["tag", "delete", "v1", "nope", "--yes"])
        .assert_code(5, "one missing of two exits as the miss");
    g(&["tag", "delete", "v1", "v2", "--yes"]).assert_ok("delete both");
    g(&["tag", "view", "v1"]).assert_code(5, "v1 is gone");

    g(&["tag", "create", "v4"]).assert_ok("one more");
    publish(inst, &repo);
    assert_page(inst, &repo, here, &["tag", "list", "-w"]);
    assert_page(inst, &repo, here, &["tag", "view", "v4", "-w"]);
}

#[test]
fn tag_protection_resolves_patterns_to_ids() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["tag protect", "tag unprotect", "tag protection list"]);
    let repo = TestRepo::create_initialized(inst, "tag-protect");
    let dir = tempfile::tempdir().expect("a scratch directory");
    let here = dir.path();
    let g = |args: &[&str]| gea_r(inst, &repo, here, args);

    g(&["tag", "protect", "v*"]).assert_code(2, "a rule that allows nobody");
    g(&["tag", "protect", "v*", "--add-allowed", &inst.user]).assert_ok("protect");
    let list = g(&["tag", "protection", "list", "--json", "name_pattern,whitelist_usernames"]);
    assert_eq!(
        list.assert_ok("protection list").json(),
        serde_json::json!([{"name_pattern": "v*", "whitelist_usernames": [inst.user]}])
    );
    g(&["tag", "protection", "list"]).assert_ok("human list");
    g(&["tag", "unprotect", "x*", "--yes"]).assert_code(2, "no such rule").assert_says("v*");
    g(&["tag", "unprotect", "v*", "--yes"]).assert_ok("unprotect");
    let left = g(&["tag", "protection", "list", "--json", "name_pattern"]);
    assert_eq!(left.assert_ok("emptied").json(), serde_json::json!([]));
}
