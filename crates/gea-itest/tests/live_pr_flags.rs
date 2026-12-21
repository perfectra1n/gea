//! The `pr` flags that pick a filter, a field or a route the plain verb does not: `pr list`
//! filters, `pr create --fill-verbose` and the maintainer-edit switches, `pr merge --match-head-commit
//! / --auto / --disable-auto / -F`, and review requests from teams. Each is read back from the
//! server, never from what the command printed.

use std::path::{Path, PathBuf};

use gea_itest::{Instance, TestRepo, commit_and_push, cover, git, instance_or_skip};

/// A scratch directory that cleans up after itself.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let d =
            std::env::temp_dir().join(format!("gea-itest-prflags-{}-{tag}", std::process::id()));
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

/// Open a pull request from `branch` (already pushed) into `main`, over the API.
fn open(repo: &TestRepo<'_>, branch: &str, title: &str) -> i64 {
    let (code, body) = repo.api(
        "POST",
        "pulls",
        Some(&format!(r#"{{"title":"{title}","head":"{branch}","base":"main"}}"#)),
    );
    assert_eq!(code, 201, "could not open a pull request from {branch}: {body}");
    serde_json::from_str::<serde_json::Value>(&body).expect("a pull request")["number"]
        .as_i64()
        .expect("a number")
}

fn pull(repo: &TestRepo<'_>, index: i64) -> serde_json::Value {
    let (code, body) = repo.api("GET", &format!("pulls/{index}"), None);
    assert_eq!(code, 200, "reading #{index} back: {body}");
    serde_json::from_str(&body).expect("a pull request")
}

fn numbers(v: &serde_json::Value) -> Vec<i64> {
    v.as_array().expect("a JSON array").iter().filter_map(|row| row["number"].as_i64()).collect()
}

/// `-m` by title, `-d`, `--no-assignee` and `--sort`, on two pull requests that differ in each.
#[test]
fn pr_list_filters_by_milestone_draft_and_assignee() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr list"], hits: ["repoListPullRequests", "issueGetMilestonesList"]);
    let repo = TestRepo::create_initialized(inst, "prl-filters");
    let scratch = Scratch::new("list");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "one", "one.txt", "1\n", "add one");
    git(scratch.path(), &["checkout", "--quiet", "main"]);
    commit_and_push(scratch.path(), "two", "two.txt", "2\n", "add two");

    let (code, body) = repo.api("POST", "milestones", Some(r#"{"title":"m1"}"#));
    assert_eq!(code, 201, "creating the milestone: {body}");
    let milestone = serde_json::from_str::<serde_json::Value>(&body).expect("json")["id"]
        .as_i64()
        .expect("an id");

    let first = open(&repo, "one", "ready one");
    let second = open(&repo, "two", "WIP: draft two");
    // The first is assigned, the second carries the milestone.
    let (code, body) = repo.api(
        "PATCH",
        &format!("issues/{first}"),
        Some(&format!(r#"{{"assignees":["{}"]}}"#, inst.user)),
    );
    assert_eq!(code, 201, "assigning #{first}: {body}");
    let (code, body) = repo.api(
        "PATCH",
        &format!("issues/{second}"),
        Some(&format!(r#"{{"milestone":{milestone}}}"#)),
    );
    assert_eq!(code, 201, "setting the milestone on #{second}: {body}");

    let slug = repo.slug();
    let listed = |extra: &[&str]| {
        let mut argv = vec!["pr", "list", "-R", &slug, "--json", "number"];
        argv.extend_from_slice(extra);
        let run = inst.gea(&argv);
        run.assert_ok(&format!("gea pr list {extra:?}"));
        numbers(&run.json())
    };
    assert_eq!(listed(&["-m", "m1"]), [second], "milestone by title");
    assert_eq!(listed(&["--draft"]), [second], "drafts only");
    assert_eq!(listed(&["--no-assignee"]), [second], "nobody assigned");
    assert_eq!(listed(&["--sort", "oldest"]), [first, second], "oldest first");
    inst.gea(["pr", "list", "-R", &repo.slug(), "-m", "no-such-milestone"])
        .assert_code(2, "an unknown milestone title");
}

/// `--fill-verbose` puts every commit's whole message in the body; `--no-maintainer-edit` and
/// `pr edit --maintainer-edit` set the field, and with neither the server's default stands.
#[test]
fn pr_create_fill_verbose_and_maintainer_edit() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr create", "pr edit"], hits: ["repoCreatePullRequest", "repoEditPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "prc-verbose");
    let scratch = Scratch::new("verbose");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "a.txt", "a\n", "feat: first\n\nwhy the first");
    commit_and_push(scratch.path(), "feature", "b.txt", "b\n", "fix: second\n\nwhy the second");

    inst.gea_in(
        scratch.path(),
        [
            "pr",
            "create",
            "--fill-verbose",
            "--no-maintainer-edit",
            "-B",
            "main",
            "-R",
            &repo.slug(),
        ],
    )
    .assert_ok("gea pr create --fill-verbose --no-maintainer-edit");
    let pr = pull(&repo, 1);
    assert_eq!(pr["title"], "feat: first", "{pr}");
    let body = pr["body"].as_str().unwrap_or_default();
    assert_eq!(body, "feat: first\n\nwhy the first\n\nfix: second\n\nwhy the second", "{pr}");
    assert_eq!(pr["allow_maintainer_edit"], false, "{pr}");

    inst.gea(["pr", "edit", "1", "--maintainer-edit", "-R", &repo.slug()])
        .assert_ok("gea pr edit --maintainer-edit");
    assert_eq!(pull(&repo, 1)["allow_maintainer_edit"], true);
    inst.gea(["pr", "edit", "1", "--no-maintainer-edit", "-R", &repo.slug()])
        .assert_ok("gea pr edit --no-maintainer-edit");
    assert_eq!(pull(&repo, 1)["allow_maintainer_edit"], false);

    // E10: without a flag gea sends nothing, so the repository's own default applies
    // (`default_allow_maintainer_edit`, read by Gitea's create handler when the field is absent).
    git(scratch.path(), &["checkout", "--quiet", "main"]);
    commit_and_push(scratch.path(), "other", "c.txt", "c\n", "docs: other");
    inst.gea_in(
        scratch.path(),
        ["pr", "create", "--title", "other", "-b", "x", "-B", "main", "-R", &repo.slug()],
    )
    .assert_ok("gea pr create without a maintainer flag");
    let (code, body) = inst.api("GET", &format!("repos/{}", repo.slug()), None);
    assert_eq!(code, 200, "{body}");
    let settings: serde_json::Value = serde_json::from_str(&body).expect("a repository");
    assert_eq!(
        pull(&repo, 2)["allow_maintainer_edit"],
        settings["default_allow_maintainer_edit"],
        "the repository's default stands"
    );
}

/// `--match-head-commit` with a head that has since moved merges nothing; `--disable-auto`
/// cancels a schedule once, and then says there is none; `-F` is the squash commit's message.
///
/// `--admin` is covered by a FakeTransport test only: the live account is an admin, and a
/// protection rule that blocks an admin's merge would need a second, non-admin account.
#[test]
fn pr_merge_flags() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr merge"], hits: ["repoMergePullRequest", "repoCancelScheduledAutoMerge"]);
    let repo = TestRepo::create_initialized(inst, "prm-flags");
    let scratch = Scratch::new("merge");
    repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "f.txt", "1\n", "first");
    let index = open(&repo, "feature", "merge flags");
    let n = index.to_string();
    let old = pull(&repo, index)["head"]["sha"].as_str().expect("a head").to_owned();
    commit_and_push(scratch.path(), "feature", "f.txt", "2\n", "second");
    // The server moves `head.sha` on the push; wait for it before asking to merge the old one.
    for _ in 0..80 {
        if pull(&repo, index)["head"]["sha"].as_str() != Some(old.as_str()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    let moved =
        inst.gea(["pr", "merge", &n, "--match-head-commit", &old[..10], "-R", &repo.slug()]);
    assert_eq!(moved.code, Some(1), "a moved head is refused:\n{}\n{}", moved.stdout, moved.stderr);
    assert_eq!(pull(&repo, index)["merged"], false, "nothing merged");

    // A required check that never reports keeps `--auto` scheduled rather than merged.
    let (code, body) = repo.api(
        "POST",
        "branch_protections",
        Some(r#"{"rule_name":"main","enable_status_check":true,"status_check_contexts":["ci"]}"#),
    );
    assert!((200..300).contains(&code), "could not require a status check: {code}: {body}");
    until_mergeable(inst, &["pr", "merge", &n, "--auto", "--squash", "-R", &repo.slug()])
        .assert_ok("gea pr merge --auto");
    inst.gea(["pr", "merge", &n, "--disable-auto", "-R", &repo.slug()])
        .assert_ok("gea pr merge --disable-auto");
    inst.gea(["pr", "merge", &n, "--disable-auto", "-R", &repo.slug()])
        .assert_code(1, "a second cancel: nothing is scheduled any more")
        .assert_says("no automatic merge is scheduled");
    assert_eq!(pull(&repo, index)["state"], "open");

    let (code, body) = repo.api("DELETE", "branch_protections/main", None);
    assert!((200..300).contains(&code), "could not lift the protection: {code}: {body}");
    let message = scratch.path().join("msg.txt");
    std::fs::write(&message, "the squashed story\n").expect("write the message file");
    let head = pull(&repo, index)["head"]["sha"].as_str().expect("a head").to_owned();
    let message = message.to_string_lossy();
    until_mergeable(
        inst,
        &[
            "pr",
            "merge",
            &n,
            "-s",
            "squash",
            "--subject",
            "Squashed",
            "-F",
            &message,
            "--match-head-commit",
            &head,
            "-R",
            &repo.slug(),
        ],
    )
    .assert_ok("gea pr merge -s squash -F --match-head-commit");
    let pr = pull(&repo, index);
    assert_eq!(pr["merged"], true, "{pr}");
    let sha = pr["merge_commit_sha"].as_str().expect("a merge commit");
    let (code, body) = repo.api("GET", &format!("git/commits/{sha}"), None);
    assert_eq!(code, 200, "{body}");
    let commit: serde_json::Value = serde_json::from_str(&body).expect("a commit");
    let text = commit["commit"]["message"].as_str().unwrap_or_default();
    assert!(text.starts_with("Squashed"), "the subject: {text:?}");
    assert!(text.contains("the squashed story"), "the -F body: {text:?}");
}

/// Run `gea argv`, again while Gitea is still computing mergeability after a push ("Please try
/// again later"), for at most ten seconds.
fn until_mergeable(inst: &Instance, argv: &[&str]) -> gea_itest::Run {
    let mut run = inst.gea(argv);
    for _ in 0..40 {
        if !run.stderr.contains("try again later") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        run = inst.gea(argv);
    }
    run
}

/// An organization, removed with everything it owns when dropped.
struct Org<'a> {
    inst: &'a Instance,
    name: String,
    repo: Option<String>,
}

impl Drop for Org<'_> {
    fn drop(&mut self) {
        if let Some(repo) = &self.repo {
            let _ = self.inst.api("DELETE", &format!("repos/{}/{repo}", self.name), None);
        }
        let _ = self.inst.api("DELETE", &format!("orgs/{}", self.name), None);
    }
}

/// `-r ORG/TEAM` on an organization's repository asks the team, `--remove-reviewer` withdraws
/// it, and on a repository a user owns any team is refused before anything is written.
#[test]
fn pr_reviewers_include_teams() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: ["pr edit", "pr view"],
        hits: ["repoCreatePullReviewRequests", "repoDeletePullReviewRequests", "orgListTeams"]
    );
    let name = inst.unique_repo_name("prteams").replace('-', "");
    let (code, body) = inst.api("POST", "orgs", Some(&format!(r#"{{"username":"{name}"}}"#)));
    assert!((200..300).contains(&code), "could not create the organization: {code} {body}");
    let mut org = Org { inst, name, repo: None };
    let (code, body) = inst.api(
        "POST",
        &format!("orgs/{}/teams", org.name),
        Some(
            r#"{"name":"core","permission":"write","includes_all_repositories":true,
                "units":["repo.code","repo.pulls"]}"#,
        ),
    );
    assert!((200..300).contains(&code), "could not create the team: {code} {body}");
    let (code, body) = inst.api(
        "POST",
        &format!("orgs/{}/repos", org.name),
        Some(r#"{"name":"reviewed","auto_init":true,"default_branch":"main"}"#),
    );
    assert!((200..300).contains(&code), "could not create the repository: {code} {body}");
    org.repo = Some("reviewed".to_owned());
    let slug = format!("{}/reviewed", org.name);
    // A branch with a change, written over the contents API: no clone needed.
    let (code, body) = inst.api(
        "POST",
        &format!("repos/{slug}/contents/f.txt"),
        Some(r#"{"content":"aGkK","branch":"main","new_branch":"feature","message":"add f"}"#),
    );
    assert!((200..300).contains(&code), "could not commit to a new branch: {code} {body}");
    let (code, body) = inst.api(
        "POST",
        &format!("repos/{slug}/pulls"),
        Some(r#"{"title":"team review","head":"feature","base":"main"}"#),
    );
    assert_eq!(code, 201, "could not open the pull request: {body}");

    let team = format!("{}/core", org.name);
    inst.gea(["pr", "edit", "1", "--add-reviewer", &team, "-R", &slug])
        .assert_ok("gea pr edit --add-reviewer ORG/TEAM");
    let teams = |inst: &Instance| -> Vec<String> {
        let run = inst.gea(["pr", "view", "1", "-R", &slug, "--json", "requested_reviewers_teams"]);
        run.assert_ok("gea pr view --json requested_reviewers_teams");
        run.json()["requested_reviewers_teams"]
            .as_array()
            .map(|a| a.iter().filter_map(|t| t["name"].as_str().map(str::to_owned)).collect())
            .unwrap_or_default()
    };
    assert_eq!(teams(inst), ["core"]);
    inst.gea(["pr", "edit", "1", "--remove-reviewer", &team, "-R", &slug])
        .assert_ok("gea pr edit --remove-reviewer ORG/TEAM");
    assert!(teams(inst).is_empty(), "the team request was withdrawn");

    // Another organization's team is refused on this repository, and any team on a user's.
    inst.gea(["pr", "edit", "1", "--add-reviewer", "elsewhere/core", "-R", &slug])
        .assert_code(2, "another organization's team");
    let user_repo = TestRepo::create_initialized(inst, "prteams-user");
    let scratch = Scratch::new("teams");
    user_repo.clone_to(scratch.path());
    commit_and_push(scratch.path(), "feature", "f.txt", "x\n", "add f");
    let index = open(&user_repo, "feature", "no teams here");
    let owner_team = format!("{}/core", user_repo.owner);
    inst.gea([
        "pr",
        "edit",
        &index.to_string(),
        "--add-reviewer",
        &owner_team,
        "-R",
        &user_repo.slug(),
    ])
    .assert_code(2, "a team on a user's repository");
}

/// Checking out the pull request you are already on, after its author pushed again, fast-forwards
/// the branch: `git fetch` will not write the checked-out branch, so gea merges instead.
#[test]
fn pr_checkout_again_fast_forwards_the_current_branch() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checkout"], hits: ["repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "prco-again");
    let author = Scratch::new("co-author");
    let reviewer = Scratch::new("co-reviewer");
    repo.clone_to(author.path());
    commit_and_push(author.path(), "feature", "f.txt", "1\n", "first");
    let index = open(&repo, "feature", "check me out twice").to_string();

    repo.clone_to(reviewer.path());
    inst.gea_in(reviewer.path(), ["pr", "checkout", &index, "-R", &repo.slug()])
        .assert_ok("the first gea pr checkout");
    commit_and_push(author.path(), "feature", "f.txt", "2\n", "second");
    let new_head = git(author.path(), &["rev-parse", "HEAD"]).trim().to_owned();
    inst.gea_in(reviewer.path(), ["pr", "checkout", &index, "-R", &repo.slug()])
        .assert_ok("gea pr checkout again, on the checked-out branch");
    assert_eq!(git(reviewer.path(), &["rev-parse", "HEAD"]).trim(), new_head);
    assert_eq!(git(reviewer.path(), &["branch", "--show-current"]).trim(), "feature");

    // A local commit the pull request does not have is not thrown away.
    std::fs::write(reviewer.path().join("mine.txt"), "mine\n").expect("write a file");
    git(reviewer.path(), &["add", "-A"]);
    git(
        reviewer.path(),
        &[
            "-c",
            "user.email=r@example.invalid",
            "-c",
            "user.name=r",
            "commit",
            "--quiet",
            "-m",
            "mine",
        ],
    );
    commit_and_push(author.path(), "feature", "f.txt", "3\n", "third");
    inst.gea_in(reviewer.path(), ["pr", "checkout", &index, "-R", &repo.slug()])
        .assert_code(2, "a diverged checked-out branch");
}

/// Bug this prevents: `gea pr checkout` (a fast-forward, and `-f`'s reset) silently replacing an
/// ignored local file that the pull request starts tracking. Real git decides what is ignored,
/// so this runs against a real clone.
#[test]
fn pr_checkout_refuses_to_overwrite_an_ignored_file_the_head_tracks() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["pr checkout"], hits: ["repoGetPullRequest"]);
    let repo = TestRepo::create_initialized(inst, "prco-ignored");
    let author = Scratch::new("ign-author");
    let reviewer = Scratch::new("ign-reviewer");
    repo.clone_to(author.path());
    commit_and_push(author.path(), "feature", "f.txt", "1\n", "first");
    let index = open(&repo, "feature", "starts tracking local.toml").to_string();

    repo.clone_to(reviewer.path());
    inst.gea_in(reviewer.path(), ["pr", "checkout", &index, "-R", &repo.slug()])
        .assert_ok("the first gea pr checkout");
    let exclude = reviewer.path().join(".git/info/exclude");
    std::fs::write(&exclude, "local.toml\n").expect("ignore local.toml");
    let mine = reviewer.path().join("local.toml");
    std::fs::write(&mine, "mine\n").expect("write the ignored file");

    commit_and_push(author.path(), "feature", "local.toml", "theirs\n", "track local.toml");
    let slug = repo.slug();
    for extra in [None, Some("-f")] {
        let mut argv = vec!["pr", "checkout", index.as_str(), "-R", slug.as_str()];
        argv.extend(extra);
        inst.gea_in(reviewer.path(), argv).assert_code(2, "an ignored file in the way");
        assert_eq!(std::fs::read_to_string(&mine).expect("still there"), "mine\n", "{extra:?}");
    }

    std::fs::remove_file(&mine).expect("move it aside");
    inst.gea_in(reviewer.path(), ["pr", "checkout", &index, "-R", &repo.slug()])
        .assert_ok("nothing in the way any more");
    assert_eq!(std::fs::read_to_string(&mine).expect("the head's"), "theirs\n");
}
