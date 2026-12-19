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
